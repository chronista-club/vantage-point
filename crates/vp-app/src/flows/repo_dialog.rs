//! Repo add / clone ダイアログ。async 部分は app の shared runtime (`rt_handle`) に投げる —
//! 共有 QUIC connection はそこで駆動されているので、別 runtime から触ってはいけない。

use std::thread;

use crate::event_proxy::EventLoopProxy;

use crate::daemon::conn::SharedDaemonConn;
use crate::events::AppEvent;
use crate::pane::SidebarState;
use crate::settings::Settings;

pub(crate) fn resolve_default_repo_root(
    settings: &Settings,
    sidebar_state: &SidebarState,
) -> Option<std::path::PathBuf> {
    if let Some(s) = &settings.default_repo_root {
        let p = std::path::PathBuf::from(s);
        if p.exists() {
            return Some(p);
        }
        tracing::warn!(
            "default_repo_root が設定されているが存在しない: {} → 推定にフォールバック",
            s
        );
    }
    for proj in &sidebar_state.processes {
        let path = std::path::PathBuf::from(&proj.path);
        if let Some(parent) = path.parent()
            && parent.exists()
        {
            tracing::debug!(
                "default picker dir 推定: {} (repo '{}' の parent)",
                parent.display(),
                proj.name
            );
            return Some(parent.to_path_buf());
        }
    }
    let home = dirs::home_dir()?;
    let repos = home.join("repos");
    if repos.exists() {
        Some(repos)
    } else {
        Some(home)
    }
}

pub(crate) fn spawn_add_repo_picker(
    proxy: EventLoopProxy<AppEvent>,
    initial_dir: Option<std::path::PathBuf>,
    rt_handle: tokio::runtime::Handle,
    conn: SharedDaemonConn,
) {
    let _ = thread::Builder::new()
        .name("add-repo-picker".into())
        .spawn(move || {
            let mut dialog = rfd::FileDialog::new().set_title("repo フォルダを選択");
            if let Some(d) = initial_dir.as_ref() {
                dialog = dialog.set_directory(d);
            }
            let folder = match dialog.pick_folder() {
                Some(p) => p,
                None => {
                    tracing::debug!("repo:add canceled by user");
                    return;
                }
            };
            let name = folder
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "repo".to_string());
            let path = folder.to_string_lossy().into_owned();
            tracing::info!("repo:add picker → name={} path={}", name, path);

            rt_handle.spawn(async move {
                let control = match conn.control().await {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::warn!("add_repo: {}", e);
                        return;
                    }
                };
                if let Err(e) = control.add_repo(&name, &path).await {
                    tracing::warn!("add_repo RPC 失敗: {}", e);
                    return;
                }
                if let Err(e) = control.start_process(&name).await {
                    tracing::warn!("add_repo 後の start_process 失敗: {}", e);
                }
                tracing::info!("add_repo + start_process 完了 → repos 再 fetch");
                match crate::daemon::pollers::fetch_repos(&control).await {
                    Ok(repos) => {
                        let _ = proxy.send_event(AppEvent::ReposLoaded(repos));
                    }
                    Err(e) => {
                        tracing::warn!("add_repo 後の repos fetch 失敗: {}", e);
                    }
                }
            });
        });
}

pub(crate) fn spawn_repo_root_picker(
    proxy: EventLoopProxy<AppEvent>,
    initial_dir: Option<std::path::PathBuf>,
) {
    let _ = thread::Builder::new()
        .name("settings-repo-root-picker".into())
        .spawn(move || {
            let mut dialog = rfd::FileDialog::new().set_title("Add Repo の初期フォルダを選択");
            if let Some(d) = initial_dir.as_ref() {
                dialog = dialog.set_directory(d);
            }
            let picked = dialog
                .pick_folder()
                .map(|p| p.to_string_lossy().into_owned());
            if picked.is_none() {
                tracing::debug!("settings:pick_repo_root canceled by user");
            }
            let _ = proxy.send_event(AppEvent::SettingsRepoRootPicked(picked));
        });
}

pub(crate) fn spawn_clone_repo(
    proxy: EventLoopProxy<AppEvent>,
    url: String,
    default_root: Option<std::path::PathBuf>,
    target_override: Option<std::path::PathBuf>,
    rt_handle: tokio::runtime::Handle,
    conn: SharedDaemonConn,
) {
    let target = if let Some(t) = target_override {
        t
    } else if let Some(root) = default_root {
        root.join(derive_repo_name(&url))
    } else {
        tracing::warn!("process:clone but default_repo_root is unresolved (set in settings)");
        return;
    };
    let _ = thread::Builder::new()
        .name("clone-repo".into())
        .spawn(move || {
            tracing::info!("git clone {} {}", url, target.display());
            let status = std::process::Command::new("git")
                .arg("clone")
                .arg(&url)
                .arg(&target)
                .status();
            let success = match status {
                Ok(s) if s.success() => true,
                Ok(s) => {
                    tracing::warn!("git clone failed: exit code {:?}", s.code());
                    false
                }
                Err(e) => {
                    tracing::warn!("git clone spawn 失敗 (git PATH 確認): {}", e);
                    false
                }
            };
            if !success {
                let _ = notify_rust::Notification::new()
                    .summary("Vantage Point")
                    .body(&format!("Clone 失敗: {}", url))
                    .show();
                return;
            }
            let repo_name = target
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| derive_repo_name(&url));
            let path_str = target.to_string_lossy().into_owned();
            rt_handle.spawn(async move {
                let control = match conn.control().await {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::warn!("clone 後の add_repo: {}", e);
                        return;
                    }
                };
                if let Err(e) = control.add_repo(&repo_name, &path_str).await {
                    tracing::warn!("clone 後の add_repo 失敗: {}", e);
                    return;
                }
                tracing::info!("clone + add_repo 成功 → repos 再 fetch");
                match crate::daemon::pollers::fetch_repos(&control).await {
                    Ok(repos) => {
                        let _ = proxy.send_event(AppEvent::ReposLoaded(repos));
                    }
                    Err(e) => {
                        tracing::warn!("clone 後の repos fetch 失敗: {}", e);
                    }
                }
            });
        });
}

fn derive_repo_name(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    let last = trimmed
        .rsplit(['/', ':'])
        .next()
        .unwrap_or("repo")
        .trim_end_matches(".git");
    if last.is_empty() {
        "repo".to_string()
    } else {
        last.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive_repo_name_variants() {
        assert_eq!(derive_repo_name("https://github.com/user/repo.git"), "repo");
        assert_eq!(derive_repo_name("git@github.com:user/repo.git"), "repo");
        assert_eq!(
            derive_repo_name("https://gitlab.com/group/sub/repo"),
            "repo"
        );
        assert_eq!(derive_repo_name("https://github.com/user/repo/"), "repo");
        assert_eq!(derive_repo_name(""), "repo");
        assert_eq!(derive_repo_name(".git"), "repo");
    }
}
