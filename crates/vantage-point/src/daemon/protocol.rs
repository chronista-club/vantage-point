use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProcessLifecycleEvent {
    Add {
        repo_path: String,
        repo_name: String,
        port: u16,
        pid: u32,
    },
    Remove {
        repo_path: String,
    },
    /// 中身は運ばない。受け手（vp-app）は `repos/list` を取り直す。
    ReposChanged,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeviceEvent {
    DeviceConnected {
        port_name: String,
        has_input: bool,
        has_output: bool,
        /// typed enum を通る delta 経路で落とさないために field で持つ（無いと hot-plug 後に消える）。
        /// 旧 daemon の field 不在は `false`（安全側）。
        #[serde(default)]
        held: bool,
        /// 原因が違うので bool に潰さない。
        #[serde(default)]
        hold_reason: String,
    },
    DeviceDisconnected {
        port_name: String,
    },
    ControlEvent {
        port_name: String,
        event: serde_json::Value,
    },
    ScriptAction {
        port_name: String,
        action: serde_json::Value,
    },
    Gears {
        gears: Vec<GearSummary>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GearSummary {
    pub gear_id: String,
    pub name: String,
    pub present: bool,
    pub held: bool,
}

impl DeviceEvent {
    pub fn from_capability_event(event_type: &str, payload: &serde_json::Value) -> Option<Self> {
        match event_type {
            "devices.device_connected" => Some(DeviceEvent::DeviceConnected {
                port_name: payload.get("port_name")?.as_str()?.to_string(),
                has_input: payload
                    .get("has_input")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                has_output: payload
                    .get("has_output")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                held: payload
                    .get("held")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                hold_reason: payload
                    .get("hold_reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
            }),
            "devices.device_disconnected" => Some(DeviceEvent::DeviceDisconnected {
                port_name: payload.get("port_name")?.as_str()?.to_string(),
            }),
            "devices.control_event" => Some(DeviceEvent::ControlEvent {
                port_name: payload.get("port_name")?.as_str()?.to_string(),
                event: payload
                    .get("event")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            }),
            "devices.script_action" => Some(DeviceEvent::ScriptAction {
                port_name: payload.get("port_name")?.as_str()?.to_string(),
                action: payload.get("action")?.clone(),
            }),
            "devices.gears" => Some(DeviceEvent::Gears {
                gears: serde_json::from_value(payload.get("gears")?.clone()).ok()?,
            }),
            _ => None,
        }
    }
}

/// 旧クライアントが送る `knobs` は未知 field として読み捨てる。
#[cfg(feature = "midi")]
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FleetFeedback {
    #[serde(default)]
    pub fader: Option<f32>,
    #[serde(default)]
    pub pads: Vec<PadFeedback>,
    #[serde(default)]
    pub active_lane: Option<String>,
    #[serde(default)]
    pub currents: Vec<ScriptLaneRef>,
    /// 欠落（旧クライアント）は `Default` = 閉じている扱い。
    #[serde(default)]
    pub editor: vp_midi_script::EditorSnapshot,
}

#[cfg(feature = "midi")]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScriptLaneRef {
    pub path: String,
    pub address: String,
}

#[cfg(feature = "midi")]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PadFeedback {
    pub index: u8,
    pub filled: bool,
    /// 欠落時は従来の amber / off 表示のまま。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<[u8; 3]>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcessSnapshot {
    pub repo_path: String,
    pub repo_name: String,
    pub port: u16,
    pub pid: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_process_lifecycle_event_add_serialize() {
        let event = ProcessLifecycleEvent::Add {
            repo_path: "/Users/x/repos/creo".to_string(),
            repo_name: "creo-memories".to_string(),
            port: 33000,
            pid: 12345,
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"kind\":\"add\""), "got: {}", json);
        assert!(
            json.contains("\"repo_name\":\"creo-memories\""),
            "got: {}",
            json
        );
        assert!(json.contains("\"port\":33000"), "got: {}", json);

        let restored: ProcessLifecycleEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, event);
    }

    #[test]
    fn test_process_lifecycle_event_remove_serialize() {
        let event = ProcessLifecycleEvent::Remove {
            repo_path: "/Users/x/repos/creo".to_string(),
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"kind\":\"remove\""), "got: {}", json);
        assert!(!json.contains("repo_name"), "got: {}", json);

        let restored: ProcessLifecycleEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, event);
    }

    #[test]
    fn test_process_snapshot_decodes_legacy_payload_with_tmux_session() {
        let legacy = r#"{"repo_path":"/x","repo_name":"vp","port":33002,"pid":99,"tmux_session":"vp-session"}"#;
        let snap: ProcessSnapshot = serde_json::from_str(legacy).unwrap();
        assert_eq!(snap.repo_name, "vp");
        assert_eq!(snap.port, 33002);
    }

    #[test]
    fn device_event_from_capability_event_variants() {
        use serde_json::json;
        assert_eq!(
            DeviceEvent::from_capability_event(
                "devices.device_connected",
                &json!({"port_name": "ROTO-CONTROL", "has_input": true, "has_output": true}),
            ),
            Some(DeviceEvent::DeviceConnected {
                port_name: "ROTO-CONTROL".into(),
                has_input: true,
                has_output: true,
                held: false,
                hold_reason: String::new(),
            })
        );
        assert_eq!(
            DeviceEvent::from_capability_event(
                "devices.device_disconnected",
                &json!({"port_name": "ROTO-CONTROL"}),
            ),
            Some(DeviceEvent::DeviceDisconnected {
                port_name: "ROTO-CONTROL".into(),
            })
        );
        assert_eq!(
            DeviceEvent::from_capability_event(
                "devices.control_event",
                &json!({"port_name": "ROTO-CONTROL", "event": {"Knob": {"index": 0, "value": 0.5}}}),
            ),
            Some(DeviceEvent::ControlEvent {
                port_name: "ROTO-CONTROL".into(),
                event: json!({"Knob": {"index": 0, "value": 0.5}}),
            })
        );
        assert_eq!(
            DeviceEvent::from_capability_event(
                "devices.script_action",
                &json!({"port_name": "nanoKONTROL2 SLIDER/KNOB", "action": {"type": "select_pin", "slot": 1}}),
            ),
            Some(DeviceEvent::ScriptAction {
                port_name: "nanoKONTROL2 SLIDER/KNOB".into(),
                action: json!({"type": "select_pin", "slot": 1}),
            })
        );
        let gears = DeviceEvent::from_capability_event(
            "devices.gears",
            &json!({"gears": [{"gear_id": "roto", "name": "ROTO-CONTROL", "present": true, "held": false}]}),
        )
        .expect("gears は変換される");
        assert_eq!(
            gears,
            DeviceEvent::Gears {
                gears: vec![GearSummary {
                    gear_id: "roto".into(),
                    name: "ROTO-CONTROL".into(),
                    present: true,
                    held: false,
                }],
            }
        );
        assert_eq!(serde_json::to_value(&gears).unwrap()["kind"], "gears");
        assert_eq!(
            DeviceEvent::from_capability_event("devices.gears", &json!({"gears": "x"})),
            None
        );
        assert_eq!(
            DeviceEvent::from_capability_event("other.event", &json!({})),
            None
        );
        assert_eq!(
            DeviceEvent::from_capability_event(
                "devices.device_connected",
                &json!({"has_input": true}),
            ),
            None
        );
    }
}

