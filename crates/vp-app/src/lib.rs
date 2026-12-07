//! Vantage Point native app — ライブラリ層。
//!
//! ⚠️ tao の event loop が macOS main thread を専有し Tokio runtime context が無いので、bare `tokio::spawn` は
//! 「no reactor running」で panic する。async work は `app::run()` の shared runtime の `rt_handle` 経由で投げる
//! （`clippy.toml` の `disallowed-methods` で compile-time に禁止）。

#![deny(clippy::disallowed_methods)]

pub mod app;
pub mod conversation_submission;
pub mod daemon;
pub mod daemon_wire;
pub mod debug_log;
pub mod events;
pub mod flows;
pub mod generated;
pub mod icon;
pub mod lane;
pub mod lane_address;
pub mod local_urls;
pub mod log_format;
pub mod log_init;
pub mod menu;
pub mod midi_pins;
pub mod pane;
pub mod session_state;
pub mod settings;
#[cfg(test)]
mod test_env;
pub mod tray;
pub mod usage;
pub mod voice;
pub mod webview;

pub mod event_proxy;
