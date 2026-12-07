use anyhow::Result;

use super::VpDb;

impl VpDb {
    pub async fn upsert_host_origin(&self, repo_path: &str, lane_id: &str) -> Result<()> {
        self.db
            .query(
                "INSERT INTO host_origin {
                    repo_path: $repo_path,
                    lane_id: $lane_id,
                    updated_at: time::now()
                } ON DUPLICATE KEY UPDATE
                    lane_id = $input.lane_id,
                    updated_at = time::now()",
            )
            .bind(("repo_path", repo_path.to_string()))
            .bind(("lane_id", lane_id.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("host_origin upsert 失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("host_origin upsert エラー: {}", e))?;
        Ok(())
    }

    pub async fn get_host_origin(&self, repo_path: &str) -> Result<Option<String>> {
        let mut result = self
            .db
            .query("SELECT lane_id FROM host_origin WHERE repo_path = $path")
            .bind(("path", repo_path.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("host_origin 取得失敗: {}", e))?;
        let rows: Vec<serde_json::Value> = result.take(0)?;
        Ok(rows
            .first()
            .and_then(|v| v.get("lane_id"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()))
    }

    pub async fn replace_lane_order(&self, repo_path: &str, order: &[String]) -> Result<()> {
        self.db
            .query("DELETE host_lane_order WHERE repo_path = $p")
            .bind(("p", repo_path.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("lane 並び順の削除失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("lane 並び順の削除エラー: {}", e))?;
        for (i, lane_id) in order.iter().enumerate() {
            self.db
                .query(
                    "CREATE host_lane_order SET
                        repo_path = $p, lane_id = $id, ord = $ord, updated_at = time::now()",
                )
                .bind(("p", repo_path.to_string()))
                .bind(("id", lane_id.clone()))
                .bind(("ord", i as i64))
                .await
                .map_err(|e| anyhow::anyhow!("lane 並び順の永続失敗: {}", e))?
                .check()
                .map_err(|e| anyhow::anyhow!("lane 並び順の永続エラー: {}", e))?;
        }
        Ok(())
    }

    pub async fn list_lane_order(
        &self,
        repo_path: &str,
    ) -> Result<std::collections::HashMap<String, i64>> {
        let mut result = self
            .db
            .query("SELECT lane_id, ord FROM host_lane_order WHERE repo_path = $p")
            .bind(("p", repo_path.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("lane 並び順の取得失敗: {}", e))?;
        let rows: Vec<serde_json::Value> = result.take(0)?;
        Ok(rows
            .into_iter()
            .filter_map(|v| {
                let id = v.get("lane_id")?.as_str()?.to_string();
                let ord = v.get("ord")?.as_i64()?;
                Some((id, ord))
            })
            .collect())
    }

    pub async fn delete_lane_order_for_repo(&self, repo_path: &str) -> Result<()> {
        self.db
            .query("DELETE host_lane_order WHERE repo_path = $p")
            .bind(("p", repo_path.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("lane 並び順の全削除失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("lane 並び順の全削除エラー: {}", e))?;
        Ok(())
    }

    fn farewell_row(v: &serde_json::Value) -> Option<crate::host::ledger::FarewellEntry> {
        Some(crate::host::ledger::FarewellEntry {
            lane_id: v.get("lane_id")?.as_str()?.to_string(),
            lane_name: v
                .get("lane_name")
                .and_then(|n| n.as_str())
                .unwrap_or_default()
                .to_string(),
            kind: crate::host::ledger::FarewellKind::from_label(v.get("kind")?.as_str()?)?,
            reason: v
                .get("reason")
                .and_then(|r| r.as_str())
                .unwrap_or_default()
                .to_string(),
            streak: v.get("streak").and_then(|s| s.as_u64()).unwrap_or(1) as u32,
            first_seen_at: v
                .get("first_seen_at")
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .to_string(),
            last_seen_at: v
                .get("last_seen_at")
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .to_string(),
            ongoing: v.get("ongoing").and_then(|o| o.as_bool()).unwrap_or(false),
        })
    }

    pub async fn get_open_farewell(
        &self,
        repo_path: &str,
        lane_id: &str,
    ) -> Result<Option<crate::host::ledger::FarewellEntry>> {
        let mut result = self
            .db
            .query(
                "SELECT * FROM host_farewell
                 WHERE repo_path = $p AND lane_id = $id AND ongoing = true LIMIT 1",
            )
            .bind(("p", repo_path.to_string()))
            .bind(("id", lane_id.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("host_farewell 取得失敗: {}", e))?;
        let rows: Vec<serde_json::Value> = result.take(0)?;
        Ok(rows.first().and_then(Self::farewell_row))
    }

    pub async fn create_farewell_entry(
        &self,
        repo_path: &str,
        entry: &crate::host::ledger::FarewellEntry,
    ) -> Result<()> {
        self.db
            .query(
                "CREATE host_farewell SET
                    repo_path = $p, lane_id = $id, lane_name = $name, kind = $kind,
                    reason = $reason, streak = $streak,
                    first_seen_at = $first, last_seen_at = $last, ongoing = $ongoing",
            )
            .bind(("p", repo_path.to_string()))
            .bind(("id", entry.lane_id.clone()))
            .bind(("name", entry.lane_name.clone()))
            .bind(("kind", entry.kind.as_str().to_string()))
            .bind(("reason", entry.reason.clone()))
            .bind(("streak", entry.streak as i64))
            .bind(("first", entry.first_seen_at.clone()))
            .bind(("last", entry.last_seen_at.clone()))
            .bind(("ongoing", entry.ongoing))
            .await
            .map_err(|e| anyhow::anyhow!("host_farewell 追加失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("host_farewell 追加エラー: {}", e))?;
        Ok(())
    }

    pub async fn extend_open_farewell(
        &self,
        repo_path: &str,
        lane_id: &str,
        streak: u32,
        reason: &str,
        last_seen_at: &str,
    ) -> Result<()> {
        self.db
            .query(
                "UPDATE host_farewell SET streak = $streak, reason = $reason, last_seen_at = $last
                 WHERE repo_path = $p AND lane_id = $id AND ongoing = true",
            )
            .bind(("p", repo_path.to_string()))
            .bind(("id", lane_id.to_string()))
            .bind(("streak", streak as i64))
            .bind(("reason", reason.to_string()))
            .bind(("last", last_seen_at.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("host_farewell 更新失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("host_farewell 更新エラー: {}", e))?;
        Ok(())
    }

    pub async fn close_open_farewell(&self, repo_path: &str, lane_id: &str) -> Result<()> {
        self.db
            .query(
                "UPDATE host_farewell SET ongoing = false
                 WHERE repo_path = $p AND lane_id = $id AND ongoing = true",
            )
            .bind(("p", repo_path.to_string()))
            .bind(("id", lane_id.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("host_farewell 終端失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("host_farewell 終端エラー: {}", e))?;
        Ok(())
    }

    pub async fn list_open_farewells(
        &self,
        repo_path: &str,
    ) -> Result<Vec<crate::host::ledger::FarewellEntry>> {
        let mut result = self
            .db
            .query("SELECT * FROM host_farewell WHERE repo_path = $p AND ongoing = true")
            .bind(("p", repo_path.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("host_farewell 滞留取得失敗: {}", e))?;
        let rows: Vec<serde_json::Value> = result.take(0)?;
        Ok(rows.iter().filter_map(Self::farewell_row).collect())
    }

    pub async fn list_farewell_entries(
        &self,
        repo_path: &str,
        limit: usize,
    ) -> Result<Vec<crate::host::ledger::FarewellEntry>> {
        let mut result = self
            .db
            .query("SELECT * FROM host_farewell WHERE repo_path = $p ORDER BY last_seen_at DESC")
            .bind(("p", repo_path.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("host_farewell 履歴取得失敗: {}", e))?;
        let rows: Vec<serde_json::Value> = result.take(0)?;
        let mut entries: Vec<crate::host::ledger::FarewellEntry> =
            rows.iter().filter_map(Self::farewell_row).collect();
        if limit > 0 {
            entries.truncate(limit);
        }
        Ok(entries)
    }

    pub async fn delete_farewell_entries_for_repo(&self, repo_path: &str) -> Result<()> {
        self.db
            .query("DELETE host_farewell WHERE repo_path = $p")
            .bind(("p", repo_path.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("host_farewell 全削除失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("host_farewell 全削除エラー: {}", e))?;
        Ok(())
    }

    pub async fn delete_host_origin(&self, repo_path: &str) -> Result<()> {
        self.db
            .query("DELETE FROM host_origin WHERE repo_path = $path")
            .bind(("path", repo_path.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("host_origin 削除失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("host_origin 削除エラー: {}", e))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::db::make_test_db;

    #[tokio::test]
    async fn test_host_origin_round_trip() {
        let db = make_test_db().await;

        assert!(db.get_host_origin("/repos/vp").await.unwrap().is_none());

        db.upsert_host_origin("/repos/vp", "id-alpha")
            .await
            .unwrap();
        assert_eq!(
            db.get_host_origin("/repos/vp").await.unwrap().as_deref(),
            Some("id-alpha")
        );

        db.upsert_host_origin("/repos/nexus", "id-beta")
            .await
            .unwrap();
        assert_eq!(
            db.get_host_origin("/repos/vp").await.unwrap().as_deref(),
            Some("id-alpha"),
            "他 repo の指定に引きずられない"
        );

        db.upsert_host_origin("/repos/vp", "id-gamma")
            .await
            .unwrap();
        assert_eq!(
            db.get_host_origin("/repos/vp").await.unwrap().as_deref(),
            Some("id-gamma"),
            "UNIQUE index により上書きされる"
        );

        db.delete_host_origin("/repos/vp").await.unwrap();
        assert!(db.get_host_origin("/repos/vp").await.unwrap().is_none());
        assert_eq!(
            db.get_host_origin("/repos/nexus").await.unwrap().as_deref(),
            Some("id-beta"),
            "削除は repo scope に閉じる"
        );
    }
}
