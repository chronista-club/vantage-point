use crate::capability::core::CapabilityEvent;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{RwLock, broadcast, mpsc};

pub struct Subscription {
    pub id: String,
    pub pattern: String,
    receiver: broadcast::Receiver<CapabilityEvent>,
}

impl Subscription {
    pub async fn recv(&mut self) -> Option<CapabilityEvent> {
        loop {
            match self.receiver.recv().await {
                Ok(event) => return Some(event),
                Err(broadcast::error::RecvError::Closed) => return None,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    continue;
                }
            }
        }
    }

    pub fn into_stream(self) -> impl futures::Stream<Item = CapabilityEvent> {
        futures::stream::unfold(self, |mut sub| async move {
            sub.recv().await.map(|event| (event, sub))
        })
    }
}

pub struct EventBus {
    sender: broadcast::Sender<CapabilityEvent>,
    subscriptions: Arc<RwLock<HashMap<String, String>>>,
    buffer_size: usize,
}

impl EventBus {
    pub fn new() -> Self {
        Self::with_buffer_size(1024)
    }

    pub fn with_buffer_size(size: usize) -> Self {
        let (sender, _) = broadcast::channel(size);
        Self {
            sender,
            subscriptions: Arc::new(RwLock::new(HashMap::new())),
            buffer_size: size,
        }
    }

    pub async fn subscribe(&self, id: &str, pattern: &str) -> Subscription {
        let receiver = self.sender.subscribe();

        let mut subs = self.subscriptions.write().await;
        subs.insert(id.to_string(), pattern.to_string());

        tracing::debug!("EventBus: {} subscribed to '{}'", id, pattern);

        Subscription {
            id: id.to_string(),
            pattern: pattern.to_string(),
            receiver,
        }
    }

    pub async fn unsubscribe(&self, id: &str) {
        let mut subs = self.subscriptions.write().await;
        if subs.remove(id).is_some() {
            tracing::debug!("EventBus: {} unsubscribed", id);
        }
    }

    pub async fn subscriber_count(&self) -> usize {
        let subs = self.subscriptions.read().await;
        subs.len()
    }

    pub async fn emit(&self, event: CapabilityEvent) -> usize {
        match self.sender.send(event.clone()) {
            Ok(count) => {
                tracing::trace!(
                    "EventBus: emitted '{}' to {} receivers",
                    event.event_type,
                    count
                );
                count
            }
            Err(_) => 0,
        }
    }

