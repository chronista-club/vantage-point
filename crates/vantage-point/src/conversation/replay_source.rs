//! host の履歴と続きの購読は同じ lock で切り出す。
//! pump の外から replay を配ると、その間の live event が消えるか重なる。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::{broadcast, mpsc};

use super::event::ConversationEvent;

pub struct ReplayAttach {
    pub events: Vec<ConversationEvent>,
    pub in_flight: bool,
    pub truncated: bool,
    pub rx: broadcast::Receiver<ConversationEvent>,
}

pub type AttachFuture = Pin<Box<dyn Future<Output = Result<ReplayAttach, String>> + Send>>;

pub trait ReplaySource: Send + Sync + 'static {
    fn attach(&self) -> AttachFuture;
    fn session_init(&self) -> Option<ConversationEvent>;
    /// 今 turn の最中か、受け取ってまだ送っていない発話があるか。控えを取った後に来た発話も見える。
    fn is_busy(&self) -> bool;
}

pub struct ReplayPort {
    pub source: Arc<dyn ReplaySource>,
    pub requests: mpsc::UnboundedReceiver<()>,
    /// 回答を受け付けた要求の id。共有 crate の host は回答を event にしないので、pump が event にする。
    pub answered: Option<mpsc::UnboundedReceiver<String>>,
}

#[derive(Clone)]
pub struct ReplayRequester(mpsc::UnboundedSender<()>);

impl ReplayRequester {
    pub fn channel() -> (Self, mpsc::UnboundedReceiver<()>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self(tx), rx)
    }

    pub fn request(&self) -> bool {
        self.0.send(()).is_ok()
    }
}
