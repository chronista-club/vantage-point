use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LaneCmd {
    SpawnLane {
        repo_id: String,
        name: String,
        cwd: String,
        agent: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lane_cmd_serde_round_trip_spawn_lane() {
        let cmd = LaneCmd::SpawnLane {
            repo_id: "vantage-point".to_string(),
            name: "msg-test".to_string(),
            cwd: "/tmp/lanes/vantage-point-msg-test".to_string(),
            agent: "claude".to_string(),
        };
        let json = serde_json::to_string(&cmd).unwrap();
        assert!(json.contains(r#""kind":"spawn_lane""#));
        assert!(json.contains(r#""repo_id":"vantage-point""#));
        let restored: LaneCmd = serde_json::from_str(&json).unwrap();
        match restored {
            LaneCmd::SpawnLane {
                repo_id,
                name,
                cwd: _,
                agent,
            } => {
                assert_eq!(repo_id, "vantage-point");
                assert_eq!(name, "msg-test");
                assert_eq!(agent, "claude");
            }
        }
    }
}
