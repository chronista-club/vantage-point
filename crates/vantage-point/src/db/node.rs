use anyhow::Result;

use super::VpDb;

impl VpDb {
    pub async fn load_or_create_node_id(&self) -> Result<crate::node::NodeId> {
        let mut result = self
            .db
            .query("SELECT VALUE node_id FROM node_identity:self")
            .await
            .map_err(|e| anyhow::anyhow!("node_id 取得失敗: {}", e))?;
        // 旧 row の node_id 不在は未発行として扱う。エラーのままだと空 ID で接続を続けうる。
        let existing: Vec<String> = result.take(0).unwrap_or_default();
        if let Some(id) = existing.into_iter().find(|s| !s.trim().is_empty()) {
            return Ok(crate::node::NodeId::from(id));
        }

        // IF NOT EXISTS は旧 field 定義を消さないため、必須の wld_id が残ると新行の作成を拒む。
        let id = crate::node::NodeId::generate();
        self.db
            .query(
                "REMOVE FIELD IF EXISTS wld_id ON node_identity;
                 DELETE node_identity:self;
                 CREATE node_identity:self CONTENT {
                    node_id: $node_id,
                    created_at: time::now()
                 }",
            )
            .bind(("node_id", id.as_str().to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("node_id 永続失敗: {}", e))?
            .check()
            .map_err(|e| anyhow::anyhow!("node_id 永続エラー: {}", e))?;
        tracing::info!("home-node identity 発行: node_id={}", id);
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use crate::db::make_test_db;

    #[tokio::test]
    async fn test_daemon_id_load_or_create_is_stable() {
        let db = make_test_db().await;

        let first = db.load_or_create_node_id().await.unwrap();
        assert!(
            first.as_str().starts_with("nd_1"),
            "EntId 形式 nd_1.. のはず: {first}"
        );

        let second = db.load_or_create_node_id().await.unwrap();
        assert_eq!(first, second, "node_id は singleton で安定して復元される");
    }

    #[tokio::test]
    async fn test_node_id_reissues_over_legacy_row() {
        let db = make_test_db().await;

        db.db
            .query(
                "REMOVE FIELD node_id ON node_identity;
                 DEFINE FIELD wld_id ON node_identity TYPE string;
                 DELETE node_identity:self;
                 CREATE node_identity:self CONTENT { wld_id: 'wld_legacy', created_at: time::now() };
                 DEFINE FIELD IF NOT EXISTS node_id ON node_identity TYPE string;",
            )
            .await
            .unwrap()
            .check()
            .unwrap();

        let id = db.load_or_create_node_id().await.unwrap();
        assert!(
            id.as_str().starts_with("nd_1"),
            "旧行の上から nd_ を再発行するはず: {id}"
        );

        let again = db.load_or_create_node_id().await.unwrap();
        assert_eq!(id, again, "再発行した id は以降安定して復元される");
    }
}
