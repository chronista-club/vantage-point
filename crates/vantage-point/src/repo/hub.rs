use tokio::sync::broadcast;

use crate::protocol::RepoMessage;

#[derive(Clone)]
pub struct Hub {
    tx: broadcast::Sender<RepoMessage>,
}

impl Hub {
    pub fn new() -> Self {
        // PTY 出力は高速なので容量に余裕が要る。drop されると ANSI シーケンスが壊れ表示が崩れる。
        let (tx, _) = broadcast::channel(10000);
        Self { tx }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<RepoMessage> {
        self.tx.subscribe()
    }

    pub fn broadcast(&self, msg: RepoMessage) {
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

    fn ping() -> RepoMessage {
        RepoMessage::SwitchLane {
            lane: "lead".to_string(),
        }
    }

    #[test]
    fn test_hub_new() {
        let hub = Hub::new();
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
        hub.broadcast(ping());
    }

    #[test]
    fn test_broadcast_with_receiver() {
        let hub = Hub::new();
        let mut rx = hub.subscribe();

        hub.broadcast(ping());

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
