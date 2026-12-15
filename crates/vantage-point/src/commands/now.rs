use anyhow::{Result, bail};

use crate::commands::lane_ctl::repo_path_for_lane;
use crate::commands::process_client::daemon_repo_request_blocking;
use crate::config::Config;

pub(crate) fn lane_addr_from_env() -> Option<String> {
    let repo = std::env::var("VP_REPO").ok().filter(|s| !s.is_empty())?;
    let label = std::env::var("VP_LANE").ok().filter(|s| !s.is_empty())?;
    Some(crate::repo::lane::LaneAddress::new(repo, label).canonical())
}

pub fn report(
    text: &str,
    lane_override: Option<&str>,
    session_override: Option<u32>,
    config: &Config,
) -> Result<()> {
    if text.trim().is_empty() {
        bail!("vp now: text が空です — 「今なにを」を 1 行で書いてください");
    }
    let lane = match lane_override {
        Some(l) => l.to_string(),
        None => lane_addr_from_env().ok_or_else(|| {
            anyhow::anyhow!(
                "VP_REPO / VP_LANE が未設定です — lane の外からは `vp now --lane <repo>/lead \"...\"` で明示してください"
            )
        })?,
    };
    let session = session_override.or_else(|| {
        std::env::var("VP_SESSION_KEY")
            .ok()
            .and_then(|s| s.parse().ok())
    });
    let path = repo_path_for_lane(&lane, config)?;
    let resp = daemon_repo_request_blocking(
        crate::cli::daemon_port(),
        &path,
        "session_now",
        serde_json::json!({ "lane": lane, "session": session, "text": text }),
    )?;
    let session = resp
        .get("session")
        .and_then(serde_json::Value::as_u64)
        .map(|s| format!("#{s}"))
        .unwrap_or_default();
    println!("[vp now] ✓ {lane}{session}");
    Ok(())
}
