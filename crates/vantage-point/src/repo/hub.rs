//! repo 内の RepoMessage broadcast hub（TopicRouter の bridge が購読する）。

use tokio::sync::broadcast;

use crate::protocol::RepoMessage;

/// RepoMessage の broadcast hub
#[derive(Clone)]
pub struct Hub {
    /// 購読者全員への broadcast sender
    tx: broadcast::Sender<RepoMessage>,
}

impl Hub {
    pub fn new() -> Self {
        // PTY出力は高速（4096バイト/回 × base64）なので十分なバッファが必要。
        // 容量不足でメッセージがドロップされるとANSIシーケンスが壊れ、
        // ターミナル表示が崩壊する。
        let (tx, _) = broadcast::channel(10000);
        Self { tx }
    }

    /// Subscribe to messages
    pub fn subscribe(&self) -> broadcast::Receiver<RepoMessage> {
        self.tx.subscribe()
    }

    /// Broadcast a message to all connected clients
    pub fn broadcast(&self, msg: RepoMessage) {
        // Ignore send errors (no receivers)
        let _ = self.tx.send(msg);
    }
}

impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Content;

    /// 中身を問わない疎通確認用のメッセージ（現役の event 系 variant を 1 つ借りる）
    fn ping() -> RepoMessage {
        RepoMessage::SwitchLane {
            lane: "lead".to_string(),
        }
    }

    #[test]
    fn test_hub_new() {
        let hub = Hub::new();
        // Should be able to subscribe
        let _rx = hub.subscribe();
    }

    #[test]
    fn test_hub_default() {
        let hub = Hub::default();
        let _rx = hub.subscribe();
    }

    #[test]
    fn test_broadcast_no_receivers() {
        let hub = Hub::new();
        // Should not panic when no receivers
        hub.broadcast(ping());
    }

    #[test]
    fn test_broadcast_with_receiver() {
        let hub = Hub::new();
        let mut rx = hub.subscribe();

        hub.broadcast(ping());

        // Should receive the message
        let msg = rx.try_recv().unwrap();
        assert!(matches!(msg, RepoMessage::SwitchLane { .. }));
    }

    #[test]
    fn test_broadcast_show_message() {
        let hub = Hub::new();
        let mut rx = hub.subscribe();

        let msg = RepoMessage::Show {
            pane_id: "lead".to_string(),
            content: Content::Markdown("# Hello".to_string()),
            append: false,
            title: None,
            lane: None,
            scope: None,
        };
        hub.broadcast(msg);

        let received = rx.try_recv().unwrap();
        match received {
            RepoMessage::Show { pane_id, .. } => {
                assert_eq!(pane_id, "lead");
            }
            _ => panic!("Expected Show message"),
        }
    }
}
