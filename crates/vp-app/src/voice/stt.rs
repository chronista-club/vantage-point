use std::path::PathBuf;

pub const MODEL_FILE: &str = "ggml-large-v3-turbo.bin";

pub fn model_path() -> PathBuf {
    vp_paths::vp_data_dir().join("models").join(MODEL_FILE)
}

#[cfg(target_os = "macos")]
static MODEL: std::sync::Mutex<Option<whisper_rs::WhisperContext>> = std::sync::Mutex::new(None);

/// ⚠️ whisper.cpp の Metal backend は `exit()` 時に GPU 資源の解放済みを assert して abort する。Rust の `static` は
/// drop されないので atexit で明示的に手放す。atexit は逆順に走るので、Metal の後片付けより後に登録する。
#[cfg(target_os = "macos")]
extern "C" fn unload_at_exit() {
    // 認識の途中で終了した場合は lock が取れない — 待つと終了が止まるので諦める
    if let Ok(mut guard) = MODEL.try_lock() {
        guard.take();
    }
}

#[cfg(target_os = "macos")]
pub fn transcribe(samples: &[f32]) -> Result<String, String> {
    use std::sync::Once;
    use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

    static LOG_HOOK: Once = Once::new();
    LOG_HOOK.call_once(whisper_rs::install_logging_hooks);

    let mut guard = MODEL
        .lock()
        .map_err(|_| "認識モデルの lock が壊れています")?;
    if guard.is_none() {
        let path = model_path();
        if !path.exists() {
            return Err(format!(
                "認識モデルがありません。{} を置いてください",
                path.display()
            ));
        }
        let path_str = path
            .to_str()
            .ok_or("モデルの path が UTF-8 ではありません")?;
        let ctx = WhisperContext::new_with_params(path_str, WhisperContextParameters::default())
            .map_err(|e| format!("認識モデルを読み込めません: {e}"))?;
        *guard = Some(ctx);
        // 読み込みの後に登録する（理由は `unload_at_exit`）。読み込みは process で 1 回だけ
        static UNLOAD_HOOK: Once = Once::new();
        UNLOAD_HOOK.call_once(|| {
            // SAFETY: 引数も戻り値も無い extern "C" fn を渡すだけ
            if unsafe { libc::atexit(unload_at_exit) } != 0 {
                tracing::warn!("voice: 終了時のモデル解放を登録できませんでした");
            }
        });
    }
    let ctx = guard.as_ref().expect("直前で読み込み済み");

    let mut state = ctx
        .create_state()
        .map_err(|e| format!("認識の準備に失敗しました: {e}"))?;
    let mut params = FullParams::new(SamplingStrategy::BeamSearch {
        beam_size: 5,
        patience: -1.0,
    });
    params.set_language(Some("ja"));
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    state
        .full(params, samples)
        .map_err(|e| format!("認識に失敗しました: {e}"))?;
    let text: String = state.as_iter().map(|seg| seg.to_string()).collect();
    Ok(text.trim().to_string())
}

#[cfg(not(target_os = "macos"))]
pub fn transcribe(samples: &[f32]) -> Result<String, String> {
    let _ = samples;
    Err("音声入力は macOS のみ対応です".to_string())
}
