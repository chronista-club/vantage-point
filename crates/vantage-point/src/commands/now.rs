use std::path::Path;

use anyhow::{Result, bail};

use crate::commands::lane_ctl::{repo_path_for_lane, resolve_lane_and_session_in};
use crate::commands::process_client::daemon_repo_request_blocking;
use crate::config::Config;
use crate::lane::session_registry::{SessionHandle, known_repos_from_config};

pub(crate) fn lane_addr_from_env() -> Option<String> {
    let repo = std::env::var("VP_REPO").ok().filter(|s| !s.is_empty())?;
    let label = std::env::var("VP_LANE").ok().filter(|s| !s.is_empty())?;
    Some(crate::repo::lane::LaneAddress::new(repo, label).canonical())
}

pub(crate) fn resolve_now_target_in(
    base: &Path,
    known_repos: &[String],
    lane_override: Option<&str>,
    session_override: Option<&str>,
    env_lane: Option<String>,
    env_session: Option<u32>,
) -> Result<(String, Option<u32>)> {
    let lane_trimmed = lane_override.map(str::trim).filter(|s| !s.is_empty());
    let session_trimmed = session_override.map(str::trim).filter(|s| !s.is_empty());

    if lane_trimmed.is_some_and(|l| SessionHandle::parse(l).is_some())
        || session_trimmed.is_some_and(|s| SessionHandle::parse(s).is_some())
    {
        return resolve_lane_and_session_in(
            base,
            known_repos,
            lane_trimmed,
            session_trimmed,
            false,
        );
    }

    let explicit_session = match session_trimmed {
        None => None,
        Some(s) => {
            let key = s.parse::<u32>().ok().filter(|k| *k >= 1).ok_or_else(|| {
                anyhow::anyhow!(
                    "vp now: 不正な --session 指定です: '{}' — 数値 key、`<agent>@<3文字>`、または `ses_...` を指定してください",
                    s
                )
            })?;
            Some(key)
        }
    };

    let (lane, from_env) = match lane_trimmed {
        Some(l) => (l.to_string(), false),
        None => (
            env_lane.ok_or_else(|| {
                anyhow::anyhow!(
                    "VP_REPO / VP_LANE が未設定です — lane の外からは `vp now --lane <repo>/lead \"...\"` または `vp now --lane <agent>@<3文字> \"...\"` で明示してください"
                )
            })?,
            true,
        ),
    };
    let session = explicit_session.or_else(|| from_env.then_some(env_session).flatten());
    Ok((lane, session))
}

pub fn report(
    text: &str,
    lane_override: Option<&str>,
    session_override: Option<&str>,
    config: &Config,
) -> Result<()> {
    if text.trim().is_empty() {
        bail!("vp now: text が空です — 「今なにを」を 1 行で書いてください");
    }
    let known = known_repos_from_config(config);
    let env_session = std::env::var("VP_SESSION_KEY")
        .ok()
        .and_then(|s| s.parse().ok());
    let (lane, session) = resolve_now_target_in(
        &crate::config::vp_state_dir(),
        &known,
        lane_override,
        session_override,
        lane_addr_from_env(),
        env_session,
    )?;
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

#[cfg(test)]
mod tests {
    use super::resolve_now_target_in;
    use crate::lane::session_registry::{
        SessionEntry, SessionId, SessionMode, SessionRegistry, save_in,
    };

    #[test]
    fn now_resolves_session_handle_in_lane_or_session_flag_without_env_pollution() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let known = vec!["anycreative.tech".to_string(), "vantage-point".to_string()];
        save_in(
            base,
            "anycreative.tech",
            "lead",
            &SessionRegistry {
                focused: 1,
                root: 1,
                next: 3,
                sessions: vec![
                    SessionEntry {
                        id: SessionId::from("ses_1CXK2Q8WPAUUueD7jdRJCt"),
                        key: 1,
                        agent: "claude".into(),
                        mode: SessionMode::Gui,
                        conversation: None,
                        settings: None,
                        permission_mode: None,
                        start_model: None,
                        last_response: None,
                        title: None,
                        title_origin: None,
                        engine_title: None,
                    },
                    SessionEntry {
                        id: SessionId::from("ses_1Ci5sb4aPCk94yGqiK5os9"),
                        key: 2,
                        agent: "agy".into(),
                        mode: SessionMode::Gui,
                        conversation: None,
                        settings: None,
                        permission_mode: None,
                        start_model: None,
                        last_response: None,
                        title: None,
                        title_origin: None,
                        engine_title: None,
                    },
                ],
            },
        )
        .unwrap();

        // --lane agy@os9 で別 repo の非 root #2 を一発解決（呼び出し元の VP_REPO / VP_SESSION_KEY=1 に汚染されない）
        assert_eq!(
            resolve_now_target_in(
                base,
                &known,
                Some("agy@os9"),
                None,
                Some("vantage-point/lane/lead".into()),
                Some(1),
            )
            .unwrap(),
            ("anycreative.tech/lane/lead".into(), Some(2))
        );
        // --session ses_... でも解決
        assert_eq!(
            resolve_now_target_in(
                base,
                &known,
                None,
                Some("ses_1Ci5sb4aPCk94yGqiK5os9"),
                Some("vantage-point/lane/lead".into()),
                Some(1),
            )
            .unwrap(),
            ("anycreative.tech/lane/lead".into(), Some(2))
        );
        // env fallback は従来どおり維持
        assert_eq!(
            resolve_now_target_in(
                base,
                &known,
                None,
                None,
                Some("vantage-point/lane/lead".into()),
                Some(3),
            )
            .unwrap(),
            ("vantage-point/lane/lead".into(), Some(3))
        );
    }
}
