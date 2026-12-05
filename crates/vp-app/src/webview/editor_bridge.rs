//! editor bridge / fleet / Editor Link の **JS 式 builder**（純 calculation、webview で評価する文字列を作るだけ）。
//!
//! doc 86: editor 系 op（fields / values / set）はここから消えた。vp-app の webview は editor-host の
//! `config.link` で daemon の `/link` に面として繋がり、MCP editor_* は daemon の hub から WebSocket で
//! 届く。Rust 側に残る Editor の仕事は `link_init_script`（接続先と面の id を webview に渡す）だけ。
//!
//! 旧 `app.rs` から移設（棚卸し 項目 6 / 6-1 #2、2026-09-08。本文は順序付き diff で一致、差分は
//! `fn` → `pub(crate) fn` の 3 箇所）。呼び手は `app/on_board::editor_command`（購読側は op だけを
//! `AppEvent::EditorCommand` で渡す。6-2 PR-EX で daemon/ → webview/ の辺を解消）、IPC handler（`fleet:feedback`）、
//! device event arm（`fleet:dispatch`）。

/// `editor_command` の op を JS に組む。未知の op（`editor_bridge_js` が None）は評価せず、
/// 購読側がそのまま daemon へ返す `{"error": "未知の editor op: <op>"}` を Err で返す（文言は
/// 旧 `run_canvas_session` の None 分岐と同じ）。
pub(crate) fn editor_command_js(
    op: &str,
    field_id: Option<&str>,
    value: Option<&serde_json::Value>,
) -> Result<String, serde_json::Value> {
    editor_bridge_js(op, field_id, value)
        .ok_or_else(|| serde_json::json!({"error": format!("未知の editor op: {op}")}))
}

/// doc 49 LE-15: `EditorCommand` op → webview で評価する JS 式 (純 calculation)。
///
/// 式は object を返し、wry (`evaluate_script_with_callback`) がそれを JSON 文字列化して
/// callback に渡す。今乗るのは layout 系 op だけ（editor 系は doc 86 で Link hub へ。
/// `window.vpEditorHost` の expose もそれと共に消えた）。
/// host 不在 (bundle 未 mount 等) は `{error}` object を返す JS にして Rust 側は透過。
/// 未知 op / layout_set の value 欠落は None。
pub(crate) fn editor_bridge_js(
    op: &str,
    _field_id: Option<&str>,
    value: Option<&serde_json::Value>,
) -> Option<String> {
    // h = layout bridge（doc 49 LE-P2 PR2 → P4 PR3: layout-mcp.ts の scope dispatcher が
    // window.vpLayoutHost を所有。gallery-panes.tsx は 1 scope handler として登録される）
    const LAYOUT_PRELUDE: &str = "const h=window.vpLayoutHost&&window.vpLayoutHost.mcp;if(!h)return{error:\"layout host not available\"};";
    match op {
        // === layout bridge (LE-15) — editor と同じ配管、別 host global ===
        // LE-P4 PR3: get も body（{scope}）を渡す。value 欠落は null = 既定 scope
        "layout_get" => {
            let body = value
                .and_then(|v| serde_json::to_string(v).ok())
                .unwrap_or_else(|| "null".to_string());
            Some(format!("(()=>{{{LAYOUT_PRELUDE}return h.get({body})}})()"))
        }
        "layout_set" => {
            // body(JSON) はそのまま JS literal として合法 (JSON ⊂ JS)。value 欠落は防御的に None
            let body = serde_json::to_string(value?).ok()?;
            Some(format!("(()=>{{{LAYOUT_PRELUDE}return h.set({body})}})()"))
        }
        "layout_history" => {
            let body = value
                .and_then(|v| serde_json::to_string(v).ok())
                .unwrap_or_else(|| "null".to_string());
            Some(format!(
                "(()=>{{{LAYOUT_PRELUDE}return h.history({body})}})()"
            ))
        }
        _ => None,
    }
}

