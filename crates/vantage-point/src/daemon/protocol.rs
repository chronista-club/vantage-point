//! Daemon IPC プロトコルのメッセージ型定義
//!
//! daemon の live channel（daemon-repo / events / device 等）の
//! リクエスト・レスポンス・イベント型を定義する。

use serde::{Deserialize, Serialize};

// =============================================================================
// Unified Channel メッセージ
// =============================================================================

/// Unison Channel 通信用メッセージ型
///
/// Daemon ↔ Console、Process ↔ MCP の双方で使用する共通エンベロープ。
/// 1つのチャネル上で Request/Response/Error/Event を多重化する。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ChannelMessage {
    /// クライアント → サーバーのリクエスト
    #[serde(rename = "request")]
    Request {
        id: u64,
        method: String,
        payload: serde_json::Value,
    },
    /// サーバー → クライアントのレスポンス
    #[serde(rename = "response")]
    Response { id: u64, payload: serde_json::Value },
    /// サーバー → クライアントのエラーレスポンス
    #[serde(rename = "error")]
    Error { id: u64, message: String },
    /// サーバー → クライアントの一方向イベント（PTY出力など）
    #[serde(rename = "event")]
    Event {
        method: String,
        payload: serde_json::Value,
    },
}

impl ChannelMessage {
    /// 成功レスポンスを作成
    pub fn ok(id: u64, payload: serde_json::Value) -> Self {
        Self::Response { id, payload }
    }

    /// エラーレスポンスを作成
    pub fn err(id: u64, message: impl Into<String>) -> Self {
        Self::Error {
            id,
            message: message.into(),
        }
    }

    /// イベントを作成
    pub fn event(method: impl Into<String>, payload: serde_json::Value) -> Self {
        Self::Event {
            method: method.into(),
            payload,
        }
    }
}

// =============================================================================
// daemon-repo Channel (VP-154 PR-2)
// =============================================================================

/// VP-154 PR-2: Process lifecycle event (= daemon が repo の register/unregister を broadcast)
///
/// Daemon 内側 hub の data plane を Unison Topic 経由で expose するための event 型。
/// Daemon の registry channel handler が repo register/unregister を受信したタイミングで、
/// `DaemonState.process_lifecycle_tx` に publish。 "daemon-repo" channel の
/// subscribe handler が broadcast::Receiver から取り出して client に send_event で push。
///
/// ## Topic semantics (= 将来 TopicRouter migration の予定)
///
/// 現状は wire 上の serde tag (= `kind: "add" | "remove"`) と repo_path で区別。
/// 将来的には `daemon/process/state/<repo>` (retained) + `daemon/process/event` (transient)
/// の Topic 名で repo の TopicRouter と対称化予定 (= 別 PR scope)。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProcessLifecycleEvent {
    /// repo が register された (= 新 Process が Daemon 配下に加わった)
    Add {
        /// 正規化済 repo path (= HashMap key と同じ form)
        repo_path: String,
        /// 表示用 repo name (例: `creo-memories`)
        repo_name: String,
        /// repo の HTTP/QUIC port (例: 33000)
        port: u16,
        /// repo プロセス PID
        pid: u32,
    },
    /// repo が unregister された (= QUIC 切断 or 明示 unregister)
    Remove {
        /// 正規化済 repo path
        repo_path: String,
    },
    /// 登録 repo 一覧（並び順 / 名前 / enabled / add / remove）が永続化された（doc 60 §8 b-7、doc 61 §5）。
    ///
    /// `RepoManagerCapability::persist_repos()` の末尾で 1 回発火する。中身は運ばない —
    /// 受け手（vp-app）は `repos/list` を取り直す（GUI window 間で並び順を同期するための contract。
    /// 旧 CLI の `vp daemon processes --watch` はこの variant を知らないので stream 終了になる）。
    ReposChanged,
}

