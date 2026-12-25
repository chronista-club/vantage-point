//! `#1..#8` ピン（`<state>/midi-pins.json`）の読み書き。`daemon-control` の `pins/get` / `pins/set` の本体。
//!
//! 同じ file を `devices.rs`・`roto_setup_files.rs`・vp-app も読む。daemon 側の 2 つの読み手は
//! `path` / `address` が空の slot を 1 つでも見ると file 全体を拒否するので、ここでは決して書かない。

use std::path::Path;

use serde_json::{Value, json};

const FILE_NAME: &str = "midi-pins.json";
const SLOT_COUNT: usize = 8;
const DEFAULT_COLORS: [&str; SLOT_COUNT] = [
    "#44c2b5", "#639af5", "#b78aee", "#f0b45a", "#c4d655", "#ef7b72", "#6fcf7e", "#e47ac9",
];
const DEFAULT_DIM_GAIN: f64 = 0.25;
/// 読み手（`MidiPinsCache` / `roto_setup_files::Pins`）が受け取る上限。超えた file は読まれない。
const MAX_FILE_BYTES: usize = 16_384;

static PINS_FILE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Debug, Clone, PartialEq)]
struct Pin {
    path: String,
    address: String,
}

#[derive(Debug, Clone, PartialEq)]
struct Pins {
    slots: [Option<Pin>; SLOT_COUNT],
    colors: [String; SLOT_COUNT],
    dim_gain: f64,
}

impl Default for Pins {
    fn default() -> Self {
        Self {
            slots: Default::default(),
            colors: DEFAULT_COLORS.map(str::to_string),
            dim_gain: DEFAULT_DIM_GAIN,
        }
    }
}

impl Pins {
    fn to_json(&self) -> Value {
        let slots: Vec<Value> = self
            .slots
            .iter()
            .map(|slot| match slot {
                Some(pin) => json!({ "path": pin.path, "address": pin.address }),
                None => Value::Null,
            })
            .collect();
        json!({ "slots": slots, "colors": self.colors, "dimGain": self.dim_gain })
    }

    /// vp-app の `restore_pin_settings` と同じ読み方: slots / colors が 1 つでも不正なら全体を捨て、
    /// `dimGain` だけは単独で既定値に倒す。
    fn from_stored(value: &Value) -> Option<Self> {
        let slots = value.get("slots")?.as_array()?;
        let colors = value.get("colors")?.as_array()?;
        if !matches!(slots.len(), 4 | SLOT_COUNT) || slots.len() != colors.len() {
            return None;
        }
        let mut pins = Self::default();
        for (dst, raw) in pins.colors.iter_mut().zip(colors) {
            *dst = valid_color(raw)?.to_string();
        }
        for (dst, raw) in pins.slots.iter_mut().zip(slots) {
            if raw.is_null() {
                continue;
            }
            let text = |key: &str| raw.get(key)?.as_str().filter(|s| !s.is_empty());
            *dst = Some(Pin {
                path: text("path")?.to_string(),
                address: text("address")?.to_string(),
            });
        }
        if let Some(gain) = value.get("dimGain").and_then(valid_dim_gain) {
            pins.dim_gain = gain;
        }
        Some(pins)
    }

    fn load(state_dir: &Path) -> Self {
        std::fs::read(state_dir.join(FILE_NAME))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|value| Self::from_stored(&value))
            .unwrap_or_default()
    }

    fn save(&self, state_dir: &Path) -> Result<(), String> {
        let text = serde_json::to_string_pretty(&self.to_json()).map_err(|e| e.to_string())?;
        if text.len() > MAX_FILE_BYTES {
            return Err(format!(
                "ピンが大きすぎます（{} bytes、上限 {MAX_FILE_BYTES}）",
                text.len()
            ));
        }
        let path = state_dir.join(FILE_NAME);
        let tmp = path.with_extension("json.tmp");
        std::fs::create_dir_all(state_dir)
            .and_then(|()| std::fs::write(&tmp, text))
            .and_then(|()| std::fs::rename(&tmp, &path))
            .map_err(|e| format!("ピンの保存に失敗 ({}): {e}", path.display()))
    }
}

