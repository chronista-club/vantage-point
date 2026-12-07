use std::sync::Arc;

use anyhow::Result;
use surrealdb::Surreal;
use surrealdb::engine::any::Any;

use crate::repo::delegation::{Delegation, DelegationState, Outcome};

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// `CONTENT { id: $id }` で bare id を入れても SELECT * の返却 id は record id 形式になりうるため剥がす。
fn extract_record_local_id(id_value: &serde_json::Value, table: &str) -> String {
    if let Some(s) = id_value.as_str() {
        let prefix = format!("{table}:");
        return s
            .strip_prefix(&prefix)
            .unwrap_or(s)
            .trim_matches('`')
            .to_string();
    }
    id_value["id"]
        .as_str()
        .or_else(|| id_value["String"].as_str())
        .unwrap_or_default()
        .to_string()
}

#[derive(Clone)]
pub(crate) struct DelegationStore {
    db: Arc<Surreal<Any>>,
}

impl DelegationStore {
    pub(crate) fn new(db: Arc<Surreal<Any>>) -> Self {
        Self { db }
    }

    pub(crate) async fn create(
        &self,
        id: &str,
        requester: &str,
        doer: &str,
        task: &str,
    ) -> Result<Delegation> {
        let now = now_ms();
        self.db
            .query(
                r#"
                CREATE type::record('delegations', $id) CONTENT {
                    id: $id, requester: $requester, doer: $doer, task: $task,
                    state: 'active', outcome: NONE,
                    created_at: $now, updated_at: $now, delivered: false
                }
                "#,
            )
            .bind(("id", id.to_string()))
            .bind(("requester", requester.to_string()))
            .bind(("doer", doer.to_string()))
            .bind(("task", task.to_string()))
            .bind(("now", now))
            .await
            .map_err(|e| anyhow::anyhow!("delegation create failed: {e}"))?
            .check()
            .map_err(|e| anyhow::anyhow!("delegation create check failed: {e}"))?;
        self.get(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("delegation create: not found after insert"))
    }

    pub(crate) async fn get(&self, id: &str) -> Result<Option<Delegation>> {
        let mut res = self
            .db
            .query("SELECT * FROM type::record('delegations', $id);")
            .bind(("id", id.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("delegation get failed: {e}"))?;
        let rows: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("delegation get take failed: {e}"))?;
        match rows.first() {
            Some(row) => Ok(Some(Self::row_to_delegation(row)?)),
            None => Ok(None),
        }
    }

    pub(crate) async fn apply_complete(
        &self,
        id: &str,
        outcome: &Outcome,
    ) -> Result<Option<Delegation>> {
        let new_state = match outcome {
            Outcome::Done { .. } => "done",
            Outcome::Failed { .. } => "failed",
            Outcome::NeedsInput { .. } => "awaiting_response",
        };
        let outcome_val = serde_json::to_value(outcome)
            .map_err(|e| anyhow::anyhow!("delegation outcome serialize: {e}"))?;
        // SurrealDB の `UPDATE type::record(id)` は未知 id を upsert するので、先に存在を確かめる。
        if self.get(id).await?.is_none() {
            return Ok(None);
        }
        self.db
            .query(
                r#"
                UPDATE type::record('delegations', $id) SET
                    state = $state, outcome = $outcome, updated_at = $now, delivered = false;
                "#,
            )
            .bind(("id", id.to_string()))
            .bind(("state", new_state.to_string()))
            .bind(("outcome", outcome_val))
            .bind(("now", now_ms()))
            .await
            .map_err(|e| anyhow::anyhow!("delegation apply_complete failed: {e}"))?
            .check()
            .map_err(|e| anyhow::anyhow!("delegation apply_complete check failed: {e}"))?;
        self.get(id).await
    }

    pub(crate) async fn apply_respond(&self, id: &str) -> Result<Option<Delegation>> {
        if self.get(id).await?.is_none() {
            return Ok(None);
        }
        self.db
            .query(
                r#"
                UPDATE type::record('delegations', $id) SET
                    state = 'active', outcome = NONE, updated_at = $now, delivered = false;
                "#,
            )
            .bind(("id", id.to_string()))
            .bind(("now", now_ms()))
            .await
            .map_err(|e| anyhow::anyhow!("delegation apply_respond failed: {e}"))?
            .check()
            .map_err(|e| anyhow::anyhow!("delegation apply_respond check failed: {e}"))?;
        self.get(id).await
    }

    pub(crate) async fn mark_delivered(&self, id: &str, delivered: bool) -> Result<()> {
        self.db
            .query(
                "UPDATE type::record('delegations', $id) SET delivered = $delivered, updated_at = $now;",
            )
            .bind(("id", id.to_string()))
            .bind(("delivered", delivered))
            .bind(("now", now_ms()))
            .await
            .map_err(|e| anyhow::anyhow!("delegation mark_delivered failed: {e}"))?
            .check()
            .map_err(|e| anyhow::anyhow!("delegation mark_delivered check failed: {e}"))?;
        Ok(())
    }