/// Editor Link（doc 86）: webview の editor-host が繋ぐ hub の URL と、この window の面の id を
/// `window.__VP_LINK__` に置く初期化 JS（`WebViewBuilder::with_initialization_script`、bundle 読み込み前）。
///
/// creo-ui 側の既定 URL は 32000 固定だが、vp-app は**自分が使う daemon の port**（brew 32000 /
/// dev 32100）を渡すので VP_PROFILE の分離（#643）がそのまま効く。面の id は `vp-app#<instance>`
/// （window ごとに固定。tab ごとに UUID を振る site と違い、再起動しても同じ名で登録される）。
/// 名札 `app` は面の一覧（`/api/health` の `services.link`、MCP の `surface` 指名）に出る。
pub(crate) fn link_init_script(daemon_port: u16, instance_index: usize) -> String {
    let config = serde_json::json!({
        "url": format!("ws://127.0.0.1:{daemon_port}/link"),
        "surface": format!("vp-app#{instance_index}"),
        "app": "Vantage Point",
    });
    format!("window.__VP_LINK__ = {config};")
}

#[cfg(test)]
mod link_init_script_tests {
    use super::link_init_script;

    /// 置くのは JSON 1 個 — url は渡した port、surface は instance 番号、app は名札。
    #[test]
    fn init_script_carries_port_instance_and_label() {
        let js = link_init_script(32100, 2);
        let json = js
            .strip_prefix("window.__VP_LINK__ = ")
            .and_then(|rest| rest.strip_suffix(';'))
            .expect("形: window.__VP_LINK__ = {...};");
        let v: serde_json::Value = serde_json::from_str(json).expect("JSON");
        assert_eq!(v["url"], "ws://127.0.0.1:32100/link");
        assert_eq!(v["surface"], "vp-app#2");
        assert_eq!(v["app"], "Vantage Point");
    }

    /// brew 既定の 32000 は creo-ui の DEFAULT_LINK_URL と一致する（URL 固定の裁定と整合）。
    #[test]
    fn brew_port_matches_creo_ui_default_link_url() {
        assert!(link_init_script(32000, 0).contains("\"ws://127.0.0.1:32000/link\""));
    }
}

/// fleet 配線 (doc 49 LE-19): `DeviceEvent` payload → webview の mapping registry へ渡す JS 式。
///
/// `control_event` のみ転送する (device_connected 等は sidebar registry の領分)。
/// editor bridge と違い応答不要の一方向 push なので callback なしの `evaluate_script` で投げる。
/// 受け手不在 (gallery 未 mount 等) は JS 側の `window.vpFleet` guard が吸収する。
/// フィードバック方向 (LE-19): webview の ipc body から fleet feedback payload を取り出す。
///
/// `{"t":"fleet:feedback","feedback":{...}}` の形のみ Some。tag 不一致 / 形不正は None
/// (通常の ipc dispatch に流す)。payload の中身の検証は daemon 側 (serde) が担う。
pub(crate) fn fleet_feedback_payload(body: &str) -> Option<serde_json::Value> {
    let v = serde_json::from_str::<serde_json::Value>(body).ok()?;
    if v.get("t").and_then(|t| t.as_str()) != Some("fleet:feedback") {
        return None;
    }
    v.get("feedback").cloned()
}

