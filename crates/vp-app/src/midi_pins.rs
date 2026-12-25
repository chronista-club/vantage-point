//! LPD8 ピンの app 全体で 1 組の正本（`midi-pins.json`）。
//! pad は位置で覚えるので、どの window が前面でも同じ pad が同じ lane を指すよう window の session file には置かない。
//! file が無ければ旧 window 別の値を採用して即書く（session file は旧 field を出さないので、書かないと移行元が消える）。

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::event_proxy::EventLoopProxy;
use crate::events::AppEvent;
use crate::session_state::SessionState;

const FILE_NAME: &str = "midi-pins.json";
const WATCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);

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

    /// 他の書き手（daemon の `pins/set`）が書いた値を取り込む。disk へは書き戻さない。変わったら `true`。
    pub fn apply_external(&mut self, value: Value) -> bool {
        if self.value == value {
            return false;
        }
        self.value = value;
        true
    }

    /// 書き換えの直前に呼ぶ。ピンは 8 枠を丸ごと書くので、監視の間隔ぶん古い値から組み立てると
    /// その間に他の書き手が入れたピンを消してしまう。
    pub fn refresh_from_disk(&mut self) -> bool {
        std::fs::read(&self.path)
            .ok()
            .and_then(|bytes| parse_pins(&bytes))
            .is_some_and(|value| self.apply_external(value))
    }

    pub fn take_broadcast(&mut self) -> Option<&Value> {
        std::mem::take(&mut self.broadcast_pending).then_some(&self.value)
    }
}

fn parse_pins(bytes: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .filter(|v| v.is_object() || v.is_null())
}

/// file のバイト列が前回から変わったときだけ値を返す。file が無い・読めない間は、今のピンを保つため何も返さない。
struct PinsFileWatch {
    path: PathBuf,
    last_bytes: Option<Vec<u8>>,
}

impl PinsFileWatch {
    /// 前回値なしで始める。起動時の読み込みから最初の `poll` までの間の変更も拾うため。
    fn new(dir: &Path) -> Self {
        Self {
            path: dir.join(FILE_NAME),
            last_bytes: None,
        }
    }

    fn poll(&mut self) -> Option<Value> {
        let bytes = std::fs::read(&self.path).ok()?;
        if self.last_bytes.as_ref() == Some(&bytes) {
            return None;
        }
        let value = parse_pins(&bytes);
        if value.is_none() {
            tracing::warn!("{} を読めないため今のピンを保ちます", self.path.display());
        }
        self.last_bytes = Some(bytes);
        value
    }
}

/// この app 自身の書き込みも通知されるが、受け手の [`MidiPins::apply_external`] が同値として捨てる。
pub(crate) fn spawn_watcher(rt_handle: &tokio::runtime::Handle, proxy: EventLoopProxy<AppEvent>) {
    let mut watch = PinsFileWatch::new(&vp_paths::vp_state_dir());
    rt_handle.spawn(async move {
        let mut tick = tokio::time::interval(WATCH_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if let Some(value) = watch.poll()
                && proxy.send_event(AppEvent::MidiPinsChanged(value)).is_err()
            {
                return;
            }
        }
    });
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
    fn an_external_value_is_adopted_without_writing_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = MidiPins::load_in(dir.path());
        app.set(pins("#111111"));
        let _ = app.take_broadcast();

        assert!(!app.apply_external(pins("#111111")), "同値は何もしない");
        assert!(app.apply_external(pins("#222222")));
        assert_eq!(app.value(), &pins("#222222"));
        assert_eq!(app.take_broadcast(), None);
        assert_eq!(
            MidiPins::load_in(dir.path()).value(),
            &pins("#111111"),
            "disk は書き手のもの"
        );
    }

    #[test]
    fn an_edit_starts_from_what_another_writer_saved() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = MidiPins::load_in(dir.path());
        assert!(!app.refresh_from_disk(), "file が無ければ今の値のまま");
        app.set(pins("#111111"));
        assert!(!app.refresh_from_disk());

        MidiPins::load_in(dir.path()).set(pins("#222222"));
        assert!(app.refresh_from_disk());
        assert_eq!(app.value(), &pins("#222222"));

        std::fs::write(dir.path().join(FILE_NAME), "{broken").unwrap();
        assert!(!app.refresh_from_disk());
        assert_eq!(app.value(), &pins("#222222"));
    }

    #[test]
    fn the_watch_reports_only_changed_and_readable_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let mut app = MidiPins::load_in(dir.path());
        let mut watch = PinsFileWatch::new(dir.path());
        assert_eq!(watch.poll(), None, "file が無い");

        app.set(pins("#111111"));
        let own = watch.poll().expect("最初に見えた内容は 1 度知らせる");
        assert!(!app.apply_external(own), "自分の書き込みは戻ってきても無視");
        assert_eq!(watch.poll(), None);

        write_atomic(&path, &pins("#222222"));
        assert_eq!(watch.poll(), Some(pins("#222222")));
        assert_eq!(watch.poll(), None);

        for unreadable in ["{broken", "[1]"] {
            std::fs::write(&path, unreadable).unwrap();
            assert_eq!(watch.poll(), None);
        }
        std::fs::remove_file(&path).unwrap();
        assert_eq!(watch.poll(), None);
        write_atomic(&path, &pins("#222222"));
        assert_eq!(watch.poll(), Some(pins("#222222")));
    }

    #[test]
    fn nothing_saved_anywhere_is_unset_and_writes_no_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("session.json"), "{}").unwrap();
        assert!(MidiPins::load_in(dir.path()).value().is_null());
        assert!(!dir.path().join(FILE_NAME).exists());
    }
}
