use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::any::Any;
use std::fmt;
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CapabilityError {
    #[error("initialization failed: {0}")]
    InitializationFailed(String),

    #[error("capability already initialized")]
    AlreadyInitialized,

    #[error("capability not initialized")]
    NotInitialized,

    #[error("shutdown failed: {0}")]
    ShutdownFailed(String),

    #[error("event handling error: {0}")]
    EventError(String),

    #[error("configuration error: {0}")]
    ConfigError(String),

    #[error("resource error: {0}")]
    ResourceError(String),

    #[error("operation timeout")]
    Timeout,

    #[error("{0}")]
    Other(String),
}

pub type CapabilityResult<T> = Result<T, CapabilityError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityState {
    Uninitialized,
    Initializing,
    Idle,
    Active,
    Paused,
    Error,
    ShuttingDown,
    Stopped,
}

impl fmt::Display for CapabilityState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Uninitialized => write!(f, "Uninitialized"),
            Self::Initializing => write!(f, "Initializing"),
            Self::Idle => write!(f, "Idle"),
            Self::Active => write!(f, "Active"),
            Self::Paused => write!(f, "Paused"),
            Self::Error => write!(f, "Error"),
            Self::ShuttingDown => write!(f, "ShuttingDown"),
            Self::Stopped => write!(f, "Stopped"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapabilityInfo {
    pub name: String,
    pub version: String,
    pub description: String,
    pub author: Option<String>,
    pub homepage: Option<String>,
    pub capability_type: String,
}

impl CapabilityInfo {
    pub fn new(
        name: impl Into<String>,
        version: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            description: description.into(),
            author: None,
            homepage: None,
            capability_type: "general".to_string(),
        }
    }

    pub fn with_author(mut self, author: impl Into<String>) -> Self {
        self.author = Some(author.into());
        self
    }

    pub fn with_homepage(mut self, homepage: impl Into<String>) -> Self {
        self.homepage = Some(homepage.into());
        self
    }

    pub fn with_type(mut self, capability_type: impl Into<String>) -> Self {
        self.capability_type = capability_type.into();
        self
    }

    pub fn qualified_name(&self) -> String {
        format!("{}@{}", self.name, self.version)
    }
}

impl fmt::Display for CapabilityInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} v{}", self.name, self.version)?;
        if !self.description.is_empty() {
            write!(f, " - {}", self.description)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapabilityEvent {
    pub event_type: String,
    pub source: String,
    pub payload: serde_json::Value,
    pub timestamp: u64,
}

impl CapabilityEvent {
    pub fn new(event_type: impl Into<String>, source: impl Into<String>) -> Self {
        Self {
            event_type: event_type.into(),
            source: source.into(),
            payload: serde_json::Value::Null,
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
        }
    }

    pub fn with_payload<T: Serialize>(mut self, payload: &T) -> Self {
        self.payload = serde_json::to_value(payload).unwrap_or(serde_json::Value::Null);
        self
    }

    pub fn matches(&self, prefix: &str) -> bool {
        self.event_type.starts_with(prefix)
    }

    pub fn payload_as<T: for<'de> Deserialize<'de>>(&self) -> Option<T> {
        serde_json::from_value(self.payload.clone()).ok()
    }
}

pub struct CapabilityContext {
    event_sender: Option<tokio::sync::mpsc::Sender<CapabilityEvent>>,
    config: serde_json::Value,
    shared_data: Arc<tokio::sync::RwLock<serde_json::Map<String, serde_json::Value>>>,
}

impl CapabilityContext {
    pub fn new() -> Self {
        Self {
            event_sender: None,
            config: serde_json::Value::Object(Default::default()),
            shared_data: Arc::new(tokio::sync::RwLock::new(Default::default())),
        }
    }

    pub fn with_event_sender(mut self, sender: tokio::sync::mpsc::Sender<CapabilityEvent>) -> Self {
        self.event_sender = Some(sender);
        self
    }

    pub fn with_config(mut self, config: serde_json::Value) -> Self {
        self.config = config;
        self
    }

    pub async fn emit(&self, event: CapabilityEvent) -> CapabilityResult<()> {
        if let Some(sender) = &self.event_sender {
            sender
                .send(event)
                .await
                .map_err(|e| CapabilityError::EventError(e.to_string()))?;
        }
        Ok(())
    }

    pub fn config(&self) -> &serde_json::Value {
        &self.config
    }

    pub fn config_as<T: for<'de> Deserialize<'de>>(&self) -> Option<T> {
        serde_json::from_value(self.config.clone()).ok()
    }

    pub async fn get_shared<T: for<'de> Deserialize<'de>>(&self, key: &str) -> Option<T> {
        let data = self.shared_data.read().await;
        data.get(key)
            .and_then(|v| serde_json::from_value(v.clone()).ok())
    }

    pub async fn set_shared<T: Serialize>(&self, key: impl Into<String>, value: &T) {
        let mut data = self.shared_data.write().await;
        if let Ok(v) = serde_json::to_value(value) {
            data.insert(key.into(), v);
        }
    }
}

impl Default for CapabilityContext {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for CapabilityContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CapabilityContext")
            .field("has_event_sender", &self.event_sender.is_some())
            .field("config", &self.config)
            .finish()
    }
}