pub(crate) fn fleet_dispatch_js(payload: &serde_json::Value) -> Option<String> {
    let kind = payload.get("kind").and_then(|v| v.as_str());
    let roto = payload
        .get("port_name")
        .and_then(|v| v.as_str())
        .is_some_and(|name| name.to_ascii_lowercase().contains("roto"));
    // Availability events reach every window, including the former MIDI target.
    // A lease loss is published as device_connected with held=false.
    if roto
        && (kind == Some("device_disconnected")
            || (kind == Some("device_connected")
                && payload.get("held").and_then(|v| v.as_bool()) != Some(true)))
    {
        let body = serde_json::to_string(payload).ok()?;
        return Some(format!(
            "window.dispatchEvent(new CustomEvent('vp:midi-unavailable',{{detail:{body}}}))"
        ));
    }
    if !matches!(kind, Some("control_event" | "script_action")) {
        return None;
    }
    // serde_json::to_string の出力はそのまま JS literal として合法 (JSON ⊂ JS)
    let body = serde_json::to_string(payload).ok()?;
    Some(format!(
        "(()=>{{const e=new CustomEvent('vp:midi-navigation',{{detail:{body},cancelable:true}});if(!window.dispatchEvent(e))return;const f=window.vpFleet;if(f&&f.dispatch)f.dispatch({body})}})()"
    ))
}

#[cfg(test)]
mod fleet_dispatch_js_tests {
    use super::fleet_dispatch_js;
    use serde_json::json;

    #[test]
    fn control_event_becomes_dispatch_call() {
        let payload = json!({
            "kind": "control_event",
            "port_name": "ROTO-CONTROL",
            "event": {"type": "knob", "index": 0, "value": 0.5},
        });
        let js = fleet_dispatch_js(&payload).expect("control_event は転送される");
        assert!(js.contains("window.vpFleet"));
        assert!(js.contains("\"port_name\":\"ROTO-CONTROL\""));
        assert!(js.contains("\"type\":\"knob\""));
    }

    #[test]
    fn script_action_becomes_dispatch_call() {
        let payload = json!({
            "kind": "script_action",
            "port_name": "nanoKONTROL2 SLIDER/KNOB",
            "action": {"type": "select_pin", "slot": 1},
        });
        let js = fleet_dispatch_js(&payload).expect("script_action は転送される");
        assert!(js.contains("vp:midi-navigation"));
        assert!(js.contains("window.vpFleet"));
        assert!(js.contains("\"kind\":\"script_action\""));
        assert!(js.contains("\"type\":\"select_pin\""));
    }

    #[test]
    fn non_control_events_are_not_forwarded() {
        let connected = json!({"kind": "device_connected", "port_name": "LPD8", "has_input": true});
        assert_eq!(fleet_dispatch_js(&connected), None);
        assert_eq!(fleet_dispatch_js(&json!({})), None);
    }

    #[test]
    fn feedback_payload_extracts_only_fleet_tag() {
        use super::fleet_feedback_payload;
        let body = r#"{"t":"fleet:feedback","feedback":{"knobs":[{"index":0,"value":0.5}],"fader":null,"pads":[]}}"#;
        let fb = fleet_feedback_payload(body).expect("fleet:feedback は抽出される");
        assert_eq!(fb["knobs"][0]["value"], 0.5);
        // 他 tag / 非 JSON は None（通常の ipc dispatch へ）
        assert_eq!(
            fleet_feedback_payload(r#"{"t":"term:write","d":"x"}"#),
            None
        );
        assert_eq!(fleet_feedback_payload("not json"), None);
    }
}

#[cfg(test)]
mod editor_bridge_js_tests {
    use super::{editor_bridge_js, editor_command_js};

    /// editor 系 op（fields / values / set）はもう JS にならない（doc 86: Link hub が WebSocket で届ける）。
    /// 旧 `window.vpEditorHost` 経由の式が復活していないことも同時に見る。
    #[test]
    fn editor_ops_are_gone_from_the_js_bridge() {
        for op in ["fields", "values", "enter"] {
            assert!(
                editor_bridge_js(op, None, None).is_none(),
                "{op} は未知 op のはず"
            );
        }
        assert!(
            editor_bridge_js("set", Some("sb.text.base"), Some(&serde_json::json!(13.5))).is_none(),
            "set は Link hub の仕事"
        );
        for op in ["layout_get", "layout_history"] {
            let js = editor_bridge_js(op, None, None).expect(op);
            assert!(
                !js.contains("vpEditorHost"),
                "{op}: 旧 editor global に触っている: {js}"
            );
        }
    }

