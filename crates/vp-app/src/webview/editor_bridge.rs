pub(crate) fn editor_command_js(
    op: &str,
    field_id: Option<&str>,
    value: Option<&serde_json::Value>,
) -> Result<String, serde_json::Value> {
    editor_bridge_js(op, field_id, value)
        .ok_or_else(|| serde_json::json!({"error": format!("未知の editor op: {op}")}))
}

pub(crate) fn editor_bridge_js(
    op: &str,
    _field_id: Option<&str>,
    value: Option<&serde_json::Value>,
) -> Option<String> {
    const LAYOUT_PRELUDE: &str = "const h=window.vpLayoutHost&&window.vpLayoutHost.mcp;if(!h)return{error:\"layout host not available\"};";
    match op {
        "layout_get" => {
            let body = value
                .and_then(|v| serde_json::to_string(v).ok())
                .unwrap_or_else(|| "null".to_string());
            Some(format!("(()=>{{{LAYOUT_PRELUDE}return h.get({body})}})()"))
        }
        "layout_set" => {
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

/// Editor Link の接続先と面の id を `window.__VP_LINK__` に置く初期化 JS。
/// creo-ui 側の既定 URL は 32000 固定なので、自分の daemon の port（dev は 32100）を明示的に渡す。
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

    #[test]
    fn brew_port_matches_creo_ui_default_link_url() {
        assert!(link_init_script(32000, 0).contains("\"ws://127.0.0.1:32000/link\""));
    }
}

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
        let body = r#"{"t":"fleet:feedback","feedback":{"fader":0.5,"pads":[]}}"#;
        let fb = fleet_feedback_payload(body).expect("fleet:feedback は抽出される");
        assert_eq!(fb["fader"], 0.5);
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

    #[test]
    fn layout_ops_use_layout_bridge_global() {
        let get = editor_bridge_js("layout_get", None, None).expect("layout_get");
        assert!(get.contains("window.vpLayoutHost"), "js={get}");
        assert!(get.contains("h.get(null)"), "js={get}");
        assert!(!get.contains("vpEditorHost"), "js={get}");
    }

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

    #[test]
    fn layout_set_encodes_body_and_requires_value() {
        let body = serde_json::json!({"notation": "a | b ~ c", "attention": {"a": 0.5}});
        let js = editor_bridge_js("layout_set", None, Some(&body)).expect("layout_set");
        // object の key の並びは `serde_json` の `preserve_order` の有無で変わるので、JSON として読み戻して比べる。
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
