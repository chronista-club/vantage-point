use anyhow::Result;

use super::VpDb;

impl VpDb {
    pub async fn upsert_repo(
        &self,
        path: &str,
        name: &str,
        enabled: Option<bool>,
        atlas: Option<&str>,
        ord: i64,
    ) -> Result<()> {
        self.db
            .query(
                "INSERT INTO repos {
                    path: $path,
                    name: $name,
                    enabled: $enabled,
                    atlas: $atlas,
                    ord: $ord
                } ON DUPLICATE KEY UPDATE
                    name = $input.name,
                    enabled = $input.enabled,
                    atlas = $input.atlas,
                    ord = $input.ord",
            )
            .bind(("path", path.to_string()))
            .bind(("name", name.to_string()))
            .bind(("enabled", enabled))
            .bind(("atlas", atlas.map(str::to_string)))
            .bind(("ord", ord))
            .await
            .map_err(|e| anyhow::anyhow!("repo upsert 失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("repo upsert エラー: {}", e))?;
        Ok(())
    }

    pub async fn delete_repo(&self, path: &str) -> Result<()> {
        self.db
            .query("DELETE FROM repos WHERE path = $path")
            .bind(("path", path.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("repo 削除失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("repo 削除エラー: {}", e))?;
        Ok(())
    }

    pub async fn list_repos(&self) -> Result<Vec<serde_json::Value>> {
        let mut result = self
            .db
            .query("SELECT * FROM repos ORDER BY ord ASC")
            .await
            .map_err(|e| anyhow::anyhow!("repos 取得失敗: {}", e))?;
        let records: Vec<serde_json::Value> = result.take(0)?;
        Ok(records)
    }

    pub async fn export_repos(&self) -> Result<Vec<crate::repos_file::RepoEntry>> {
        let rows = self.list_repos().await?;
        Ok(rows
            .iter()
            .map(|v| crate::repos_file::RepoEntry {
                name: v
                    .get("name")
                    .and_then(|x| x.as_str())
                    .unwrap_or_default()
                    .to_string(),
                path: v
                    .get("path")
                    .and_then(|x| x.as_str())
                    .unwrap_or_default()
                    .to_string(),
                enabled: v.get("enabled").and_then(|x| x.as_bool()),
                atlas: v.get("atlas").and_then(|x| x.as_str()).map(str::to_string),
            })
            .collect())
    }

    pub async fn import_repos(&self, entries: &[crate::repos_file::RepoEntry]) -> Result<()> {
        for (i, e) in entries.iter().enumerate() {
            self.upsert_repo(&e.path, &e.name, e.enabled, e.atlas.as_deref(), i as i64)
                .await?;
        }
        Ok(())
    }

    pub async fn replace_all_repos(&self, entries: &[crate::repos_file::RepoEntry]) -> Result<()> {
        self.db
            .query("DELETE FROM repos")
            .await
            .map_err(|e| anyhow::anyhow!("repos 全削除失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("repos 全削除エラー: {}", e))?;
        self.import_repos(entries).await
    }
}

#[cfg(test)]
mod tests {
    use crate::repos_file::RepoEntry;

    use super::VpDb;

    #[tokio::test]
    async fn atlas_override_survives_db_round_trip() {
        let db = VpDb::connect_mem().await.expect("mem db");
        db.define_schema().await.expect("schema");
        let entries = vec![
            RepoEntry {
                name: "inherit".into(),
                path: "/repos/a".into(),
                ..Default::default()
            },
            RepoEntry {
                name: "promoted".into(),
                path: "/repos/b".into(),
                // UUID の形の Atlas ID でも文字列のまま往復する
                atlas: Some("0193f1c2-7a5e-7c3b-9d21-3f4a5b6c7d8e".into()),
                ..Default::default()
            },
            RepoEntry {
                name: "opted-out".into(),
                path: "/repos/c".into(),
                atlas: Some(String::new()),
                ..Default::default()
            },
            RepoEntry {
                name: "multi".into(),
                path: "/repos/d".into(),
                // 複数所属（カンマ区切り、先頭 = Primary）も文字列のまま往復する
                atlas: Some("creo-memories,plugins".into()),
                ..Default::default()
            },
        ];
        db.replace_all_repos(&entries).await.expect("replace");
        let back = db.export_repos().await.expect("export");
        let atlases: Vec<Option<&str>> = back.iter().map(|e| e.atlas.as_deref()).collect();
        assert_eq!(
            atlases,
            vec![
                None,
                Some("0193f1c2-7a5e-7c3b-9d21-3f4a5b6c7d8e"),
                Some(""),
                Some("creo-memories,plugins")
            ]
        );
    }
}
