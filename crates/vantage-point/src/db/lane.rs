use anyhow::Result;

use super::VpDb;

impl VpDb {
    pub async fn upsert_active_lane(&self, repo_path: &str, lane_address: &str) -> Result<()> {
        self.db
            .query(
                "INSERT INTO active_lane {
                    repo_path: $repo_path,
                    lane_address: $lane_address,
                    updated_at: time::now()
                } ON DUPLICATE KEY UPDATE
                    lane_address = $input.lane_address,
                    updated_at = time::now()",
            )
            .bind(("repo_path", repo_path.to_string()))
            .bind(("lane_address", lane_address.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("active_lane upsert 失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("active_lane upsert エラー: {}", e))?;
        Ok(())
    }

    pub async fn list_active_lanes(&self) -> Result<Vec<(String, String)>> {
        let mut result = self
            .db
            .query("SELECT repo_path, lane_address FROM active_lane")
            .await
            .map_err(|e| anyhow::anyhow!("active_lane 取得失敗: {}", e))?;
        let rows: Vec<serde_json::Value> = result.take(0)?;
        Ok(rows
            .into_iter()
            .filter_map(|v| {
                let path = v.get("repo_path")?.as_str()?.to_string();
                let addr = v.get("lane_address")?.as_str()?.to_string();
                Some((path, addr))
            })
            .collect())
    }

    pub async fn delete_active_lane(&self, repo_path: &str) -> Result<()> {
        self.db
            .query("DELETE FROM active_lane WHERE repo_path = $path")
            .bind(("path", repo_path.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("active_lane 削除失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("active_lane 削除エラー: {}", e))?;
        Ok(())
    }

    pub async fn upsert_lane(
        &self,
        repo_path: &str,
        lane: &crate::repo::lane::LaneInfo,
    ) -> Result<()> {
        let address = lane.address.to_string();
        let descriptor = serde_json::to_value(lane)
            .map_err(|e| anyhow::anyhow!("lane descriptor serialize 失敗: {}", e))?;
        self.db
            .query(
                "DELETE lane WHERE repo_path = $p AND address = $a;
                 CREATE lane CONTENT {
                    repo_path: $p,
                    address: $a,
                    descriptor: $descriptor,
                    updated_at: time::now()
                 }",
            )
            .bind(("p", repo_path.to_string()))
            .bind(("a", address))
            .bind(("descriptor", descriptor))
            .await
            .map_err(|e| anyhow::anyhow!("lane upsert 失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("lane upsert エラー: {}", e))?;
        Ok(())
    }

    pub async fn delete_lane(&self, repo_path: &str, address: &str) -> Result<()> {
        self.db
            .query("DELETE lane WHERE repo_path = $p AND address = $a")
            .bind(("p", repo_path.to_string()))
            .bind(("a", address.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("lane 削除失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("lane 削除エラー: {}", e))?;
        Ok(())
    }

    pub async fn delete_lanes_for_repo(&self, repo_path: &str) -> Result<()> {
        self.db
            .query("DELETE lane WHERE repo_path = $p")
            .bind(("p", repo_path.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("repo lane 全削除失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("repo lane 全削除エラー: {}", e))?;
        Ok(())
    }

    pub async fn replace_lanes_for_repo(
        &self,
        repo_path: &str,
        lanes: &[crate::repo::lane::LaneInfo],
    ) -> Result<()> {
        self.delete_lanes_for_repo(repo_path).await?;
        for lane in lanes {
            self.upsert_lane(repo_path, lane).await?;
        }
        Ok(())
    }

    pub async fn list_lanes(&self) -> Result<Vec<(String, crate::repo::lane::LaneInfo)>> {
        let mut result = self
            .db
            .query("SELECT repo_path, descriptor FROM lane")
            .await
            .map_err(|e| anyhow::anyhow!("lane 取得失敗: {}", e))?;
        let rows: Vec<serde_json::Value> = result.take(0)?;
        let mut out = Vec::with_capacity(rows.len());
        for v in rows {
            let Some(path) = v.get("repo_path").and_then(|x| x.as_str()) else {
                continue;
            };
            let Some(desc_val) = v.get("descriptor") else {
                continue;
            };
            match serde_json::from_value::<crate::repo::lane::LaneInfo>(desc_val.clone()) {
                Ok(info) => out.push((path.to_string(), info)),
                Err(e) => tracing::warn!("lane descriptor deserialize 失敗 (skip): {}", e),
            }
        }
        Ok(out)
    }

    pub async fn upsert_lane_lifecycle(
        &self,
        repo_path: &str,
        address: &str,
        lifecycle: &str,
    ) -> Result<()> {
        self.db
            .query(
                "DELETE lane_lifecycle WHERE repo_path = $p AND address = $a;
                 CREATE lane_lifecycle CONTENT {
                    repo_path: $p,
                    address: $a,
                    lifecycle: $lc,
                    updated_at: time::now()
                 }",
            )
            .bind(("p", repo_path.to_string()))
            .bind(("a", address.to_string()))
            .bind(("lc", lifecycle.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("lane_lifecycle upsert 失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("lane_lifecycle upsert エラー: {}", e))?;
        Ok(())
    }

    pub async fn list_lane_lifecycles(&self) -> Result<Vec<(String, String, String)>> {
        let mut result = self
            .db
            .query("SELECT repo_path, address, lifecycle FROM lane_lifecycle")
            .await
            .map_err(|e| anyhow::anyhow!("lane_lifecycle 取得失敗: {}", e))?;
        let rows: Vec<serde_json::Value> = result.take(0)?;
        Ok(rows
            .into_iter()
            .filter_map(|v| {
                let p = v.get("repo_path")?.as_str()?.to_string();
                let a = v.get("address")?.as_str()?.to_string();
                let lc = v.get("lifecycle")?.as_str()?.to_string();
                Some((p, a, lc))
            })
            .collect())
    }

    pub async fn delete_lane_lifecycle(&self, repo_path: &str, address: &str) -> Result<()> {
        self.db
            .query("DELETE lane_lifecycle WHERE repo_path = $p AND address = $a")
            .bind(("p", repo_path.to_string()))
            .bind(("a", address.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("lane_lifecycle 削除失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("lane_lifecycle 削除エラー: {}", e))?;
        Ok(())
    }

    pub async fn delete_lane_lifecycles_for_repo(&self, repo_path: &str) -> Result<()> {
        self.db
            .query("DELETE lane_lifecycle WHERE repo_path = $p")
            .bind(("p", repo_path.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("repo lane_lifecycle 全削除失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("repo lane_lifecycle 全削除エラー: {}", e))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::db::make_test_db;

    #[tokio::test]
    async fn test_active_lane_upsert_and_list() {
        let db = make_test_db().await;

        assert!(db.list_active_lanes().await.unwrap().is_empty());

        db.upsert_active_lane("/repos/vp", "vp/root").await.unwrap();
        db.upsert_active_lane("/repos/nexus", "nexus/sub/foo")
            .await
            .unwrap();

        let mut rows = db.list_active_lanes().await.unwrap();
        rows.sort();
        assert_eq!(
            rows,
            vec![
                ("/repos/nexus".to_string(), "nexus/sub/foo".to_string()),
                ("/repos/vp".to_string(), "vp/root".to_string()),
            ]
        );

        db.upsert_active_lane("/repos/vp", "vp/sub/bar")
            .await
            .unwrap();
        let rows = db.list_active_lanes().await.unwrap();
        assert_eq!(rows.len(), 2, "同 repo は置換、 件数は増えない");
        assert!(rows.contains(&("/repos/vp".to_string(), "vp/sub/bar".to_string())));

        db.delete_active_lane("/repos/vp").await.unwrap();
        let rows = db.list_active_lanes().await.unwrap();
        assert_eq!(rows.len(), 1, "削除した repo の active_lane は消える");
        assert_eq!(rows[0].0, "/repos/nexus", "他 repo は残る");
        db.delete_active_lane("/repos/absent").await.unwrap();
        assert_eq!(db.list_active_lanes().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_lane_upsert_list_and_delete() {
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        let db = make_test_db().await;

        assert!(db.list_lanes().await.unwrap().is_empty());

        let mk = |repo: &str, name: &str| LaneInfo {
            id: Default::default(),
            address: LaneAddress::new(repo, name),
            state: LaneState::Running,
            agent: "claude".to_string(),
            created_at: "2026-06-20T00:00:00Z".to_string(),
            pid: Some(1234),
            cwd: "/tmp".to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        };

        db.upsert_lane("/repos/vp", &mk("vp", "lead"))
            .await
            .unwrap();
        db.upsert_lane("/repos/vp", &mk("vp", "foo")).await.unwrap();
        db.upsert_lane("/repos/nexus", &mk("nexus", "lead"))
            .await
            .unwrap();

        let rows = db.list_lanes().await.unwrap();
        assert_eq!(rows.len(), 3, "3 lane descriptor が round-trip する");

        let vp_main = rows
            .iter()
            .find(|(p, l)| p == "/repos/vp" && l.address.is_root())
            .expect("vp root が読める");
        assert_eq!(vp_main.1.address.to_string(), "vp/lane/lead");
        assert_eq!(vp_main.1.agent, "claude");

        db.upsert_lane("/repos/vp", &mk("vp", "lead"))
            .await
            .unwrap();
        assert_eq!(
            db.list_lanes().await.unwrap().len(),
            3,
            "同 address の upsert は置換"
        );

        db.delete_lane("/repos/vp", "vp/lane/foo").await.unwrap();
        let rows = db.list_lanes().await.unwrap();
        assert_eq!(rows.len(), 2);
        assert!(
            !rows
                .iter()
                .any(|(_, l)| l.address.to_string() == "vp/lane/foo"),
            "削除した lane は消える"
        );

        db.replace_lanes_for_repo("/repos/vp", &[mk("vp", "a"), mk("vp", "b")])
            .await
            .unwrap();
        let vp_lanes: Vec<_> = db
            .list_lanes()
            .await
            .unwrap()
            .into_iter()
            .filter(|(p, _)| p == "/repos/vp")
            .collect();
        assert_eq!(
            vp_lanes.len(),
            2,
            "snapshot で /repos/vp は 2 lane に全置換"
        );
        assert!(
            vp_lanes.iter().all(|(_, l)| !l.address.is_root()),
            "snapshot 後は root が消え sub のみ"
        );

        db.delete_lanes_for_repo("/repos/vp").await.unwrap();
        let rows = db.list_lanes().await.unwrap();
        assert_eq!(rows.len(), 1, "削除した repo の lane は消える");
        assert_eq!(rows[0].0, "/repos/nexus", "他 repo は残る");
    }

    #[tokio::test]
    async fn test_lane_lifecycle_upsert_list_delete() {
        let db = make_test_db().await;
        assert!(db.list_lane_lifecycles().await.unwrap().is_empty());

        db.upsert_lane_lifecycle("/repos/vp", "vp/foo", "provisioning")
            .await
            .unwrap();
        db.upsert_lane_lifecycle("/repos/vp", "vp/sub/bar", "ready")
            .await
            .unwrap();
        db.upsert_lane_lifecycle("/repos/nexus", "nexus/sub/x", "ready")
            .await
            .unwrap();
        assert_eq!(db.list_lane_lifecycles().await.unwrap().len(), 3);

        db.upsert_lane_lifecycle("/repos/vp", "vp/foo", "ready")
            .await
            .unwrap();
        let rows = db.list_lane_lifecycles().await.unwrap();
        assert_eq!(rows.len(), 3, "同 address は置換、 件数は増えない");
        assert!(
            rows.iter()
                .any(|(p, a, lc)| p == "/repos/vp" && a == "vp/foo" && lc == "ready"),
            "provisioning → ready に置換される"
        );

        db.delete_lane_lifecycle("/repos/vp", "vp/foo")
            .await
            .unwrap();
        assert_eq!(db.list_lane_lifecycles().await.unwrap().len(), 2);

        db.delete_lane_lifecycles_for_repo("/repos/vp")
            .await
            .unwrap();
        let rows = db.list_lane_lifecycles().await.unwrap();
        assert_eq!(rows.len(), 1, "削除した repo の lifecycle は消える");
        assert_eq!(rows[0].0, "/repos/nexus", "他 repo は残る");
    }
}