#[cfg(all(test, feature = "midi"))]
mod midi_color_tests {
    #[test]
    fn pad_feedback_preserves_rgb_and_accepts_legacy_payload() {
        let color = serde_json::json!({"index":4,"filled":true,"color":[12,34,56]});
        let pad: super::PadFeedback = serde_json::from_value(color.clone()).unwrap();
        assert_eq!(serde_json::to_value(pad).unwrap(), color);
        let old: super::PadFeedback = serde_json::from_str(r#"{"index":0,"filled":true}"#).unwrap();
        assert_eq!(serde_json::to_value(old).unwrap()["filled"], true);

        let fb: super::FleetFeedback = serde_json::from_str(
            r#"{"fader":null,"pads":[],"active_lane":"vp/lane/lead","currents":[{"path":"/vp","address":"vp/lane/lead"}]}"#,
        )
        .unwrap();
        assert_eq!(fb.active_lane.as_deref(), Some("vp/lane/lead"));
        assert_eq!(fb.currents.len(), 1);
        assert_eq!(fb.currents[0].address, "vp/lane/lead");

        let legacy: super::FleetFeedback =
            serde_json::from_str(r#"{"knobs":[],"fader":null,"pads":[]}"#).unwrap();
        assert_eq!(legacy.active_lane, None);
        assert!(legacy.currents.is_empty());
        assert_eq!(legacy.editor, vp_midi_script::EditorSnapshot::default());
        assert!(!legacy.editor.open, "editor 欠落は閉じている扱い");

        let with_editor: super::FleetFeedback = serde_json::from_str(
            r#"{"editor":{"open":true,"section":"THEME","bank_index":1,"bank_count":2,"has_prev_bank":false,"has_next_bank":true}}"#,
        )
        .unwrap();
        assert_eq!(
            with_editor.editor,
            vp_midi_script::EditorSnapshot {
                open: true,
                section: Some("THEME".into()),
                bank_index: 1,
                bank_count: 2,
                has_prev_bank: false,
                has_next_bank: true,
            }
        );
    }
}
