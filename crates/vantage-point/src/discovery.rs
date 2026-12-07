use crate::config::Config;
use crate::daemon::client::DaemonControlClient;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ProcessInfo {
    pub port: u16,
    pub pid: u32,
    pub repo_dir: String,
}

#[derive(Debug, serde::Deserialize)]
struct DaemonProcessEntry {
    #[serde(default)]
    port: u16,
    #[serde(default)]
    pid: u32,
    repo_path: String,
}

pub async fn list() -> Vec<ProcessInfo> {
    query_daemon().await.unwrap_or_default()
}

#[derive(Debug, Clone, Copy, Default)]
pub struct LaneCounts {
    pub total: usize,
    pub running: usize,
}

pub fn count_lanes_by_repo_entries(
    lanes: &[serde_json::Value],
) -> std::collections::HashMap<String, LaneCounts> {
    let mut out: std::collections::HashMap<String, LaneCounts> = std::collections::HashMap::new();
    for lane in lanes {
        let Some(repo) = lane
            .get("address")
            .and_then(|a| a.get("repo"))
            .and_then(|p| p.as_str())
        else {
            continue;
        };
        let entry = out.entry(repo.to_string()).or_default();
        entry.total += 1;
        if lane.get("state").and_then(|s| s.as_str()) == Some("running") {
            entry.running += 1;
        }
    }
    out
}

pub async fn find_by_repo(repo_dir: &str) -> Option<ProcessInfo> {
    let canonical = Config::normalize_path(std::path::Path::new(repo_dir));
    list().await.into_iter().find(|p| p.repo_dir == canonical)
}

pub async fn find_for_cwd() -> Option<ProcessInfo> {
    let cwd = std::env::current_dir().ok()?;
    let cwd_str = Config::normalize_path(&cwd);

    let processes = list().await;

    processes
        .into_iter()
        .filter(|p| cwd_str == p.repo_dir || cwd_str.starts_with(&format!("{}/", p.repo_dir)))
        .max_by_key(|p| p.repo_dir.len())
}

async fn query_daemon() -> Option<Vec<ProcessInfo>> {
    let client = DaemonControlClient::connect(crate::cli::daemon_port(), 1)
        .await
        .ok()?;
    let processes = client.processes_list().await.ok()?;

    Some(
        processes
            .into_iter()
            .filter_map(|v| serde_json::from_value::<DaemonProcessEntry>(v).ok())
            .map(|p| ProcessInfo {
                port: p.port,
                pid: p.pid,
                repo_dir: p.repo_path,
            })
            .collect(),
    )
}

pub fn list_blocking() -> Vec<ProcessInfo> {
    make_runtime().block_on(list())
}

pub fn find_by_repo_blocking(repo_dir: &str) -> Option<ProcessInfo> {
    let canonical = Config::normalize_path(std::path::Path::new(repo_dir));
    let processes = list_blocking();
    processes.into_iter().find(|p| p.repo_dir == canonical)
}

pub fn find_for_cwd_blocking() -> Option<ProcessInfo> {
    make_runtime().block_on(find_for_cwd())
}

fn make_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("Failed to create tokio runtime")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_lanes_per_repo_by_state() {
        let lanes = vec![
            serde_json::json!({"address": {"repo": "alpha", "kind": "root"}, "state": "running"}),
            serde_json::json!({"address": {"repo": "alpha", "kind": "sub"}, "state": "dead"}),
            serde_json::json!({"address": {"repo": "beta",  "kind": "root"}, "state": "running"}),
        ];
        let counts = count_lanes_by_repo_entries(&lanes);

        let alpha = counts.get("alpha").expect("alpha");
        assert_eq!(
            (alpha.total, alpha.running),
            (2, 1),
            "dead は total にのみ数える"
        );
        let beta = counts.get("beta").expect("beta");
        assert_eq!((beta.total, beta.running), (1, 1));
        assert!(
            !counts.contains_key("gamma"),
            "居ない repo は entry を作らない"
        );
    }

    #[test]
    fn skips_malformed_lanes_without_dropping_the_rest() {
        let lanes = vec![
            serde_json::json!({"address": {"repo": "alpha"}, "state": "running"}),
            serde_json::json!({"address": {}}),
            serde_json::json!({"state": "running"}),
            serde_json::json!({"address": {"repo": 42}}),
        ];
        let counts = count_lanes_by_repo_entries(&lanes);
        assert_eq!(counts.len(), 1);
        assert_eq!(counts["alpha"].total, 1);
    }

    #[test]
    fn missing_or_empty_lanes_is_empty_map() {
        assert!(count_lanes_by_repo_entries(&[]).is_empty());
    }
}