/// DeviceRegistry 🧲 — device 接続/切断/操作イベント (= "daemon-device" Unison channel の data plane)
///
/// EventBus の `devices.*` event を Unison wire に変換した公開型。 `ProcessLifecycleEvent` と
/// 同じ `serde(tag = "kind")` 規約で serialize する。 daemon の daemon-device bridge が
/// `from_capability_event` で変換し、 vp-app が QUIC subscribe して受ける。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DeviceEvent {
    /// 物理 MIDI device が接続された (hot-plug discovery 検出)
    DeviceConnected {
        /// CoreMIDI port の displayName (registry HashMap key と同値)
        port_name: String,
        has_input: bool,
        has_output: bool,
        /// VP が今この port を**掴んでいるか**（Devices pane の計器表示）。
        ///
        /// ⚠️ typed enum を通る delta 経路でも落とさないために field を持つ。持たないと
        /// 「初期 snapshot には出るが hot-plug 後に消える」という半端な状態になる。
        /// 旧 daemon は field 不在 → `false`（= 掴んでいない扱い、安全側）。
        #[serde(default)]
        held: bool,
        /// 掴んでいない理由（`"released"` = 譲渡中 / `"unsupported"` = 対応外 /
        /// `"connecting"` = 仮想 port の接続待ち / `"idle"`）。
        /// **user への説明が変わる**ので bool に潰さない（`DeviceRegistry::hold_state` 参照）。
        #[serde(default)]
        hold_reason: String,
    },
    /// 物理 MIDI device が切断された
    DeviceDisconnected {
        /// 切断された device の port name
        port_name: String,
    },
    /// device からの操作入力 (Knob/Button/Fader/Pad、 0.0–1.0 正規化済)
    ControlEvent {
        /// 送信元 device の port name
        port_name: String,
        /// `ControlEvent` の serde 値 (variant tag + fields)
        event: serde_json::Value,
    },
    /// Luau MIDI スクリプト（`vp-midi-script`）が生成した論理アクション
    ScriptAction {
        /// 送信元 device の port name
        port_name: String,
        /// `vp_midi_script::ScriptAction` の serde 値（`{ "type": "select_pin", ... }` 等）
        action: serde_json::Value,
    },
}

impl DeviceEvent {
    /// `CapabilityEvent` の event_type + payload から `DeviceEvent` を構築する。
    ///
    /// bridge task が EventBus から受け取った `devices.*` event を wire 型へ変換する。
    /// 対象外の event_type / payload 不足 (= 必須 field 欠落) は `None` (= bridge が skip)。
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
            _ => None,
        }
    }
}

/// M2 / doc 26 §2: `device` channel の `ReportDevice` request payload。
///
/// macOS menu bar agent (Swift `CoreMIDIWatcher`) が CoreMIDI hot-plug を daemon に報告する。
/// daemon の `handle_device_report` が `state` で接続/切断を分岐し DeviceRegistry registry に反映する。
/// wire は既定 JSON codec のため、 Swift 側は CodingKeys で snake_case にマップする。
#[cfg(feature = "midi")]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReportDeviceRequest {
    /// CoreMIDI port の displayName (registry HashMap key と同値)
    pub port_name: String,
    /// "connected" | "disconnected"
    pub state: String,
    /// input port (device → VP) が存在するか
    #[serde(default)]
    pub has_input: bool,
    /// output port (VP → device) が存在するか
    #[serde(default)]
    pub has_output: bool,
}

/// doc 49 LE-19 フィードバック方向: webview の場の状態 → 機材への投影指示
/// (= "daemon-device" channel の上り `feedback` event payload)。
///
/// 送り手 = gallery webview の mapping registry（fleet.ts `computeFeedback`、consumer 供給）。
/// 受け手 = DeviceRegistry `apply_feedback` が各 device の出力 profile に写す:
/// knobs は互換用フィールド（ROTO へ出力しない）/ fader → X-Touch fader 1（pitch bend）/
/// pads → LPD8 RGB（Scene slot の filled 状態）。
/// 値は正規化 0.0–1.0。頻度は webview 側 throttle + Rust 側 watch（latest-wins）で抑制。
#[cfg(feature = "midi")]
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FleetFeedback {
    /// knob index（structure 順の member 対応）→ share。touch 保持中の knob は送り手が省く
    #[serde(default)]
    pub knobs: Vec<KnobFeedback>,
    /// 進行中 transition の t。None = transition 無し（fader は動かさない）
    #[serde(default)]
    pub fader: Option<f32>,
    /// Scene slot の占有状態（pad LED の点灯判断）
    #[serde(default)]
    pub pads: Vec<PadFeedback>,
    /// 前面 `midi_target` Window が見ている lane canonical address（component 表示中・未選択時は None）
    #[serde(default)]
    pub active_lane: Option<String>,
    /// 前面 `midi_target` Window の CURRENTs 順 lane 一覧（Luau スクリプトの `state.lanes` 供給用）
    #[serde(default)]
    pub currents: Vec<ScriptLaneRef>,
    /// 前面 `midi_target` Window の VP Editor の状態（Luau スクリプトの `state.editor` 供給用）。
    /// 欠落（旧クライアント）は `Default` = 閉じている扱い。
    #[serde(default)]
    pub editor: vp_midi_script::EditorSnapshot,
}

/// Luau スクリプトへ供給する CURRENTs 順 lane 参照（`FleetFeedback.currents` 要素）。
#[cfg(feature = "midi")]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScriptLaneRef {
    pub path: String,
    pub address: String,
}

