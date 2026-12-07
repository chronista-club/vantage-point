use std::collections::VecDeque;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

const RING_CAPACITY: usize = 2000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoggedEvent {
    pub seq: u64,
    pub ts: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default)]
    pub data: serde_json::Value,
}

#[derive(Clone, Default)]
pub struct EventLog {
    inner: Arc<RwLock<EventLogInner>>,
}

#[derive(Default)]
struct EventLogInner {
    ring: VecDeque<LoggedEvent>,
    next_seq: u64,
}

impl EventLog {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(EventLogInner {
                ring: VecDeque::new(),
                next_seq: 1,
            })),
        }
    }

    pub async fn emit(
        &self,
        kind: impl Into<String>,
        source: Option<String>,
        data: serde_json::Value,
    ) -> u64 {
        let mut inner = self.inner.write().await;
        let seq = inner.next_seq.max(1);
        inner.next_seq = seq + 1;
        inner.ring.push_back(LoggedEvent {
            seq,
            ts: chrono::Utc::now().to_rfc3339(),
            kind: kind.into(),
            source,
            data,
        });
        while inner.ring.len() > RING_CAPACITY {
            inner.ring.pop_front();
        }
        seq
    }

    /// `limit = 0` は上限なし（ring 全件）。
    pub async fn query(&self, since: u64, limit: usize) -> Vec<LoggedEvent> {
        let inner = self.inner.read().await;
        let it = inner.ring.iter().filter(|e| e.seq > since).cloned();
        if limit == 0 {
            it.collect()
        } else {
            it.take(limit).collect()
        }
    }

    pub async fn latest_seq(&self) -> u64 {
        let inner = self.inner.read().await;
        inner.ring.back().map(|e| e.seq).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn emit_assigns_monotonic_seq_from_1() {
        let log = EventLog::new();
        assert_eq!(log.emit("a", None, json!({})).await, 1);
        assert_eq!(log.emit("b", None, json!({})).await, 2);
        assert_eq!(log.emit("c", None, json!({})).await, 3);
        assert_eq!(log.latest_seq().await, 3);
    }

    #[tokio::test]
    async fn query_since_returns_newer_in_order() {
        let log = EventLog::new();
        for k in ["a", "b", "c", "d"] {
            log.emit(k, None, json!({})).await;
        }
        let got = log.query(2, 0).await;
        let kinds: Vec<&str> = got.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds, vec!["c", "d"], "seq>2 を古い順に返す");
        assert_eq!(got[0].seq, 3);
    }

    #[tokio::test]
    async fn query_respects_limit() {
        let log = EventLog::new();
        for _ in 0..5 {
            log.emit("x", None, json!({})).await;
        }
        assert_eq!(log.query(0, 2).await.len(), 2);
        assert_eq!(log.query(0, 0).await.len(), 5, "limit=0 は全件");
    }

    #[tokio::test]
    async fn ring_evicts_oldest_over_capacity() {
        let log = EventLog::new();
        for _ in 0..(RING_CAPACITY + 10) {
            log.emit("x", None, json!({})).await;
        }
        let all = log.query(0, 0).await;
        assert_eq!(all.len(), RING_CAPACITY, "cap を超えない");
        assert_eq!(all[0].seq, 11);
        assert_eq!(log.latest_seq().await, (RING_CAPACITY + 10) as u64);
    }

    #[tokio::test]
    async fn emit_records_kind_source_data() {
        let log = EventLog::new();
        log.emit(
            "build.done",
            Some("claude@vp/root".to_string()),
            json!({"exit": 0}),
        )
        .await;
        let e = &log.query(0, 0).await[0];
        assert_eq!(e.kind, "build.done");
        assert_eq!(e.source.as_deref(), Some("claude@vp/root"));
        assert_eq!(e.data["exit"], 0);
        assert!(!e.ts.is_empty());
    }
}
