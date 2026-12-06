//! `vp-midi-script` — Vantage Point の MIDI Luau スクリプティング層。
//!
//! 設計責務（data / calculations / actions 分離）:
//! - `midi`: 生 MIDI バイト列 ⇄ 構造化メッセージ変換・出力フレーム（純粋データ/計算）
//! - `state`: Luau へ渡す読み取り専用スナップショット `VpState` と収集する `ScriptAction`
//! - `reconciler`: `LedReconciler`（前回投影との差分のみ送出する純粋計算）
//! - `resolver`: `~/.config/vp/midi/` と同梱ビルトインの解決・パストラバーサル防御
//! - `runtime`: サンドボックス化 Luau VM（メモリ・命令数上限・無停止ホットリロード）

pub mod midi;
pub mod reconciler;
pub mod resolver;
pub mod runtime;
pub mod state;

pub use midi::{LedKey, MidiMsg, MidiMsgKind, MidiOutFrame};
pub use reconciler::LedReconciler;
pub use resolver::{
    BUILTIN_NANOKONTROL2_NAME, BUILTIN_NANOKONTROL2_SOURCE, ResolvedScript, ScriptLocation,
    ScriptSourceKind, default_scripts_dir, eject_builtin, list_user_script_stems, resolve_script,
    sanitize_gear_id,
};
pub use runtime::{
    DEFAULT_INSTRUCTION_LIMIT, DEFAULT_MEMORY_LIMIT, MidiScriptHost, ScriptError,
    ScriptStatusSummary, check_script_source,
};
pub use state::{EditorSnapshot, LaneSnapshot, PinSnapshot, ScriptAction, VpState};
