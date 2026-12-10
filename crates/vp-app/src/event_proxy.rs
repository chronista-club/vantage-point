//! Address async results to their originating window, never the currently focused one.
use std::fmt;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

static NEXT_SCOPE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventLoopClosed<T>(pub T);

impl<T> fmt::Display for EventLoopClosed<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("event loop closed")
    }
}

impl<T: fmt::Debug> std::error::Error for EventLoopClosed<T> {}

#[derive(Debug, Clone)]
pub struct RoutedEvent<T> {
    pub window_id: Option<WindowId>,
    pub event: T,
    pub scope: u64,
}

type SendEvent<T> = dyn Fn(RoutedEvent<T>) -> Result<(), EventLoopClosed<T>> + Send + Sync;

#[derive(Clone)]
pub struct EventLoopProxy<T> {
    send: Arc<SendEvent<T>>,
    window_id: Option<WindowId>,
    closed: tokio::sync::watch::Sender<bool>,
    scope: u64,
}

impl<T: Send + 'static> EventLoopProxy<T> {
    /// Create a reactive `(EventLoopProxy, async_channel::Receiver)` pair for GPUI event dispatch.
    pub fn channel(window_id: Option<WindowId>) -> (Self, async_channel::Receiver<RoutedEvent<T>>) {
        let (tx, rx) = async_channel::unbounded();
        (Self::from_sender(tx, window_id), rx)
    }

    /// Bind an `EventLoopProxy` to an existing `async_channel::Sender` (e.g. shared app + window bus).
    pub fn from_sender(
        tx: async_channel::Sender<RoutedEvent<T>>,
        window_id: Option<WindowId>,
    ) -> Self {
        Self::with_sender(window_id, move |event| {
            tx.try_send(event).map_err(|e| match e {
                async_channel::TrySendError::Full(ev) | async_channel::TrySendError::Closed(ev) => {
                    EventLoopClosed(ev.event)
                }
            })
        })
    }

    fn with_sender(
        window_id: Option<WindowId>,
        send: impl Fn(RoutedEvent<T>) -> Result<(), EventLoopClosed<T>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            send: Arc::new(send),
            window_id,
            closed: tokio::sync::watch::channel(false).0,
            scope: NEXT_SCOPE.fetch_add(1, Ordering::Relaxed),
        }
    }

    pub fn send_event(&self, event: T) -> Result<(), EventLoopClosed<T>> {
        if *self.closed.borrow() {
            return Err(EventLoopClosed(event));
        }
        (self.send)(RoutedEvent {
            window_id: self.window_id,
            event,
            scope: self.scope,
        })
    }

    /// Reject queued replies even if the OS reuses the same native WindowId.
    pub fn accepts(&self, scope: u64) -> bool {
        scope == self.scope && !*self.closed.borrow()
    }

    pub fn close(&self) {
        self.closed.send_replace(true);
    }

    pub async fn closed(&self) {
        let mut rx = self.closed.subscribe();
        let _ = rx.wait_for(|closed| *closed).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloned_sender_retains_window_address_and_close_invalidates_all_clones() {
        let id = WindowId(1);
        let (tx, rx) = std::sync::mpsc::channel();
        let proxy = EventLoopProxy::with_sender(Some(id), move |e| {
            tx.send(e).unwrap();
            Ok(())
        });
        let async_result = proxy.clone();
        async_result.send_event("reply").unwrap();
        let event = rx.recv().unwrap();
        assert_eq!(event.window_id, Some(id));
        assert_eq!(event.event, "reply");
        proxy.close();
        assert!(async_result.send_event("late reply").is_err());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn queued_reply_cannot_reach_a_replacement_window_with_the_same_native_id() {
        let id = WindowId(42);
        let (tx, rx) = std::sync::mpsc::channel();
        let old = EventLoopProxy::with_sender(Some(id), move |e| {
            tx.send(e).unwrap();
            Ok(())
        });
        old.send_event("queued").unwrap();
        let queued = rx.recv().unwrap();
        assert!(old.accepts(queued.scope));
        old.close();
        let replacement = EventLoopProxy::<&str>::with_sender(Some(id), |_| Ok(()));
        assert!(!old.accepts(queued.scope));
        assert!(!replacement.accepts(queued.scope));
    }

    #[tokio::test]
    async fn closing_a_window_wakes_its_subscriptions_even_without_traffic() {
        let proxy = EventLoopProxy::<()>::with_sender(None, |_| Ok(()));
        let waiting = proxy.clone();
        proxy.close();
        tokio::time::timeout(std::time::Duration::from_millis(50), waiting.closed())
            .await
            .unwrap();
        let other = EventLoopProxy::<()>::with_sender(None, |_| Ok(()));
        assert!(other.send_event(()).is_ok());
    }

    #[tokio::test]
    async fn channel_delivers_routed_events_and_stops_when_receiver_drops() {
        let id = WindowId(7);
        let (proxy, rx) = EventLoopProxy::channel(Some(id));
        proxy.send_event("hello").unwrap();
        let routed = rx.recv().await.unwrap();
        assert_eq!(routed.window_id, Some(id));
        assert_eq!(routed.event, "hello");
        assert!(proxy.accepts(routed.scope));
        drop(rx);
        assert_eq!(proxy.send_event("dropped"), Err(EventLoopClosed("dropped")));
    }
}