fn valid_color(raw: &Value) -> Option<&str> {
    raw.as_str().filter(|s| {
        s.len() == 7
            && s.starts_with('#')
            && s.as_bytes()[1..].iter().all(|b| b.is_ascii_hexdigit())
    })
}

fn valid_dim_gain(raw: &Value) -> Option<f64> {
    raw.as_f64().filter(|g| (0.0..=1.0).contains(g))
}

/// `repos` は登録 repo の `(name, path)`。
fn resolve_path(address: &str, stored: &Pins, repos: &[(String, String)]) -> Option<String> {
    let known = stored
        .slots
        .iter()
        .flatten()
        .find(|pin| pin.address == address)
        .map(|pin| &pin.path);
    let registered = || {
        let (repo, _) = address.split_once("/lane/")?;
        repos
            .iter()
            .find(|(name, path)| name == repo && !path.is_empty())
            .map(|(_, path)| path)
    };
    known.or_else(registered).cloned()
}

fn parse_slots(
    raw: &Value,
    stored: &Pins,
    repos: &[(String, String)],
) -> Result<[Option<Pin>; SLOT_COUNT], String> {
    let items = raw
        .as_array()
        .filter(|items| items.len() == SLOT_COUNT)
        .ok_or_else(|| format!("slots は長さ {SLOT_COUNT} の配列で指定してください"))?;
    let mut slots: [Option<Pin>; SLOT_COUNT] = Default::default();
    for (i, item) in items.iter().enumerate() {
        if item.is_null() {
            continue;
        }
        let address = item
            .get("address")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("slots[{i}].address が必要です: {item}"))?;
        let path = match item.get("path") {
            None => None,
            Some(raw) => Some(
                raw.as_str()
                    .ok_or_else(|| format!("slots[{i}].path が不正です: {raw}"))?,
            )
            .filter(|s| !s.is_empty()),
        };
        if slots.iter().flatten().any(|pin| pin.address == address) {
            continue;
        }
        let path = match path {
            Some(path) => path.to_string(),
            None => resolve_path(address, stored, repos)
                .ok_or_else(|| format!("slots[{i}] の path を解決できません: {address}"))?,
        };
        slots[i] = Some(Pin {
            path,
            address: address.to_string(),
        });
    }
    Ok(slots)
}

fn parse_colors(raw: &Value) -> Result<[String; SLOT_COUNT], String> {
    raw.as_array()
        .and_then(|items| {
            items
                .iter()
                .map(|c| valid_color(c).map(str::to_string))
                .collect::<Option<Vec<_>>>()
        })
        .and_then(|colors| colors.try_into().ok())
        .ok_or_else(|| {
            format!("colors が不正です: {raw}（\"#RRGGBB\" を {SLOT_COUNT} 個で指定してください）")
        })
}

pub(super) fn get(state_dir: &Path) -> Value {
    let _guard = PINS_FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    Pins::load(state_dir).to_json()
}

