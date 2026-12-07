//! 設定ページの「daemon を再起動」フロー。daemon を止めると全 lane の claude が落ちるので確認ダイアログを挟む。

use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use crate::daemon::launcher::locate_vp_binary;

static RESTART_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// 代償（全 lane が落ちる）を先、回復（会話は戻る）を後に置く — 逆だと「戻るなら平気」と読み飛ばされる。
fn confirm_message() -> String {
    "daemon を再起動すると、すべての lane のプロセス（claude 等）が一緒に落ちます。\n\n\
     会話は失われません — 次に lane を開いたときに前回の続きから復帰します。\n\n\
     再起動しますか？"
        .to_string()
}

pub fn spawn_daemon_restart() -> bool {
    if RESTART_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        tracing::info!("daemon restart: 既に実行中なので無視");
        return false;
    }
    // rfd の同期ダイアログは macOS では別スレッドから呼んでも main queue に回される。event loop を塞がないよう専用スレッドで出す。
    let spawned = thread::Builder::new()
        .name("daemon-restart".into())
        .spawn(run_restart_flow);
    if spawned.is_err() {
        RESTART_IN_FLIGHT.store(false, Ordering::SeqCst);
        tracing::warn!("daemon restart: スレッド起動に失敗");
        return false;
    }
    true
}

fn run_restart_flow() {
    let confirmed = matches!(
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title("daemon を再起動")
            .set_description(confirm_message())
            .set_buttons(rfd::MessageButtons::OkCancel)
            .show(),
        rfd::MessageDialogResult::Ok
    );
    if !confirmed {
        tracing::info!("daemon restart: ユーザーがキャンセル");
        RESTART_IN_FLIGHT.store(false, Ordering::SeqCst);
        return;
    }

    let vp = locate_vp_binary();
    tracing::info!("daemon restart: 実行 vp={}", vp.display());
    match Command::new(&vp).args(["daemon", "restart"]).status() {
        Ok(status) if status.success() => {
            tracing::info!("daemon restart: 完了");
        }
        Ok(status) => {
            tracing::warn!("daemon restart: 非ゼロ終了 status={status}");
        }
        Err(e) => {
            tracing::warn!("daemon restart: spawn 失敗 vp={} err={e}", vp.display());
        }
    }
    RESTART_IN_FLIGHT.store(false, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirm_message_states_cost_before_recovery() {
        let m = confirm_message();
        let cost = m.find("落ちます").expect("代償の記述が要る");
        let recovery = m.find("失われません").expect("回復の記述が要る");
        assert!(cost < recovery, "代償を先に書くこと: {m}");
    }

    #[test]
    fn confirm_message_mentions_lane_processes() {
        assert!(confirm_message().contains("lane"));
    }
}
