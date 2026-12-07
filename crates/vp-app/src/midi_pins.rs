//! LPD8 ピンの app 全体で 1 組の正本（`midi-pins.json`）。
//! pad は位置で覚えるので、どの window が前面でも同じ pad が同じ lane を指すよう window の session file には置かない。
//! file が無ければ旧 window 別の値を採用して即書く（session file は旧 field を出さないので、書かないと移行元が消える）。

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::session_state::SessionState;

const FILE_NAME: &str = "midi-pins.json";

#[derive(Debug)]
pub struct MidiPins {
    path: PathBuf,
    value: Value,
    broadcast_pending: bool,
}

impl MidiPins {
    pub fn load() -> Self {
        Self::load_in(&vp_paths::vp_state_dir())
    }

    pub fn load_in(dir: &Path) -> Self {
        let path = dir.join(FILE_NAME);
        let stored = std::fs::read_to_string(&path)
            .ok()
            .map(|text| serde_json::from_str::<Value>(&text));
        let value = match stored {
            Some(Ok(value)) if value.is_object() => value,
            Some(_) => {
                tracing::warn!("{} を読めないため未設定で起動します", path.display());
                Value::Null
            }
            None => match SessionState::legacy_midi_navigation_in(dir) {
                Some(legacy) => {
                    tracing::info!("window 別の MIDI ピンを {} へ移しました", path.display());
                    write_atomic(&path, &legacy);
                    legacy
                }
                None => Value::Null,
            },
        };
        Self {
            path,
            value,
            broadcast_pending: false,
        }
    }

    pub fn value(&self) -> &Value {
        &self.value
    }

    pub fn set(&mut self, value: Value) {
        write_atomic(&self.path, &value);
        self.value = value;
        self.broadcast_pending = true;
    }

    pub fn take_broadcast(&mut self) -> Option<&Value> {
        std::mem::take(&mut self.broadcast_pending).then_some(&self.value)
    }
}

fn write_atomic(path: &Path, value: &Value) {
    let result = (|| -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(value)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if let Err(e) = result {
        tracing::warn!("MIDI ピンの保存に失敗 ({}): {e}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pins(color: &str) -> Value {
        json!({"slots":[{"path":"/vp","address":"vp/root"},null,null,null,null,null,null,null],
            "colors":[color,"#639af5","#b78aee","#f0b45a","#9be15d","#ff7f6e","#4fd18b","#e05fd0"],
            "dimGain":0.25})
    }

    #[test]
    fn a_save_from_any_window_is_what_every_window_reads() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = MidiPins::load_in(dir.path());
        assert!(app.value().is_null());

        app.set(pins("#123456"));
        assert_eq!(app.take_broadcast(), Some(&pins("#123456")));
        assert_eq!(app.take_broadcast(), None, "配る印は 1 度だけ");

        assert_eq!(MidiPins::load_in(dir.path()).value(), &pins("#123456"));
        let window_a: SessionState =
            serde_json::from_value(json!({"midi_navigation": pins("#abcdef")})).unwrap();
        assert!(
            serde_json::to_value(window_a)
                .unwrap()
                .get("midi_navigation")
                .is_none(),
            "window の file にピンを書く経路は無い"
        );
    }

    #[test]
    fn migrates_once_from_slot_zero_first_then_the_first_saved_window() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, body: Value| {
            std::fs::write(dir.path().join(name), body.to_string()).unwrap()
        };
        write(
            "session.3.json",
            json!({"midi_navigation": pins("#333333")}),
        );
        write(
            "session.2.json",
            json!({"midi_navigation": pins("#222222")}),
        );
        write("session.json", json!({"midi_navigation": null}));
        write(
            "session.json.tmp",
            json!({"midi_navigation": pins("#999999")}),
        );
        assert_eq!(MidiPins::load_in(dir.path()).value(), &pins("#222222"));

        write("session.json", json!({"midi_navigation": pins("#000000")}));
        assert_eq!(MidiPins::load_in(dir.path()).value(), &pins("#222222"));
        std::fs::remove_file(dir.path().join(FILE_NAME)).unwrap();
        assert_eq!(MidiPins::load_in(dir.path()).value(), &pins("#000000"));
    }

    #[test]
    fn nothing_saved_anywhere_is_unset_and_writes_no_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("session.json"), "{}").unwrap();
        assert!(MidiPins::load_in(dir.path()).value().is_null());
        assert!(!dir.path().join(FILE_NAME).exists());
    }
}
