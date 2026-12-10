//! Voice push-to-talk state transitions (Wave 1-A native state tracking; Wave 2 binds UI trigger).

use crate::event_proxy::EventLoopProxy;

use super::boot::WindowRuntime;
use super::state::{ActiveVoice, UiState};
use crate::events::AppEvent;

pub(super) fn start(ui: &mut UiState, lane: String, session: u32) {
    if ui
        .voice
        .as_ref()
        .is_some_and(|active| active.lane == lane && active.session == session)
    {
        return;
    }
    if let Some(stale) = ui.voice.take() {
        ui.last_voice_result = Some((
            stale.lane,
            stale.session,
            Err("録音を中断しました".to_string()),
        ));
    }
    ui.voice = Some(ActiveVoice {
        lane,
        session,
        recording: crate::voice::recorder::start(),
    });
}

pub(super) fn stop(
    ui: &mut UiState,
    boot: &WindowRuntime,
    proxy: &EventLoopProxy<AppEvent>,
    lane: String,
    session: u32,
) {
    let active = match ui.voice.take() {
        Some(active) if active.lane == lane && active.session == session => active,
        other => {
            ui.voice = other;
            ui.last_voice_result = Some((lane, session, Err("録音が始まっていません".to_string())));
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

pub(super) fn result(ui: &mut UiState, lane: String, session: u32, result: Result<String, String>) {
    if let Err(ref message) = result {
        tracing::warn!("voice: {message}");
    }
    ui.last_voice_result = Some((lane, session, result));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::persist::Persist;
    use crate::session_state::SessionState;
    use crate::settings::Settings;

    #[test]
    fn result_records_latest_transcription_or_error() {
        let mut ui = UiState::new(
            Settings::default(),
            Persist::from_session(SessionState::default()),
            false,
            None,
        );
        result(&mut ui, "vp/lane/lead".into(), 1, Ok("テスト発話".into()));
        assert_eq!(
            ui.last_voice_result,
            Some(("vp/lane/lead".into(), 1, Ok("テスト発話".into())))
        );
    }
}
