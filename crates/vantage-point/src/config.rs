use anyhow::Result;
use club_kdl::KdlDeserialize;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub use vp_paths::kdl_log::{chronista_cache_dir, chronista_log_file, chronista_log_index_file};
pub use vp_paths::{migrate_legacy_paths, vp_config_dir, vp_data_dir, vp_log_dir, vp_state_dir};

pub fn config_dir() -> PathBuf {
    vp_config_dir()
}

pub fn data_dir() -> PathBuf {
    vp_data_dir()
}

fn config_file_path() -> PathBuf {
    config_dir().join("config.kdl")
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, KdlDeserialize)]
#[kdl(document)]
pub struct Config {
    #[serde(default)]
    #[kdl(child, name = "default-repo-dir", unwrap_arg)]
    pub default_repo_dir: Option<String>,

    #[serde(default)]
    #[kdl(child, name = "claude-cli-path", unwrap_arg)]
    pub claude_cli_path: Option<String>,

    // launchd 起動の daemon には shell の環境変数が届かないため、常設接続先は config から読む。
    #[serde(default)]
    #[kdl(child, name = "hub-addr", unwrap_arg)]
    pub hub_addr: Option<String>,

    #[serde(default, skip_serializing)]
    #[kdl(skip)]
    pub repos: Vec<RepoConfig>,

    #[serde(default)]
    #[kdl(child, default)]
    pub startup: StartupConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, KdlDeserialize)]
#[kdl(name = "startup")]
pub struct StartupConfig {
    #[serde(default = "default_max_concurrent_lane_spawn")]
    #[kdl(child, name = "max-concurrent-lane-spawn", unwrap_arg, default)]
    pub max_concurrent_lane_spawn: u32,
}

impl Default for StartupConfig {
    fn default() -> Self {
        Self {
            max_concurrent_lane_spawn: default_max_concurrent_lane_spawn(),
        }
    }
}

fn default_max_concurrent_lane_spawn() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoConfig {
    pub name: String,
    pub path: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// `repos.kdl` の `atlas` 属性（Lanes `ATLASES` 昇格のローカル設定、[`crate::repos_file::AtlasOverride`]）。
    #[serde(default)]
    pub atlas: Option<String>,
}

fn default_enabled() -> bool {
    true
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = config_file_path();

        let mut config: Config = if path.exists() {
            let content = std::fs::read_to_string(&path)?;
            if content.trim().is_empty() {
                Self::default()
            } else {
                club_kdl::from_str(&content)
                    .map_err(|e| anyhow::anyhow!("config.kdl パース失敗: {}", e))?
            }
        } else {
            Self::default()
        };

        config.apply_load_defaults();

        if crate::repos_file::repos_file_path().exists() {
            let repos_file = crate::repos_file::ReposFile::load()
                .map_err(|e| anyhow::anyhow!("repos.kdl 読み込み失敗: {}", e))?;
            config.repos = repos_file
                .repos
                .iter()
                .map(|e| RepoConfig {
                    name: e.name.clone(),
                    path: e.path.clone(),
                    enabled: e.is_enabled(),
                    atlas: e.atlas.clone(),
                })
                .collect();
        }

        Ok(config)
    }

    fn apply_load_defaults(&mut self) {
        if self.startup.max_concurrent_lane_spawn == 0 {
            self.startup.max_concurrent_lane_spawn = default_max_concurrent_lane_spawn();
        }
    }

    pub fn persist_repos_kdl(&self) -> Result<()> {
        let pf = crate::repos_file::ReposFile {
            repos: self
                .repos
                .iter()
                .map(|p| crate::repos_file::RepoEntry {
                    name: p.name.clone(),
                    path: p.path.clone(),
                    enabled: if p.enabled { None } else { Some(false) },
                    atlas: p.atlas.clone(),
                })
                .collect(),
        };
        pf.save()
    }

    pub fn config_path() -> PathBuf {
        config_file_path()
    }

    pub fn resolve_repo_dir(cli_repo_dir: Option<&str>, config: &Config) -> String {
        let path = if let Some(dir) = cli_repo_dir {
            std::path::PathBuf::from(dir)
        } else if let Ok(cwd) = std::env::current_dir() {
            cwd
        } else if let Some(ref dir) = config.default_repo_dir {
            std::path::PathBuf::from(dir)
        } else {
            std::path::PathBuf::from(".")
        };

        Self::normalize_path(&path)
    }

    pub fn find_repo_index(&self, resolved_dir: &str) -> Option<usize> {
        self.repos.iter().position(|p| {
            let normalized = Self::normalize_path(std::path::Path::new(&p.path));
            normalized == resolved_dir
        })
    }

    pub fn normalize_path(path: &std::path::Path) -> String {
        let resolved = if path.is_absolute() {
            dunce::canonicalize(path)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| path.display().to_string())
        } else {
            std::env::current_dir()
                .ok()
                .map(|cwd| cwd.join(path))
                .and_then(|p| dunce::canonicalize(p).ok())
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| path.display().to_string())
        };
        // canonicalize 失敗時 (未実在 path) は入力をそのまま返しているので、 verbatim
        // prefix 付きの入力が素通りしないようここでも落とす。
        strip_verbatim_prefix(&resolved).to_string()
    }
}