    /// layout 系 op は layout bridge global (`vpLayoutHost.mcp`) を経由する（LE-P2 PR2）。
    #[test]
    fn layout_ops_use_layout_bridge_global() {
        let get = editor_bridge_js("layout_get", None, None).expect("layout_get");
        assert!(get.contains("window.vpLayoutHost"), "js={get}");
        // LE-P4 PR3: value 欠落は null = 既定 scope（gallery、後方互換）
        assert!(get.contains("h.get(null)"), "js={get}");
        // editor 側の global には触れない（host の取り違え防止）
        assert!(!get.contains("vpEditorHost"), "js={get}");
    }

    /// layout_get は scope body（LE-P4 PR3）を JS literal として渡す。
    #[test]
    fn layout_get_passes_scope_body() {
        let js = editor_bridge_js(
            "layout_get",
            None,
            Some(&serde_json::json!({"scope": "app"})),
        )
        .expect("layout_get");
        assert!(js.contains(r#"h.get({"scope":"app"})"#), "js={js}");
    }

    /// layout_set は body(JSON) を JS literal として埋め込む。value 欠落は None。
    #[test]
    fn layout_set_encodes_body_and_requires_value() {
        let body = serde_json::json!({"notation": "a | b ~ c", "attention": {"a": 0.5}});
        let js = editor_bridge_js("layout_set", None, Some(&body)).expect("layout_set");
        // object の key の並びは決めない（`serde_json` の `preserve_order` の有無で変わる。JS の
        // object literal なので、受け手は並びに依らない）。literal を JSON として読み戻して比べる。
        let literal = js
            .split_once("h.set(")
            .and_then(|(_, rest)| rest.rsplit_once(")})()"))
            .map(|(literal, _)| literal)
            .unwrap_or_else(|| panic!("h.set(...) の形でない: js={js}"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(literal).expect("JSON literal"),
            body,
            "js={js}"
        );
        assert!(editor_bridge_js("layout_set", None, None).is_none());
    }

    /// layout_history は value 省略で null（既定 limit）に落ちる。
    #[test]
    fn layout_history_defaults_to_null_body() {
        let js = editor_bridge_js("layout_history", None, None).expect("layout_history");
        assert!(js.contains("h.history(null)"), "js={js}");
        let js = editor_bridge_js(
            "layout_history",
            None,
            Some(&serde_json::json!({"limit": 5})),
        )
        .expect("layout_history");
        assert!(js.contains(r#"h.history({"limit":5})"#), "js={js}");
    }

    /// PR-EX: 未知 op は旧購読側と同じ文言の error JSON、既知 op は editor_bridge_js と同じ JS。
    #[test]
    fn editor_command_js_maps_unknown_op_to_error_json() {
        let err = editor_command_js("nope", None, None).unwrap_err();
        assert_eq!(err, serde_json::json!({"error": "未知の editor op: nope"}));
        let js = editor_command_js("layout_get", None, None).unwrap();
        assert_eq!(Some(js), editor_bridge_js("layout_get", None, None));
    }
}

#[cfg(test)]
mod roto_availability_tests {
    use super::fleet_dispatch_js;
    use serde_json::json;

    #[test]
    fn roto_disconnect_and_revoke_stop_ptt_in_every_window() {
        for payload in [
            json!({"kind":"device_disconnected","port_name":"Roto-Control"}),
            json!({"kind":"device_connected","port_name":"Roto-Control","held":false}),
        ] {
            let js = fleet_dispatch_js(&payload).expect("stop PTT even in a non-target window");
            assert!(js.contains("vp:midi-unavailable"));
            assert!(!js.contains("vpFleet"));
        }
        assert!(
            fleet_dispatch_js(
                &json!({"kind":"device_connected","port_name":"Roto-Control","held":true})
            )
            .is_none()
        );
    }
}
