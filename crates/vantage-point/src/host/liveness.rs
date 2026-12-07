//! daemon 不達は稼働 lane が無い証拠ではない。不明を空一覧にすると生存中 lane の保護が外れる。

use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Liveness {
    Known(Vec<String>),
    Unknown(String),
}

impl Liveness {
    // force は判定結果を実行する指定であり、稼働状況の確認を省く指定ではない。
    pub fn lanes_for_survey(&self) -> Result<&[String], &str> {
        match self {
            Liveness::Known(lanes) => Ok(lanes),
            Liveness::Unknown(reason) => Err(reason),
        }
    }
}

// chat lane は PID 無しでも running になり、spawning は disk 由来の placeholder の場合がある。
fn state_is_alive(state: &str) -> bool {
    matches!(state, "running" | "exiting")
}

pub fn running_lanes_in(snapshot: &serde_json::Value, repo_path: &Path) -> Vec<String> {
    let want = crate::capability::repo_manager_capability::normalize_path_key(repo_path);
    let Some(repos) = snapshot.get("repos").and_then(|p| p.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for repo in repos {
        let Some(path) = repo.get("repo_path").and_then(|p| p.as_str()) else {
            continue;
        };
        if crate::capability::repo_manager_capability::normalize_path_key(Path::new(path)) != want {
            continue;
        }
        let Some(lanes) = repo.get("lanes").and_then(|l| l.as_array()) else {
            continue;
        };
        for lane in lanes {
            let alive = lane
                .get("state")
                .and_then(|s| s.as_str())
                .is_some_and(state_is_alive);
            if !alive {
                continue;
            }
            if let Some(name) = lane
                .get("address")
                .and_then(|a| a.get("name"))
                .and_then(|n| n.as_str())
            {
                out.push(name.to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(entries: &[(&str, &[(&str, &str)])]) -> serde_json::Value {
        let repos: Vec<serde_json::Value> = entries
            .iter()
            .map(|(path, lanes)| {
                let lanes: Vec<serde_json::Value> = lanes
                    .iter()
                    .map(|(name, state)| {
                        serde_json::json!({
                            "address": {"repo": "p", "name": name},
                            "state": state,
                            "pid": serde_json::Value::Null,
                        })
                    })
                    .collect();
                serde_json::json!({
                    "repo_name": "p",
                    "repo_path": path,
                    "lanes": lanes,
                })
            })
            .collect();
        serde_json::json!({ "repos": repos })
    }

    #[test]
    fn only_alive_states_count_as_running() {
        let v = snapshot(&[(
            "/tmp/vp-liveness-a",
            &[
                ("live", "running"),
                ("closing", "exiting"),
                ("placeholder", "spawning"),
                ("gone", "dead"),
            ],
        )]);
        let running = running_lanes_in(&v, Path::new("/tmp/vp-liveness-a"));
        assert_eq!(running, vec!["live".to_string(), "closing".to_string()]);
    }

    #[test]
    fn disk_placeholder_does_not_block_cleanup() {
        let v = snapshot(&[("/tmp/vp-liveness-b", &[("idle", "spawning")])]);
        assert!(running_lanes_in(&v, Path::new("/tmp/vp-liveness-b")).is_empty());
    }

    #[test]
    fn other_repos_are_filtered_out() {
        let v = snapshot(&[
            ("/tmp/vp-liveness-mine", &[("shared-name", "running")]),
            ("/tmp/vp-liveness-other", &[("shared-name", "running")]),
        ]);
        assert_eq!(
            running_lanes_in(&v, Path::new("/tmp/vp-liveness-mine")),
            vec!["shared-name".to_string()]
        );
    }

    #[test]
    fn absent_repo_yields_no_running_lanes() {
        let v = snapshot(&[("/tmp/vp-liveness-other", &[("w1", "running")])]);
        assert!(running_lanes_in(&v, Path::new("/tmp/vp-liveness-mine")).is_empty());
    }

    #[test]
    fn malformed_snapshot_is_empty_not_panic() {
        for v in [
            serde_json::json!({}),
            serde_json::json!({"repos": "not-an-array"}),
            serde_json::json!({"repos": [{"repo_path": 1}]}),
            serde_json::json!({"repos": [{"repo_path": "/tmp/x", "lanes": [{}]}]}),
        ] {
            assert!(running_lanes_in(&v, Path::new("/tmp/x")).is_empty());
        }
    }

    #[test]
    fn unknown_never_degrades_to_empty() {
        let unknown = Liveness::Unknown("Daemon 不達".to_string());
        assert_eq!(
            unknown.lanes_for_survey(),
            Err("Daemon 不達"),
            "不明は「稼働 lane が無い」ではない（理由ごと返る）"
        );
        let known = Liveness::Known(vec!["w1".to_string()]);
        assert_eq!(known.lanes_for_survey(), Ok(&["w1".to_string()][..]));
        let empty = Liveness::Known(Vec::new());
        assert_eq!(
            empty.lanes_for_survey(),
            Ok(&[][..]),
            "0 件は答えなので判定に進める"
        );
    }
}
