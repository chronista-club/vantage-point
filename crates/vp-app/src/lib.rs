//! Vantage Point native app — ライブラリ層（GPUI + `creo-ui-gpui`）。
//!
//! ⚠️ GPUI が main thread の UI イベントループを専有し Tokio runtime context が無いので、bare `tokio::spawn` は
//! 「no reactor running」で panic する。async work は `app::run()` が専用スレッドで起動する shared runtime の
//! `rt_handle` 経由で投げる（`clippy.toml` の `disallowed-methods` で compile-time に禁止）。

#![deny(clippy::disallowed_methods)]

pub mod app;
pub mod chat;
pub mod conversation_submission;
pub mod daemon;
pub mod daemon_wire;
pub mod debug_log;
pub mod drawio;
pub mod event_proxy;
pub mod events;
pub mod file_explorer;
pub mod flows;
pub mod gear;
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
pub mod terminal;
#[cfg(test)]
mod test_env;
pub mod tray;
pub mod ui;
pub mod usage;
pub mod voice;
