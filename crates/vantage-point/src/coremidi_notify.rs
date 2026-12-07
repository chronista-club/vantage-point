//! CoreMIDI の一覧更新通知は、process 最初の MIDIClientCreate 時の run loop に届く。
//! 最初の client を専用 thread で作り、run loop を回し続ける必要がある。

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

static STARTED: OnceLock<()> = OnceLock::new();

static WARNED: AtomicBool = AtomicBool::new(false);

// 最初の MIDI client の run loop を固定するため、daemon の midir 呼び出しより先に完了させる。
pub fn start() {
    STARTED.get_or_init(spawn_notify_thread);
}

pub fn is_started() -> bool {
    STARTED.get().is_some()
}

pub fn warn_if_not_started(entry: &str) {
    if !is_started() && !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            "🧲 CoreMIDI 通知 thread が未起動のまま MIDI に触れました（{entry}）— \
             後から生えた port（lnx-server の仮想 port 等）が見えません。\
             coremidi_notify::start() を daemon の MIDI 初期化の先頭に置いてください"
        );
    }
}

#[cfg(target_os = "macos")]
fn spawn_notify_thread() {
    use std::time::Duration;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRunLoopRun();
    }

    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<bool>(1);
    let spawned = std::thread::Builder::new()
        .name("coremidi-notify".into())
        .spawn(move || {
            // この client が process 最初の MIDIClientCreate になり、通知の宛先 run loop が
            // この thread に決まる。drop すると宛先が消えるので thread の寿命いっぱい保持する。
            let client = midir::MidiInput::new("vp-coremidi-notify");
            let _ = ready_tx.send(client.is_ok());
            let Ok(_client) = client else { return };
            loop {
                // SAFETY: 引数なしの CoreFoundation 呼び出し。この thread の run loop を回すだけ。
                unsafe { CFRunLoopRun() };
                std::thread::sleep(Duration::from_millis(500));
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("🧲 CoreMIDI 通知 thread を起動できません: {e}");
        return;
    }
    match ready_rx.recv_timeout(Duration::from_secs(2)) {
        Ok(true) => tracing::info!("🧲 CoreMIDI 通知 thread 起動（後から生えた port を追従）"),
        Ok(false) => tracing::warn!("🧲 CoreMIDI 通知 thread: MIDI client を作れません"),
        Err(_) => tracing::warn!("🧲 CoreMIDI 通知 thread: client 作成の完了を確認できません"),
    }
}

#[cfg(not(target_os = "macos"))]
fn spawn_notify_thread() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_is_idempotent() {
        start();
        start();
        assert!(is_started());
        warn_if_not_started("test");
    }
}
