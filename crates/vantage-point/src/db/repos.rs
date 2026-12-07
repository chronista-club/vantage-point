use anyhow::Result;

use super::VpDb;

impl VpDb {
    pub async fn upsert_repo(
        &self,
        path: &str,
        name: &str,
        enabled: Option<bool>,
        ord: i64,
    ) -> Result<()> {
        self.db
            .query(
                "INSERT INTO repos {
                    path: $path,
                    name: $name,
                    enabled: $enabled,
                    ord: $ord
                } ON DUPLICATE KEY UPDATE
                    name = $input.name,
                    enabled = $input.enabled,
                    ord = $input.ord",
            )
            .bind(("path", path.to_string()))
            .bind(("name", name.to_string()))
            .bind(("enabled", enabled))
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
            })
            .collect())
    }

    pub async fn import_repos(&self, entries: &[crate::repos_file::RepoEntry]) -> Result<()> {
        for (i, e) in entries.iter().enumerate() {
            self.upsert_repo(&e.path, &e.name, e.enabled, i as i64)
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
mod tests {}