    pub fn sender(&self) -> mpsc::Sender<CapabilityEvent> {
        let broadcast_sender = self.sender.clone();
        let (tx, mut rx) = mpsc::channel::<CapabilityEvent>(self.buffer_size);

        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                let _ = broadcast_sender.send(event);
            }
        });

        tx
    }

    pub fn matches(pattern: &str, event_type: &str) -> bool {
        if pattern == "*" {
            return true;
        }

        if pattern.ends_with(".*") {
            let prefix = &pattern[..pattern.len() - 1];
            return event_type.starts_with(prefix);
        }

        if let Some(prefix) = pattern.strip_suffix('*') {
            return event_type.starts_with(prefix);
        }

        pattern == event_type
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

pub struct FilteredSubscription {
    inner: Subscription,
}

impl FilteredSubscription {
    pub fn new(subscription: Subscription) -> Self {
        Self {
            inner: subscription,
        }
    }

    pub async fn recv(&mut self) -> Option<CapabilityEvent> {
        loop {
            match self.inner.recv().await {
                Some(event) => {
                    if EventBus::matches(&self.inner.pattern, &event.event_type) {
                        return Some(event);
                    }
                }
                None => return None,
            }
        }
    }

    pub fn pattern(&self) -> &str {
        &self.inner.pattern
    }
}

pub struct EventDispatcher {
    bus: Arc<EventBus>,
    running: Arc<RwLock<bool>>,
}

impl EventDispatcher {
    pub fn new(bus: Arc<EventBus>) -> Self {
        Self {
            bus,
            running: Arc::new(RwLock::new(false)),
        }
    }

    pub fn bus(&self) -> &Arc<EventBus> {
        &self.bus
    }

    pub async fn is_running(&self) -> bool {
        *self.running.read().await
    }

    pub async fn stop(&self) {
        let mut running = self.running.write().await;
        *running = false;
        tracing::info!("EventDispatcher stopped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pattern_matching() {
        assert!(EventBus::matches("midi.note_on", "midi.note_on"));
        assert!(!EventBus::matches("midi.note_on", "midi.note_off"));

        assert!(EventBus::matches("midi.*", "midi.note_on"));
        assert!(EventBus::matches("midi.*", "midi.note_off"));
        assert!(EventBus::matches("midi.*", "midi.cc"));
        assert!(!EventBus::matches("midi.*", "agent.response"));

        assert!(EventBus::matches("*", "midi.note_on"));
        assert!(EventBus::matches("*", "agent.response"));
        assert!(EventBus::matches("*", "anything"));

        assert!(EventBus::matches("agent*", "agent.response"));
        assert!(EventBus::matches("agent*", "agent_event"));
    }

    #[tokio::test]
    async fn test_subscribe_and_emit() {
        let bus = EventBus::new();

        let mut sub = bus.subscribe("test-subscriber", "*").await;

        let event = CapabilityEvent::new("test.event", "test-source");
        let count = bus.emit(event.clone()).await;

        assert_eq!(count, 1);

        let received = sub.recv().await.unwrap();
        assert_eq!(received.event_type, "test.event");
        assert_eq!(received.source, "test-source");
    }

    #[tokio::test]
    async fn test_multiple_subscribers() {
        let bus = EventBus::new();

        let mut sub1 = bus.subscribe("sub1", "*").await;
        let mut sub2 = bus.subscribe("sub2", "*").await;
        let mut sub3 = bus.subscribe("sub3", "*").await;

        let event = CapabilityEvent::new("broadcast.event", "broadcaster");
        let count = bus.emit(event).await;

        assert_eq!(count, 3);

        let e1 = sub1.recv().await.unwrap();
        let e2 = sub2.recv().await.unwrap();
        let e3 = sub3.recv().await.unwrap();

        assert_eq!(e1.event_type, "broadcast.event");
        assert_eq!(e2.event_type, "broadcast.event");
        assert_eq!(e3.event_type, "broadcast.event");
    }

    #[tokio::test]
    async fn test_filtered_subscription() {
        let bus = EventBus::new();

        let sub = bus.subscribe("midi-listener", "midi.*").await;
        let mut filtered = FilteredSubscription::new(sub);

        bus.emit(CapabilityEvent::new("midi.note_on", "midi")).await;
        bus.emit(CapabilityEvent::new("agent.response", "agent"))
            .await;
        bus.emit(CapabilityEvent::new("midi.note_off", "midi"))
            .await;

        let e1 = filtered.recv().await.unwrap();
        assert_eq!(e1.event_type, "midi.note_on");

        let e2 = filtered.recv().await.unwrap();
        assert_eq!(e2.event_type, "midi.note_off");
    }

    #[tokio::test]
    async fn test_unsubscribe() {
        let bus = EventBus::new();

        let _sub1 = bus.subscribe("sub1", "*").await;
        let _sub2 = bus.subscribe("sub2", "*").await;

        assert_eq!(bus.subscriber_count().await, 2);

        bus.unsubscribe("sub1").await;
        assert_eq!(bus.subscriber_count().await, 1);

        bus.unsubscribe("sub2").await;
        assert_eq!(bus.subscriber_count().await, 0);
    }

    #[tokio::test]
    async fn test_sender_for_context() {
        let bus = EventBus::new();
        let mut sub = bus.subscribe("listener", "*").await;

        let sender = bus.sender();

        sender
            .send(CapabilityEvent::new("context.event", "context"))
            .await
            .unwrap();

        tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;

        let event = sub.recv().await.unwrap();
        assert_eq!(event.event_type, "context.event");
    }

    #[tokio::test]
    async fn test_event_with_payload() {
        let bus = EventBus::new();
        let mut sub = bus.subscribe("listener", "*").await;

        #[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
        struct NoteOn {
            note: u8,
            velocity: u8,
        }

        let payload = NoteOn {
            note: 60,
            velocity: 100,
        };

        let event = CapabilityEvent::new("midi.note_on", "midi").with_payload(&payload);

        bus.emit(event).await;

        let received = sub.recv().await.unwrap();
        let parsed: NoteOn = received.payload_as().unwrap();

        assert_eq!(parsed.note, 60);
        assert_eq!(parsed.velocity, 100);
    }
}