    pub(crate) async fn list_undelivered(&self) -> Result<Vec<Delegation>> {
        let mut res = self
            .db
            .query("SELECT * FROM delegations WHERE delivered = false;")
            .await
            .map_err(|e| anyhow::anyhow!("delegation list_undelivered failed: {e}"))?;
        let rows: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("delegation list_undelivered take failed: {e}"))?;
        rows.iter().map(Self::row_to_delegation).collect()
    }

    pub(crate) async fn list_stale_open(&self, cutoff_ms: i64) -> Result<Vec<Delegation>> {
        let mut res = self
            .db
            .query(
                "SELECT * FROM delegations \
                 WHERE (state = 'active' OR state = 'awaiting_response') AND updated_at < $cutoff;",
            )
            .bind(("cutoff", cutoff_ms))
            .await
            .map_err(|e| anyhow::anyhow!("delegation list_stale_open failed: {e}"))?;
        let rows: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("delegation list_stale_open take failed: {e}"))?;
        rows.iter().map(Self::row_to_delegation).collect()
    }

    pub(crate) async fn fail_timeout(&self, id: &str) -> Result<Option<Delegation>> {
        if self.get(id).await?.is_none() {
            return Ok(None);
        }
        // state ガード: 判定後に doer が complete していたら no-op（正常完了を timeout で上書きしない）。
        self.db
            .query(
                r#"
                UPDATE type::record('delegations', $id) SET
                    state = 'failed',
                    outcome = { kind: 'failed', reason: 'timeout' },
                    updated_at = $now, delivered = false
                WHERE state = 'active' OR state = 'awaiting_response';
                "#,
            )
            .bind(("id", id.to_string()))
            .bind(("now", now_ms()))
            .await
            .map_err(|e| anyhow::anyhow!("delegation fail_timeout failed: {e}"))?
            .check()
            .map_err(|e| anyhow::anyhow!("delegation fail_timeout check failed: {e}"))?;
        self.get(id).await
    }

    pub(crate) async fn poll_for_agent(&self, agent: &str) -> Result<Vec<Delegation>> {
        let mut res = self
            .db
            .query(
                "SELECT * FROM delegations \
                 WHERE delivered = false AND (requester = $agent OR doer = $agent);",
            )
            .bind(("agent", agent.to_string()))
            .await
            .map_err(|e| anyhow::anyhow!("delegation poll_for_agent failed: {e}"))?;
        let rows: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("delegation poll_for_agent take failed: {e}"))?;
        rows.iter().map(Self::row_to_delegation).collect()
    }

    pub(crate) async fn list_all(&self) -> Result<Vec<Delegation>> {
        let mut res = self
            .db
            .query("SELECT * FROM delegations ORDER BY created_at ASC;")
            .await
            .map_err(|e| anyhow::anyhow!("delegation list_all failed: {e}"))?;
        let rows: Vec<serde_json::Value> = res
            .take(0)
            .map_err(|e| anyhow::anyhow!("delegation list_all take failed: {e}"))?;
        rows.iter().map(Self::row_to_delegation).collect()
    }

    fn row_to_delegation(row: &serde_json::Value) -> Result<Delegation> {
        let id = extract_record_local_id(&row["id"], "delegations");
        let state: DelegationState = serde_json::from_value(row["state"].clone())
            .map_err(|e| anyhow::anyhow!("delegation row state parse ({}): {e}", row["state"]))?;
        let outcome: Option<Outcome> = if row["outcome"].is_null() {
            None
        } else {
            serde_json::from_value(row["outcome"].clone()).ok()
        };
        Ok(Delegation {
            id,
            requester: row["requester"].as_str().unwrap_or_default().to_string(),
            doer: row["doer"].as_str().unwrap_or_default().to_string(),
            task: row["task"].as_str().unwrap_or_default().to_string(),
            state,
            outcome,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::VpDb;

    async fn make_store() -> DelegationStore {
        let db = VpDb::connect_mem().await.unwrap();
        db.define_schema().await.unwrap();
        DelegationStore::new(Arc::new(db.inner().clone()))
    }

    #[tokio::test]
    async fn create_then_get_roundtrip() {
        let store = make_store().await;
        let d = store
            .create("dlg-1", "agent@vp", "agent@vp/w1", "DB schema を書く")
            .await
            .unwrap();
        assert_eq!(d.id, "dlg-1");
        assert_eq!(d.requester, "agent@vp");
        assert_eq!(d.doer, "agent@vp/w1");
        assert_eq!(d.state, DelegationState::Active);
        assert!(d.outcome.is_none());

        let got = store.get("dlg-1").await.unwrap().unwrap();
        assert_eq!(got.task, "DB schema を書く");
        assert_eq!(got.state, DelegationState::Active);
    }

    #[tokio::test]
    async fn complete_done_and_failed_and_needsinput_transitions() {
        let store = make_store().await;
        store
            .create("dlg-d", "agent@vp", "agent@vp/w1", "t")
            .await
            .unwrap();
        let done = store
            .apply_complete(
                "dlg-d",
                &Outcome::Done {
                    result: "ok".into(),
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(done.state, DelegationState::Done);
        assert!(matches!(done.outcome, Some(Outcome::Done { result }) if result == "ok"));

        store
            .apply_complete(
                "dlg-d",
                &Outcome::NeedsInput {
                    question: "q?".into(),
                },
            )
            .await
            .unwrap();
        let ni = store.get("dlg-d").await.unwrap().unwrap();
        assert_eq!(ni.state, DelegationState::AwaitingResponse);
        let back = store.apply_respond("dlg-d").await.unwrap().unwrap();
        assert_eq!(back.state, DelegationState::Active);
        assert!(back.outcome.is_none());
    }

    #[tokio::test]
    async fn unknown_id_complete_returns_none() {
        let store = make_store().await;
        let res = store
            .apply_complete("dlg-none", &Outcome::Failed { reason: "x".into() })
            .await
            .unwrap();
        assert!(res.is_none(), "未知 id は None（UPDATE no-op）");
    }

    #[tokio::test]
    async fn reconcile_queries_and_fail_timeout() {
        let store = make_store().await;
        store
            .create("dlg-a", "agent@vp", "agent@vp/w", "ta")
            .await
            .unwrap();
        store
            .create("dlg-b", "agent@vp", "agent@vp/w", "tb")
            .await
            .unwrap();

        let undeliv = store.list_undelivered().await.unwrap();
        assert_eq!(undeliv.len(), 2);
        store.mark_delivered("dlg-a", true).await.unwrap();
        let undeliv = store.list_undelivered().await.unwrap();
        assert_eq!(undeliv.len(), 1);
        assert_eq!(undeliv[0].id, "dlg-b");

        let now = chrono::Utc::now().timestamp_millis();
        let stale = store.list_stale_open(now + 10_000).await.unwrap();
        assert_eq!(stale.len(), 2, "active な未終了が stale 候補");

        let failed = store.fail_timeout("dlg-a").await.unwrap().unwrap();
        assert_eq!(failed.state, DelegationState::Failed);
        assert!(matches!(failed.outcome, Some(Outcome::Failed { reason }) if reason == "timeout"));
        let undeliv = store.list_undelivered().await.unwrap();
        assert!(undeliv.iter().any(|d| d.id == "dlg-a"));
        let stale = store.list_stale_open(now + 10_000).await.unwrap();
        assert!(stale.iter().all(|d| d.id != "dlg-a"));

        assert!(store.fail_timeout("dlg-none").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn list_all_returns_every_record_regardless_of_state() {
        let store = make_store().await;
        store.create("dlg-1", "a@vp", "a@vp/w", "t1").await.unwrap();
        store.create("dlg-2", "a@vp", "a@vp/w", "t2").await.unwrap();
        store.create("dlg-3", "a@vp", "a@vp/w", "t3").await.unwrap();
        store
            .apply_complete(
                "dlg-2",
                &Outcome::Done {
                    result: "ok".into(),
                },
            )
            .await
            .unwrap();
        store.mark_delivered("dlg-1", true).await.unwrap();

        let all = store.list_all().await.unwrap();
        assert_eq!(
            all.len(),
            3,
            "状態に関わらず全 record を観測 surface に出す"
        );
        let ids: Vec<&str> = all.iter().map(|d| d.id.as_str()).collect();
        assert!(["dlg-1", "dlg-2", "dlg-3"].iter().all(|i| ids.contains(i)));
        let done = all.iter().find(|d| d.id == "dlg-2").unwrap();
        assert_eq!(done.state, DelegationState::Done);

        let empty = make_store().await;
        assert!(empty.list_all().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn poll_for_agent_returns_involved_undelivered() {
        let store = make_store().await;
        store
            .create("dlg-1", "agent@vp", "agent@vp/w", "t")
            .await
            .unwrap();
        store
            .create("dlg-2", "agent@other", "agent@x/w", "t")
            .await
            .unwrap();

        let mine = store.poll_for_agent("agent@vp").await.unwrap();
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].id, "dlg-1");
        let as_doer = store.poll_for_agent("agent@vp/w").await.unwrap();
        assert_eq!(as_doer.len(), 1);
        store.mark_delivered("dlg-1", true).await.unwrap();
        assert!(store.poll_for_agent("agent@vp").await.unwrap().is_empty());
        assert!(
            store
                .poll_for_agent("agent@nobody")
                .await
                .unwrap()
                .is_empty()
        );
    }
}
