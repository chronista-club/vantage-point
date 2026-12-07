use std::sync::{Arc, Mutex};

use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

use crate::terminal::TerminalState;

pub struct TermAttach {
    pub state: Arc<Mutex<TerminalState>>,
    resize_tx: mpsc::UnboundedSender<(u16, u16)>,
    handle: JoinHandle<()>,
}

impl TermAttach {
    // 最初の PTY 出力を取り逃さないよう、reader task 開始前に取得した receiver を渡す。
    pub fn spawn(rx: broadcast::Receiver<Vec<u8>>, cols: u16, rows: u16) -> Self {
        let state = Arc::new(Mutex::new(TerminalState::new(cols as usize, rows as usize)));
        let (resize_tx, resize_rx) = mpsc::unbounded_channel();
        let state_for_task = state.clone();
        let handle = tokio::task::spawn_blocking(move || {
            run_loop(rx, resize_rx, state_for_task);
        });
        Self {
            state,
            resize_tx,
            handle,
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let _ = self.resize_tx.send((cols, rows));
    }

    pub fn grid_text(&self) -> String {
        let snap = match self.state.lock() {
            Ok(s) => s.snapshot(),
            Err(_) => return String::new(),
        };
        let mut lines: Vec<String> = snap
            .cells
            .iter()
            .map(|row| {
                row.iter()
                    // CJK の wide char は spacer cell を伴うため、含めると文字ごとに余分な空白が入る。
                    .filter(|c| !c.wide_spacer)
                    .map(|c| c.ch)
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        while lines.last().is_some_and(|l| l.is_empty()) {
            lines.pop();
        }
        lines.join("\n")
    }
}

impl Drop for TermAttach {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn run_loop(
    mut rx: broadcast::Receiver<Vec<u8>>,
    mut resize_rx: mpsc::UnboundedReceiver<(u16, u16)>,
    state: Arc<Mutex<TerminalState>>,
) {
    loop {
        while let Ok((cols, rows)) = resize_rx.try_recv() {
            if let Ok(mut s) = state.lock() {
                s.resize(cols as usize, rows as usize);
            }
        }
        match rx.blocking_recv() {
            Ok(bytes) => {
                if let Ok(mut s) = state.lock() {
                    s.feed_bytes(&bytes);
                }
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                tracing::warn!(
                    target: "vp::term_attach",
                    "lagged: {} chunks dropped — Term<T> may drift. Stage 3 oracle で resync 想定",
                    n
                );
            }
            Err(broadcast::error::RecvError::Closed) => {
                tracing::info!(target: "vp::term_attach", "broadcast closed, exit loop");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::broadcast;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_term_attach_feed_basic() {
        let (tx, rx) = broadcast::channel(16);
        let attach = TermAttach::spawn(rx, 80, 24);
        tx.send(b"Hello".to_vec()).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let snap = attach.state.lock().unwrap().snapshot();
        assert_eq!(snap.cells[0][0].ch, 'H');
        assert_eq!(snap.cells[0][1].ch, 'e');
        assert_eq!(snap.cells[0][2].ch, 'l');
        assert_eq!(snap.cells[0][3].ch, 'l');
        assert_eq!(snap.cells[0][4].ch, 'o');
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_term_attach_resize() {
        let (tx, rx) = broadcast::channel(16);
        let attach = TermAttach::spawn(rx, 80, 24);
        // resize_rx は broadcast 待ちで blocking 中のため、 trigger となる broadcast を 1 つ送ると
        // 直前の try_recv で resize が消化される。
        attach.resize(120, 40);
        tx.send(b"X".to_vec()).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let snap = attach.state.lock().unwrap().snapshot();
        assert_eq!(snap.cols, 120);
        assert_eq!(snap.lines, 40);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_grid_text_cjk_and_trailing_trim() {
        let (tx, rx) = broadcast::channel(16);
        let attach = TermAttach::spawn(rx, 80, 24);
        tx.send("検証OK\r\nabc   \r\n".as_bytes().to_vec()).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let text = attach.grid_text();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.first().copied(),
            Some("検証OK"),
            "wide_spacer が混ざると『検 証 O K』になる: {text:?}"
        );
        assert_eq!(
            lines.get(1).copied(),
            Some("abc"),
            "trailing space は落ちる"
        );
        assert_eq!(lines.len(), 2, "末尾の空行ブロックは落ちる: {lines:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_term_attach_drop() {
        let (_tx, rx) = broadcast::channel(16);
        let attach = TermAttach::spawn(rx, 80, 24);
        let _state_clone = attach.state.clone();
        drop(attach);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}