/// 検証と path の解決がすべて通ったときだけ書く。戻り値は保存した値（`get` と同じ形）。
pub(super) fn set(
    state_dir: &Path,
    repos: &[(String, String)],
    payload: &Value,
) -> Result<Value, String> {
    let _guard = PINS_FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let stored = Pins::load(state_dir);
    let raw_slots = payload.get("slots").ok_or("slots is required")?;
    let next = Pins {
        slots: parse_slots(raw_slots, &stored, repos)?,
        colors: match payload.get("colors") {
            Some(raw) => parse_colors(raw)?,
            None => stored.colors,
        },
        dim_gain: match payload.get("dimGain") {
            Some(raw) => valid_dim_gain(raw).ok_or_else(|| {
                format!("dimGain が不正です: {raw}（0.0〜1.0 で指定してください）")
            })?,
            None => stored.dim_gain,
        },
    };
    next.save(state_dir)?;
    Ok(next.to_json())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(path: &str, address: &str) -> Value {
        json!({ "path": path, "address": address })
    }

    fn slots(items: &[Value]) -> Value {
        let mut all = items.to_vec();
        all.resize(SLOT_COUNT, Value::Null);
        Value::Array(all)
    }

    fn defaults() -> Value {
        json!({ "slots": slots(&[]), "colors": DEFAULT_COLORS, "dimGain": 0.25 })
    }

    fn write(dir: &Path, text: &str) {
        std::fs::write(dir.join(FILE_NAME), text).unwrap();
    }

    fn on_disk(dir: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(dir.join(FILE_NAME)).unwrap()).unwrap()
    }

    fn colors(first: &str) -> Value {
        let mut c = DEFAULT_COLORS.map(str::to_string);
        c[0] = first.to_string();
        json!(c)
    }

    #[test]
    fn get_falls_back_to_defaults_when_missing_null_or_broken() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(get(dir.path()), defaults());
        assert!(!dir.path().join(FILE_NAME).exists(), "get は書かない");
        for text in [
            "null".to_string(),
            "{broken".to_string(),
            "{}".to_string(),
            json!({"slots": slots(&[pin("", "vp/lane/lead")]), "colors": DEFAULT_COLORS})
                .to_string(),
            json!({"slots": slots(&[]), "colors": colors("#12345g")}).to_string(),
            json!({"slots": slots(&[]), "colors": ["#123456"]}).to_string(),
        ] {
            write(dir.path(), &text);
            assert_eq!(get(dir.path()), defaults(), "{text}");
        }
    }

    #[test]
    fn get_pads_a_four_slot_file_to_eight() {
        let dir = tempfile::tempdir().unwrap();
        let first = pin("/vp", "vp/lane/lead");
        write(
            dir.path(),
            &json!({
                "slots": [first, null, null, null],
                "colors": ["#111111", "#222222", "#333333", "#444444"],
                "dimGain": 7,
            })
            .to_string(),
        );
        assert_eq!(
            get(dir.path()),
            json!({
                "slots": slots(&[first]),
                "colors": ["#111111", "#222222", "#333333", "#444444",
                    "#c4d655", "#ef7b72", "#6fcf7e", "#e47ac9"],
                "dimGain": 0.25,
            })
        );
    }

    #[test]
    fn set_keeps_stored_colors_and_dim_gain_when_omitted() {
        let dir = tempfile::tempdir().unwrap();
        let first = set(dir.path(), &[], &json!({"slots": slots(&[])})).unwrap();
        assert_eq!(first, defaults(), "file が無ければ既定値");

        let full = json!({"slots": slots(&[]), "colors": colors("#ABCDEF"), "dimGain": 1});
        set(dir.path(), &[], &full).unwrap();
        let payload = json!({"slots": slots(&[pin("/vp", "vp/lane/a")])});
        let saved = set(dir.path(), &[], &payload).unwrap();
        assert_eq!(
            saved,
            json!({
                "slots": slots(&[pin("/vp", "vp/lane/a")]),
                "colors": colors("#ABCDEF"),
                "dimGain": 1.0,
            })
        );
        assert_eq!(on_disk(dir.path()), saved, "戻り値 = 保存した値");
        assert_eq!(get(dir.path()), saved, "get と同じ形");
    }

    #[test]
    fn set_keeps_the_first_of_duplicate_addresses() {
        let dir = tempfile::tempdir().unwrap();
        let saved = set(
            dir.path(),
            &[],
            &json!({"slots": slots(&[
                pin("/a", "vp/lane/a"),
                // 捨てる重複は path が解決できなくても保存を止めない
                json!({"address": "vp/lane/a"}),
                pin("/b", "vp/lane/b"),
            ])}),
        )
        .unwrap();
        assert_eq!(
            saved["slots"],
            slots(&[pin("/a", "vp/lane/a"), Value::Null, pin("/b", "vp/lane/b")])
        );
    }

    #[test]
    fn set_resolves_a_missing_path_from_disk_then_from_registered_repos() {
        let dir = tempfile::tempdir().unwrap();
        let repos = [
            ("vp".to_string(), "/repos/vp".to_string()),
            ("creo".to_string(), "/repos/creo".to_string()),
        ];
        set(
            dir.path(),
            &repos,
            &json!({"slots": slots(&[pin("/stored/vp", "vp/lane/lead")])}),
        )
        .unwrap();
        let saved = set(
            dir.path(),
            &repos,
            &json!({"slots": slots(&[
                json!({"address": "creo/lane/x"}),
                pin("", "vp/lane/lead"),
                json!({"address": "vp/lane/other"}),
                pin("/given", "creo/lane/y"),
            ])}),
        )
        .unwrap();
        assert_eq!(
            saved["slots"],
            slots(&[
                pin("/repos/creo", "creo/lane/x"),
                pin("/stored/vp", "vp/lane/lead"),
                pin("/repos/vp", "vp/lane/other"),
                pin("/given", "creo/lane/y"),
            ])
        );
    }

    #[test]
    fn set_rejects_invalid_payloads_without_touching_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let good = json!({"slots": slots(&[pin("/vp", "vp/lane/lead")])});
        let before = set(dir.path(), &[], &good).unwrap();
        let empty = slots(&[]);
        for bad in [
            json!({}),
            json!({"slots": null}),
            json!({"slots": [null, null, null, null]}),
            json!({"slots": slots(&[json!("vp/lane/lead")])}),
            json!({"slots": slots(&[json!({"path": "/vp"})])}),
            json!({"slots": slots(&[pin("/vp", "")])}),
            json!({"slots": slots(&[json!({"path": 1, "address": "vp/lane/lead"})])}),
            json!({"slots": slots(&[pin("", "unknown/lane/lead")])}),
            json!({"slots": empty, "colors": ["#123456"]}),
            json!({"slots": empty, "colors": colors("123456#")}),
            json!({"slots": empty, "colors": colors("#ééé")}),
            json!({"slots": empty, "colors": "#123456"}),
            json!({"slots": empty, "colors": null}),
            json!({"slots": empty, "dimGain": null}),
            json!({"slots": slots(&[json!({"path": null, "address": "vp/lane/lead"})])}),
            // 捨てる重複でも型は検証する
            json!({"slots": slots(&[
                pin("/vp", "vp/lane/lead"),
                json!({"path": null, "address": "vp/lane/lead"}),
            ])}),
            json!({"slots": empty, "dimGain": 1.01}),
            json!({"slots": empty, "dimGain": -0.1}),
            json!({"slots": empty, "dimGain": "0.5"}),
            json!({"slots": slots(&[pin(&"x".repeat(MAX_FILE_BYTES), "vp/lane/lead")])}),
        ] {
            assert!(set(dir.path(), &[], &bad).is_err(), "{bad}");
            assert_eq!(on_disk(dir.path()), before, "{bad}");
        }
    }

    #[test]
    fn set_replaces_the_file_through_a_tmp_that_does_not_remain() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("not-yet-created");
        set(&state, &[], &json!({"slots": slots(&[])})).unwrap();
        let names: Vec<_> = std::fs::read_dir(&state)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, [FILE_NAME]);
    }

    #[cfg(feature = "midi")]
    #[test]
    fn saved_file_is_accepted_by_both_daemon_readers() {
        let dir = tempfile::tempdir().unwrap();
        let repos = [("vp".to_string(), "/repos/vp".to_string())];
        set(
            dir.path(),
            &repos,
            &json!({"slots": slots(&[Value::Null, json!({"address": "vp/lane/lead"})])}),
        )
        .unwrap();
        let saved = on_disk(dir.path());
        assert!(crate::roto_setup_files::valid_pins(&saved));
        assert_eq!(
            crate::devices::pinned_addresses(&saved).expect("devices.rs が読めること")[..2],
            [None, Some("vp/lane/lead".to_string())]
        );
    }
}