#[async_trait]
pub trait Capability: Send + Sync {
    fn info(&self) -> CapabilityInfo;

    fn name(&self) -> String {
        self.info().name
    }

    fn version(&self) -> String {
        self.info().version
    }

    fn state(&self) -> CapabilityState;

    async fn initialize(&mut self, ctx: &CapabilityContext) -> CapabilityResult<()>;

    async fn shutdown(&mut self) -> CapabilityResult<()>;

    async fn pause(&mut self) -> CapabilityResult<()> {
        Ok(())
    }

    async fn resume(&mut self) -> CapabilityResult<()> {
        Ok(())
    }

    fn subscriptions(&self) -> Vec<String> {
        vec![]
    }

    async fn handle_event(
        &mut self,
        _event: &CapabilityEvent,
        _ctx: &CapabilityContext,
    ) -> CapabilityResult<()> {
        Ok(())
    }

    fn as_any(&self) -> &dyn Any;

    fn as_any_mut(&mut self) -> &mut dyn Any;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestCapability {
        state: CapabilityState,
        events_received: Vec<String>,
    }

    impl TestCapability {
        fn new() -> Self {
            Self {
                state: CapabilityState::Uninitialized,
                events_received: vec![],
            }
        }
    }

    #[async_trait]
    impl Capability for TestCapability {
        fn info(&self) -> CapabilityInfo {
            CapabilityInfo::new("test-capability", "0.1.0", "Test capability for unit tests")
        }

        fn state(&self) -> CapabilityState {
            self.state
        }

        async fn initialize(&mut self, _ctx: &CapabilityContext) -> CapabilityResult<()> {
            if self.state != CapabilityState::Uninitialized {
                return Err(CapabilityError::AlreadyInitialized);
            }
            self.state = CapabilityState::Idle;
            Ok(())
        }

        async fn shutdown(&mut self) -> CapabilityResult<()> {
            self.state = CapabilityState::Stopped;
            Ok(())
        }

        fn subscriptions(&self) -> Vec<String> {
            vec!["test.*".to_string()]
        }

        async fn handle_event(
            &mut self,
            event: &CapabilityEvent,
            _ctx: &CapabilityContext,
        ) -> CapabilityResult<()> {
            self.events_received.push(event.event_type.clone());
            Ok(())
        }

        fn as_any(&self) -> &dyn Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    #[test]
    fn test_capability_info() {
        let cap = TestCapability::new();
        let info = cap.info();

        assert_eq!(info.name, "test-capability");
        assert_eq!(info.version, "0.1.0");
        assert_eq!(info.qualified_name(), "test-capability@0.1.0");
    }

    #[tokio::test]
    async fn test_capability_lifecycle() {
        let mut cap = TestCapability::new();
        let ctx = CapabilityContext::new();

        assert_eq!(cap.state(), CapabilityState::Uninitialized);

        cap.initialize(&ctx).await.unwrap();
        assert_eq!(cap.state(), CapabilityState::Idle);

        let result = cap.initialize(&ctx).await;
        assert!(matches!(result, Err(CapabilityError::AlreadyInitialized)));

        cap.shutdown().await.unwrap();
        assert_eq!(cap.state(), CapabilityState::Stopped);
    }

    #[tokio::test]
    async fn test_capability_event_handling() {
        let mut cap = TestCapability::new();
        let ctx = CapabilityContext::new();

        cap.initialize(&ctx).await.unwrap();

        let event = CapabilityEvent::new("test.action", "source");
        cap.handle_event(&event, &ctx).await.unwrap();

        assert_eq!(cap.events_received.len(), 1);
        assert_eq!(cap.events_received[0], "test.action");
    }

    #[test]
    fn test_capability_event() {
        let event = CapabilityEvent::new("midi.note_on", "midi-capability").with_payload(
            &serde_json::json!({
                "channel": 0,
                "note": 60,
                "velocity": 100
            }),
        );

        assert_eq!(event.event_type, "midi.note_on");
        assert_eq!(event.source, "midi-capability");
        assert!(event.matches("midi."));
        assert!(!event.matches("agent."));

        #[derive(Deserialize)]
        struct NoteOn {
            note: u8,
            velocity: u8,
        }
        let payload: NoteOn = event.payload_as().unwrap();
        assert_eq!(payload.note, 60);
        assert_eq!(payload.velocity, 100);
    }

    #[tokio::test]
    async fn test_capability_context_shared_data() {
        let ctx = CapabilityContext::new();

        ctx.set_shared("key1", &"value1".to_string()).await;
        let value: Option<String> = ctx.get_shared("key1").await;
        assert_eq!(value, Some("value1".to_string()));

        let missing: Option<String> = ctx.get_shared("missing").await;
        assert!(missing.is_none());
    }

    #[test]
    fn test_capability_state_display() {
        assert_eq!(format!("{}", CapabilityState::Idle), "Idle");
        assert_eq!(format!("{}", CapabilityState::Active), "Active");
        assert_eq!(format!("{}", CapabilityState::Error), "Error");
    }
}