#[cfg(feature = "midi")]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KnobFeedback {
    pub index: u8,
    pub value: f32,
}

#[cfg(feature = "midi")]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PadFeedback {
    pub index: u8,
    pub filled: bool,
    /// Optional 8-bit RGB override; absent preserves the gallery amber/off behavior.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<[u8; 3]>,
}

/// VP-154 PR-2: Process snapshot 1 entry (= "daemon-repo" list method の応答 payload)
///
/// 既存 `RunningRepo` の wire 公開版。 内部 path 型 (PathBuf) を String 化して serde_json
/// で safe に network 越しに送れる形にする。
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

    // M2 / doc 26 §2: Swift agent が送る snake_case JSON が ReportDeviceRequest に decode できる。
    #[cfg(feature = "midi")]
    #[test]
    fn test_report_device_request_deserialize_from_wire() {
        // 接続報告（agent が CodingKeys で snake_case 化して送る形）
        let wire = r#"{"port_name":"X-Touch Compact","state":"connected","has_input":true,"has_output":true}"#;
        let req: ReportDeviceRequest = serde_json::from_str(wire).unwrap();
        assert_eq!(req.port_name, "X-Touch Compact");
        assert_eq!(req.state, "connected");
        assert!(req.has_input);
        assert!(req.has_output);

        // 切断報告は has_input/has_output 省略 → default false
        let wire = r#"{"port_name":"ROTO","state":"disconnected"}"#;
        let req: ReportDeviceRequest = serde_json::from_str(wire).unwrap();
        assert_eq!(req.state, "disconnected");
        assert!(!req.has_input);
        assert!(!req.has_output);
    }

    #[test]
    fn test_process_lifecycle_event_add_serialize() {
        // VP-154 PR-2: Add variant の wire 形 (= snake_case tag "add" + repo_path/name/port/pid)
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
        // VP-154 PR-2: Remove variant は repo_path のみ (= 切断検出経路でも publish される)
        let event = ProcessLifecycleEvent::Remove {
            repo_path: "/Users/x/repos/creo".to_string(),
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"kind\":\"remove\""), "got: {}", json);
        assert!(!json.contains("repo_name"), "got: {}", json);

        let restored: ProcessLifecycleEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(restored, event);
    }

    /// tmux decoupling PR2: 旧 wire payload (tmux_session 入り、旧 binary の repo/daemon) が
    /// 新 ProcessSnapshot に decode できる（unknown field は serde が無視 = 後方互換）。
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
        // device_connected: 全 field を拾う
        assert_eq!(
            DeviceEvent::from_capability_event(
                "devices.device_connected",
                &json!({"port_name": "ROTO-CONTROL", "has_input": true, "has_output": true}),
            ),
            Some(DeviceEvent::DeviceConnected {
                port_name: "ROTO-CONTROL".into(),
                has_input: true,
                has_output: true,
                // 旧 daemon（field 不在）の payload は「掴んでいない」に倒す — 安全側
                held: false,
                hold_reason: String::new(),
            })
        );
        // device_disconnected: port_name のみ
        assert_eq!(
            DeviceEvent::from_capability_event(
                "devices.device_disconnected",
                &json!({"port_name": "ROTO-CONTROL"}),
            ),
            Some(DeviceEvent::DeviceDisconnected {
                port_name: "ROTO-CONTROL".into(),
            })
        );
        // control_event: event を生 JSON で運ぶ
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
        // script_action: action を生 JSON で運ぶ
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
        // 未知 event_type → None
        assert_eq!(
            DeviceEvent::from_capability_event("other.event", &json!({})),
            None
        );
        // 必須 port_name 欠落 → None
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
            r#"{"knobs":[],"fader":null,"pads":[],"active_lane":"vp/lane/lead","currents":[{"path":"/vp","address":"vp/lane/lead"}]}"#,
        )
        .unwrap();
        assert_eq!(fb.active_lane.as_deref(), Some("vp/lane/lead"));
        assert_eq!(fb.currents.len(), 1);
        assert_eq!(fb.currents[0].address, "vp/lane/lead");

        // 旧クライアント（active_lane / currents 欠落）も後方互換でデコード可能
        let legacy: super::FleetFeedback =
            serde_json::from_str(r#"{"knobs":[],"fader":null,"pads":[]}"#).unwrap();
        assert_eq!(legacy.active_lane, None);
        assert!(legacy.currents.is_empty());
        assert_eq!(legacy.editor, vp_midi_script::EditorSnapshot::default());
        assert!(!legacy.editor.open, "editor 欠落は閉じている扱い");

        // webview の vp:midi-editor が載せる editor フィールド（snake_case）をそのまま読める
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