// UNC の prefix を剥がすと別パスになり、MAX_PATH 超では Win32 API から開けなくなる。
pub fn strip_verbatim_prefix(path: &str) -> &str {
    let Some(rest) = path.strip_prefix(r"\\?\") else {
        return path;
    };
    if rest.len() > 260 {
        return path;
    }
    let mut chars = rest.chars();
    match (chars.next(), chars.next(), chars.next()) {
        (Some(drive), Some(':'), Some('\\')) if drive.is_ascii_alphabetic() => rest,
        _ => path,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_verbatim_prefix() {
        assert_eq!(
            strip_verbatim_prefix(r"\\?\C:\Users\mito\repos\vantage-point"),
            r"C:\Users\mito\repos\vantage-point"
        );
        assert_eq!(strip_verbatim_prefix(r"\\?\d:\tmp"), r"d:\tmp");

        assert_eq!(
            strip_verbatim_prefix(r"\\?\UNC\server\share"),
            r"\\?\UNC\server\share"
        );
        assert_eq!(strip_verbatim_prefix(r"\\?\C:"), r"\\?\C:");
        assert_eq!(strip_verbatim_prefix(r"\\?\1:\x"), r"\\?\1:\x");

        // 落とさない: MAX_PATH 超は verbatim prefix が無いと Win32 API から開けない
        let long = format!(r"\\?\C:\{}", "a".repeat(300));
        assert_eq!(strip_verbatim_prefix(&long), long);

        assert_eq!(strip_verbatim_prefix(r"C:\Users\mito"), r"C:\Users\mito");
        assert_eq!(
            strip_verbatim_prefix("/Users/makoto/repos/vp"),
            "/Users/makoto/repos/vp"
        );
        assert_eq!(strip_verbatim_prefix(""), "");
    }

    #[test]
    fn test_normalize_path_strips_verbatim_on_fallback() {
        let missing = r"\\?\C:\definitely\does\not\exist\vp-test";
        let normalized = Config::normalize_path(std::path::Path::new(missing));
        assert!(
            !normalized.starts_with(r"\\?\"),
            "verbatim prefix が残っている: {normalized}"
        );
    }

    #[test]
    fn test_full_config_kdl_parses() {
        let kdl = r#"
default-repo-dir "/home/user/repos/main"
claude-cli-path "/opt/claude/bin/claude"
default-agent "claude"
hub-addr "hub.chronista.club:12879"
startup {
    max-concurrent-lane-spawn 3
}
"#;
        let config: Config = club_kdl::from_str(kdl).expect("config.kdl parse");
        assert_eq!(
            config.default_repo_dir.as_deref(),
            Some("/home/user/repos/main")
        );
        assert_eq!(
            config.claude_cli_path.as_deref(),
            Some("/opt/claude/bin/claude")
        );
        assert_eq!(config.hub_addr.as_deref(), Some("hub.chronista.club:12879"));
        assert_eq!(config.startup.max_concurrent_lane_spawn, 3);
        assert!(config.repos.is_empty());
    }

    #[test]
    fn test_vp_config_dir_ends_with_vp() {
        let dir = vp_config_dir();
        assert!(
            dir.ends_with(vp_paths::app_dir_name()),
            "vp_config_dir は app_dir_name で終わるべき: {}",
            dir.display()
        );
    }

    #[test]
    fn test_vp_data_dir_ends_with_vp() {
        let dir = vp_data_dir();
        assert!(
            dir.ends_with(vp_paths::app_dir_name()),
            "vp_data_dir は app_dir_name で終わるべき: {}",
            dir.display()
        );
    }

    #[test]
    fn test_config_dir_delegates_to_vp_config_dir() {
        assert_eq!(config_dir(), vp_config_dir());
    }

    #[test]
    fn test_data_dir_delegates_to_vp_data_dir() {
        assert_eq!(data_dir(), vp_data_dir());
    }

    #[test]
    fn test_minimal_config_kdl_parses() {
        let kdl = r#"
startup {
    max-concurrent-lane-spawn 3
}
"#;
        let config: Config = club_kdl::from_str(kdl).expect("minimal config.kdl parse");
        assert_eq!(config.startup.max_concurrent_lane_spawn, 3);
        assert!(config.default_repo_dir.is_none());
        assert!(config.hub_addr.is_none());
    }

    #[test]
    fn test_comment_only_config_kdl_parses() {
        let config: Config = club_kdl::from_str("// 空 config\n").expect("comment-only parse");
        assert!(config.default_repo_dir.is_none());
        assert!(config.repos.is_empty());
    }

    #[test]
    fn test_apply_load_defaults_corrects_zero_values() {
        let mut config = Config {
            startup: StartupConfig {
                max_concurrent_lane_spawn: 0,
            },
            ..Config::default()
        };
        config.apply_load_defaults();
        assert_eq!(config.startup.max_concurrent_lane_spawn, 1);
    }

    #[test]
    fn removed_keys_do_not_break_existing_config() {
        let kdl = r#"
hub-addr "hub.chronista.club:12879"
default-agent "codex"
default-lane-model "claude-opus-5"
default-port 33001
"#;
        let config: Config = club_kdl::from_str(kdl).expect("旧キー入りでも parse できる");
        assert_eq!(config.hub_addr.as_deref(), Some("hub.chronista.club:12879"));
    }

    #[test]
    fn test_apply_load_defaults_preserves_explicit_values() {
        let mut config = Config {
            startup: StartupConfig {
                max_concurrent_lane_spawn: 4,
            },
            ..Config::default()
        };
        config.apply_load_defaults();
        assert_eq!(config.startup.max_concurrent_lane_spawn, 4);
    }
}
