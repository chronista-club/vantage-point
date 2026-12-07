//! async context 内で runtime を直接 block_on すると panic するため、専用 OS thread で実行する。

use crate::cli::daemon_port;
use crate::daemon::client::DaemonControlClient;
use crate::repos_file::SyncOutcome;

fn daemon_control_blocking<T, F, Fut>(f: F) -> Option<T>
where
    F: FnOnce(DaemonControlClient) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
    T: Send + 'static,
{
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        rt.block_on(async move {
            let client = DaemonControlClient::connect(daemon_port(), 1).await.ok()?;
            f(client).await.ok()
        })
    })
    .join()
    .ok()
    .flatten()
}

pub fn notify_daemon_sync() -> Option<SyncOutcome> {
    let removed = daemon_control_blocking(|client| async move { client.repos_sync().await })?;
    Some(SyncOutcome { removed })
}

pub fn notify_daemon_reload() {
    let _ = daemon_control_blocking(|client| async move { client.repos_reload().await });
}

pub fn list_repos_blocking() -> Option<Vec<(String, String)>> {
    let repos = daemon_control_blocking(|client| async move { client.repos_list().await })?;
    Some(
        repos
            .iter()
            .filter_map(|p| {
                let name = p.get("name")?.as_str()?.to_string();
                let path = p.get("path")?.as_str()?.to_string();
                Some((name, path))
            })
            .collect(),
    )
}

pub fn list_processes_blocking() -> Option<Vec<serde_json::Value>> {
    daemon_control_blocking(|client| async move { client.processes_list().await })
}

pub fn farewell_observe_blocking(
    repo_path: &str,
    observations: &[crate::host::ledger::FarewellObservation],
) -> Option<Vec<crate::host::ledger::FarewellEntry>> {
    let path = repo_path.to_string();
    let observations = observations.to_vec();
    daemon_control_blocking(move |client| async move {
        client.farewell_observe(&path, &observations).await
    })
}

pub fn farewell_reclaimed_blocking(
    repo_path: &str,
    lanes: &[crate::host::ledger::FarewellObservation],
) -> Option<usize> {
    let path = repo_path.to_string();
    let lanes = lanes.to_vec();
    daemon_control_blocking(
        move |client| async move { client.farewell_reclaimed(&path, &lanes).await },
    )
}

pub fn farewell_log_blocking(
    repo_path: &str,
    limit: usize,
) -> Option<Vec<crate::host::ledger::FarewellEntry>> {
    let path = repo_path.to_string();
    daemon_control_blocking(move |client| async move { client.farewell_log(&path, limit).await })
}
