use anyhow::{Result, bail};

use crate::config::Config;

pub enum ResolvedTarget {
    Running {
        port: u16,
        name: String,
        repo_dir: String,
    },
    Configured {
        name: String,
        path: String,
        index: usize,
    },
    Cwd {
        path: String,
    },
}

pub const WORLD_REPO_NAME: &str = "world";

/// Wire の Machine Agent 代表アドレスだけに適用する別名。
pub(crate) const WORLD_REPO_ALIASES: &[&str] = &["daemon", "machine"];

pub fn world_dir() -> String {
    Config::normalize_path(&vp_paths::vp_config_dir())
}

pub fn is_world_dir(path: &str) -> bool {
    Config::normalize_path(std::path::Path::new(path)) == world_dir()
}

pub fn resolve_target(target: Option<&str>, config: &Config) -> Result<ResolvedTarget> {
    // machine は登録 repo を優先する。daemon の CLI target は従来通り登録名として扱う。
    if target == Some(WORLD_REPO_NAME)
        || (target == Some("machine") && !config.repos.iter().any(|repo| repo.name == "machine"))
    {
        return Ok(ResolvedTarget::Cwd { path: world_dir() });
    }
    match target {
        None => resolve_from_cwd(config),
        Some(s) => {
            if let Ok(idx) = s.parse::<usize>() {
                resolve_by_index(idx, config)
            } else {
                resolve_by_name(s, config)
            }
        }
    }
}

fn resolve_from_cwd(config: &Config) -> Result<ResolvedTarget> {
    let cwd = std::env::current_dir()?;
    let cwd_str = Config::normalize_path(&cwd);

    if let Some(running) = crate::discovery::find_for_cwd_blocking() {
        let name = repo_name_from_path(&running.repo_dir, config);
        return Ok(ResolvedTarget::Running {
            port: running.port,
            name,
            repo_dir: running.repo_dir,
        });
    }

    if let Some(idx) = config.find_repo_index(&cwd_str) {
        let repo = &config.repos[idx];
        return Ok(ResolvedTarget::Configured {
            name: repo.name.clone(),
            path: cwd_str,
            index: idx,
        });
    }

    let best_match = config
        .repos
        .iter()
        .enumerate()
        .filter(|(_, p)| {
            let normalized = Config::normalize_path(std::path::Path::new(&p.path));
            cwd_str.starts_with(&format!("{}/", normalized))
        })
        .max_by_key(|(_, p)| Config::normalize_path(std::path::Path::new(&p.path)).len());

    if let Some((idx, repo)) = best_match {
        let path = Config::normalize_path(std::path::Path::new(&repo.path));
        return Ok(ResolvedTarget::Configured {
            name: repo.name.clone(),
            path,
            index: idx,
        });
    }

    Ok(ResolvedTarget::Cwd { path: cwd_str })
}

fn resolve_by_index(index: usize, config: &Config) -> Result<ResolvedTarget> {
    if index == 0 || index > config.repos.len() {
        bail!(
            "Invalid repo index {}. Use `vp config` to list repos (1\u{2013}{}).",
            index,
            config.repos.len()
        );
    }

    let repo = &config.repos[index - 1];
    let path = Config::normalize_path(std::path::Path::new(&repo.path));

    if let Some(running) = crate::discovery::find_by_repo_blocking(&path) {
        return Ok(ResolvedTarget::Running {
            port: running.port,
            name: repo.name.clone(),
            repo_dir: path,
        });
    }

    Ok(ResolvedTarget::Configured {
        name: repo.name.clone(),
        path,
        index: index - 1,
    })
}

fn resolve_by_name(name: &str, config: &Config) -> Result<ResolvedTarget> {
    let found = config
        .repos
        .iter()
        .enumerate()
        .find(|(_, p)| p.name == name);

    match found {
        Some((idx, repo)) => {
            let path = Config::normalize_path(std::path::Path::new(&repo.path));

            if let Some(running) = crate::discovery::find_by_repo_blocking(&path) {
                return Ok(ResolvedTarget::Running {
                    port: running.port,
                    name: repo.name.clone(),
                    repo_dir: path,
                });
            }

            Ok(ResolvedTarget::Configured {
                name: repo.name.clone(),
                path,
                index: idx,
            })
        }
        None => bail!(
            "Repo '{}' not found. Use `vp config` to list registered repos.",
            name
        ),
    }
}

pub fn repo_name_from_path(repo_dir: &str, config: &Config) -> String {
    if is_world_dir(repo_dir) {
        return WORLD_REPO_NAME.to_string();
    }
    for repo in &config.repos {
        let normalized = Config::normalize_path(std::path::Path::new(&repo.path));
        if normalized == repo_dir {
            return repo.name.clone();
        }
    }

    std::path::Path::new(repo_dir)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_string()
}

