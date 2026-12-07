//! どの経路でも必ず voice:text か voice:error を 1 つ返すこと。返さないと入力欄が編集不可のまま残る。

use crate::event_proxy::EventLoopProxy;

use super::boot::Boot;
use super::state::{ActiveVoice, UiState};
use crate::events::AppEvent;
use crate::webview::push_main;

pub(super) fn start(ui: &mut UiState, boot: &Boot, lane: String, session: u32) {
    if ui
        .voice
        .as_ref()
        .is_some_and(|active| active.lane == lane && active.session == session)
    {
        return;
    }
    // 別の欄で押された = 前の録音は pointerup の取りこぼし等の残り。捨てて前の欄には中断を返す（断る側に倒すと全部の欄を塞ぎ続ける）。
    if let Some(stale) = ui.voice.take() {
        push_main::voice_error(
            &boot.webview,
            stale.lane,
            stale.session,
            "録音を中断しました".to_string(),
        );
    }
    ui.voice = Some(ActiveVoice {
        lane,
        session,
        recording: crate::voice::recorder::start(),
    });
}

pub(super) fn stop(
    ui: &mut UiState,
    boot: &Boot,
    proxy: &EventLoopProxy<AppEvent>,
    lane: String,
    session: u32,
) {
    let active = match ui.voice.take() {
        Some(active) if active.lane == lane && active.session == session => active,
        other => {
            ui.voice = other;
            push_main::voice_error(
                &boot.webview,
                lane,
                session,
                "録音が始まっていません".to_string(),
            );
            return;
        }
    };
    let proxy = proxy.clone();
    boot.rt_handle.spawn_blocking(move || {
        let started = std::time::Instant::now();
        let result = crate::voice::finish(active.recording);
        tracing::info!(
            "voice: 認識 {} ms ({})",
            started.elapsed().as_millis(),
            if result.is_ok() { "ok" } else { "error" }
        );
        let _ = proxy.send_event(AppEvent::VoiceResult {
            lane: active.lane,
            session: active.session,
            result,
        });
    });
}

pub(super) fn result(boot: &Boot, lane: String, session: u32, result: Result<String, String>) {
    match result {
        Ok(text) => push_main::voice_text(&boot.webview, lane, session, text),
        Err(message) => {
            tracing::warn!("voice: {message}");
            push_main::voice_error(&boot.webview, lane, session, message)
        }
    }
}
