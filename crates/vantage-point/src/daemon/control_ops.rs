use crate::capability::RepoManagerCapability;

/// どちらも未指定は呼び出し側のバグなので、黙って成功にせず Err を返す。
pub(crate) async fn apply_repo_update(
    daemon: &RepoManagerCapability,
    path: &str,
    name: Option<&str>,
    enabled: Option<bool>,
) -> Result<(), String> {
    let mut updated = false;

    if let Some(new_name) = name {
        daemon
            .rename_repo(path, new_name)
            .await
            .map_err(|e| e.to_string())?;
        updated = true;
    }

    if let Some(enabled) = enabled {
        daemon
            .set_repo_enabled(path, enabled)
            .await
            .map_err(|e| e.to_string())?;
        updated = true;
    }

    if updated {
        Ok(())
    } else {
        Err("No fields to update".to_string())
    }
}

pub(crate) fn resolve_create_lane_args(
    name: &str,
    branch: Option<&str>,
    agent: Option<&str>,
) -> (String, String) {
    let branch = branch
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| crate::lane::config::default_branch_for(name.trim()));
    let agent = agent
        .map(|s| s.to_string())
        .unwrap_or_else(crate::settings_file::default_lane_agent);
    (branch, agent)
}

#[derive(Debug, Default, Clone, serde::Deserialize)]
pub struct LanesQuery {
    pub repo: Option<String>,
    pub lane: Option<String>,
    pub agent: Option<String>,
}

pub(crate) async fn collect_lanes(
    daemon: &RepoManagerCapability,
    query: &LanesQuery,
) -> Vec<crate::repo::lane::LaneInfo> {
    let lane_registry = daemon.lane_registry_ref();
    let registry = lane_registry.read().await;

    let mut lanes: Vec<crate::repo::lane::LaneInfo> = registry
        .values()
        .flatten()
        .filter(|l| query.repo.as_deref().is_none_or(|p| l.address.repo == p))
        .filter(|l| query.lane.as_deref().is_none_or(|n| l.address.name == n))
        .filter(|l| query.agent.as_deref().is_none_or(|s| l.agent == s))
        .cloned()
        .collect();

    lanes.sort_by(|a, b| {
        use std::cmp::Ordering;
        a.address.repo.cmp(&b.address.repo).then_with(|| {
            match (a.address.is_root(), b.address.is_root()) {
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
                _ => a.created_at.cmp(&b.created_at),
            }
        })
    });

    lanes
}