// basename が同じ別 repo を名乗らないよう、登録の無い path は fallback せず失敗させる。
pub(crate) fn match_repo_name_for_path(normalized_path: &str, config: &Config) -> Option<String> {
    if is_world_dir(normalized_path) {
        return Some(WORLD_REPO_NAME.to_string());
    }
    if let Some(idx) = config.find_repo_index(normalized_path) {
        return Some(config.repos[idx].name.clone());
    }

    config
        .repos
        .iter()
        .filter(|p| {
            let normalized = Config::normalize_path(std::path::Path::new(&p.path));
            normalized_path.starts_with(&format!("{}/", normalized))
        })
        .max_by_key(|p| Config::normalize_path(std::path::Path::new(&p.path)).len())
        .map(|p| p.name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn world_config_path_has_stable_identity() {
        let path = Config::normalize_path(&vp_paths::vp_config_dir());
        let config = cfg_with(&[("wrong-name", &path)]);
        assert_eq!(repo_name_from_path(&path, &config), "world");
        assert_eq!(
            match_repo_name_for_path(&path, &config).as_deref(),
            Some("world")
        );
    }

    #[test]
    fn world_lane_cli_resolves_without_repo_registration() {
        let path = Config::normalize_path(&vp_paths::vp_config_dir());
        let actual =
            crate::commands::lane_ctl::repo_path_for_lane("world/lane/lead", &cfg_with(&[]));
        assert_eq!(actual.ok().as_deref(), Some(path.as_str()));
    }

    #[test]
    fn machine_target_falls_back_to_world_without_registration() {
        for name in ["world", "machine"] {
            let path = crate::commands::process_client::resolve_repo_path_from_target(
                Some(name),
                &cfg_with(&[]),
            )
            .unwrap();
            assert_eq!(path, world_dir());
        }
        // daemon の CLI target は従来通り、未登録ならエラー。
        assert!(resolve_target(Some("daemon"), &cfg_with(&[])).is_err());
    }

    #[test]
    fn registered_machine_target_keeps_its_repo() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let config = cfg_with(&[("machine", path), ("daemon", path), ("world", path)]);
        for name in ["machine", "daemon"] {
            let actual =
                crate::commands::process_client::resolve_repo_path_from_target(Some(name), &config)
                    .unwrap();
            assert_eq!(actual, Config::normalize_path(dir.path()));
        }
        assert!(matches!(resolve_target(Some("world"), &config).unwrap(),
            ResolvedTarget::Cwd { path } if path == world_dir()));
    }

    fn cfg_with(repos: &[(&str, &str)]) -> Config {
        use crate::config::RepoConfig;
        Config {
            repos: repos
                .iter()
                .map(|(name, path)| RepoConfig {
                    name: name.to_string(),
                    path: path.to_string(),
                    enabled: true,
                    atlas: None,
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn match_repo_exact_root() {
        let cfg = cfg_with(&[("club-unison", "/Users/x/repos/club-unison")]);
        assert_eq!(
            match_repo_name_for_path("/Users/x/repos/club-unison", &cfg).as_deref(),
            Some("club-unison")
        );
    }

    #[test]
    fn match_repo_longest_prefix_subdir() {
        let cfg = cfg_with(&[("club-unison", "/Users/x/repos/club-unison")]);
        assert_eq!(
            match_repo_name_for_path("/Users/x/repos/club-unison/clients/typescript", &cfg)
                .as_deref(),
            Some("club-unison")
        );
    }

    #[test]
    fn match_repo_picks_most_specific() {
        let cfg = cfg_with(&[
            ("outer", "/Users/x/repos/outer"),
            ("inner", "/Users/x/repos/outer/inner"),
        ]);
        assert_eq!(
            match_repo_name_for_path("/Users/x/repos/outer/inner/sub", &cfg).as_deref(),
            Some("inner")
        );
    }

    #[test]
    fn match_repo_unregistered_is_none() {
        let cfg = cfg_with(&[("vp", "/Users/x/repos/vp")]);
        assert_eq!(match_repo_name_for_path("/Users/x/repos/other", &cfg), None);
        assert_eq!(match_repo_name_for_path("/tmp/elsewhere/vp", &cfg), None);
    }

    #[test]
    fn match_repo_uses_config_name_not_basename() {
        let cfg = cfg_with(&[("renamed-name", "/Users/x/repos/orig-dir")]);
        assert_eq!(
            match_repo_name_for_path("/Users/x/repos/orig-dir", &cfg).as_deref(),
            Some("renamed-name")
        );
    }
}
