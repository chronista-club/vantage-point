use serde::{Deserialize, Serialize};

#[cfg(test)]
use ts_rs::TS;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct RepoPaneState {
    pub path: String,
    pub name: String,
    #[serde(default)]
    pub expanded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
}

impl RepoPaneState {
    pub fn new(path: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            name: name.into(),
            expanded: false,
            state: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct HubNode {
    pub handle: String,
    #[serde(default)]
    pub node_id: String,
    #[serde(default)]
    pub endpoints_count: usize,
    #[serde(default)]
    pub connected: bool,
}

/// ⚠️ `bucket` / `order` を enum や必須にしないのは creo の値をそのまま運ぶため（空文字は webview の `normalizeActions` が丸める）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct ActionItem {
    pub id: String,
    #[serde(default)]
    #[cfg_attr(test, ts(optional))]
    pub atlas_id: Option<String>,
    #[serde(default)]
    #[cfg_attr(test, ts(optional))]
    pub kind: Option<String>,
    #[serde(default)]
    #[cfg_attr(test, ts(optional))]
    pub locked: Option<bool>,
    #[serde(default)]
    #[cfg_attr(test, ts(optional))]
    pub client_id: Option<String>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub bucket: String,
    #[serde(default)]
    pub order: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct ActionAtlas {
    pub id: String,
    pub name: String,
    pub path: String,
    pub writable: bool,
    #[serde(default, rename = "parentId")]
    pub parent_id: Option<String>,
    #[serde(default, rename = "isApps")]
    pub is_apps: bool,
    #[serde(default, rename = "createdAt")]
    pub created_at: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub owner: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct ActivitySnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world_path: Option<String>,
    pub node_online: bool,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub daemon_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub daemon_started_at: Option<String>,
    pub repo_count: usize,
    pub running_repo_count: usize,
    #[serde(default)]
    pub hub: String,
    #[serde(default)]
    pub hub_nodes: Vec<HubNode>,
    #[serde(default)]
    pub hub_auth: String,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub auth_targets: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub presence: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub update_available: bool,
    #[serde(default)]
    pub idle_timeout_minutes: u64,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub latest_version: Option<String>,
    #[serde(default)]
    pub update_applying: bool,
    #[serde(default)]
    pub auth_in_flight: Option<String>,
    #[serde(default)]
    pub actions: Vec<ActionItem>,
    /// ACTIONS の版（内容が変わった時だけ上がる、`0` = 未取得）。
    /// ⚠️ webview は変わった時だけ当てる（毎回当てると編集中の caret が飛ぶ）。`u64` にすると ts-rs が `bigint` を吐くので使わない。
    #[serde(default)]
    pub actions_rev: u32,
    #[serde(default)]
    pub actions_atlases: Vec<ActionAtlas>,
    #[serde(default)]
    pub actions_scope: String,
    #[serde(default)]
    #[cfg_attr(test, ts(type = "unknown"))]
    pub actions_sidebar_settings: serde_json::Value,
    #[serde(default)]
    pub actions_sidebar_error: String,
    #[serde(default)]
    pub actions_error: String,
    #[serde(default)]
    pub actions_imported: bool,
    /// `+` メニューの非表示枠と ⌘D の起動先（daemon health の投影）。`None` = 未取得 / 旧 daemon で、
    /// webview は既定（全枠 ON・shell · Console）で動く。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub new_pane: Option<NewPanePrefs>,
}

/// engine × mode（`tui` = Console / `gui` = Chat）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct PaneSlot {
    pub engine: String,
    pub mode: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct NewPanePrefs {
    /// 全 engine の並び（daemon が末尾補完済み）。空 = 旧 daemon（並べ替えない）。
    #[serde(default)]
    pub order: Vec<String>,
    #[serde(default)]
    pub hidden: Vec<PaneSlot>,
    /// `None` = 割り当てなし（daemon は実効値を返すので、未設定はここには来ない）。
    #[serde(default)]
    pub quick: Option<PaneSlot>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct SidebarState {
    pub processes: Vec<RepoPaneState>,
    #[serde(default)]
    pub activity: ActivitySnapshot,
    #[serde(default)]
    pub lanes_by_repo: std::collections::HashMap<String, Vec<crate::daemon_wire::LaneInfo>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_lane_address: Option<String>,
    /// ⚠️ `skip_serializing` にしてはいけない — webview への push payload でもあるので、sidebar に永久に届かなくなる。
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub origin_by_repo: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub devices_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currents_order: Option<Vec<String>>,
    #[serde(default)]
    pub awaiting_input: std::collections::HashMap<String, bool>,
    #[serde(default)]
    pub canvas_unread: std::collections::HashMap<String, u32>,
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub session_titles: std::collections::HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<DeviceSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub engine_usage: Option<crate::usage::UsageSnapshot>,
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub lane_sub_state: std::collections::HashMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct DeviceSnapshot {
    pub gear_id: String,
    pub name: String,
    pub present: bool,
    pub held: bool,
}

pub fn apply_device_event(devices: &mut Vec<DeviceSnapshot>, payload: &serde_json::Value) -> bool {
    if payload.get("kind").and_then(|v| v.as_str()) != Some("gears") {
        return false;
    }
    let Some(next) = payload
        .get("gears")
        .and_then(|v| serde_json::from_value::<Vec<DeviceSnapshot>>(v.clone()).ok())
    else {
        return false;
    };
    if *devices == next {
        return false;
    }
    *devices = next;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_state_starts_collapsed() {
        let p = RepoPaneState::new("/path", "demo");
        assert_eq!(p.path, "/path");
        assert_eq!(p.name, "demo");
        assert!(!p.expanded);
        assert!(p.state.is_none());
    }

    #[test]
    fn sidebar_state_serializes_round_trip() {
        let mut s = SidebarState::default();
        s.processes.push(RepoPaneState::new("/a", "alpha"));
        s.activity.node_online = true;
        s.activity.repo_count = 1;
        s.active_lane_address = Some("alpha/root".into());
        let json = serde_json::to_string(&s).unwrap();
        let parsed: SidebarState = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.processes.len(), 1);
        assert!(parsed.activity.node_online);
        assert_eq!(parsed.active_lane_address.as_deref(), Some("alpha/root"));
    }

    #[test]
    fn actions_catalog_survives_sidebar_wire() {
        let mut value = serde_json::to_value(SidebarState::default()).unwrap();
        value["activity"]["actions_atlases"] = serde_json::json!([
            {"id":"atlas-personal","name":"Personal","path":"/Work/Personal","writable":true,
             "parentId":"atlas-work","isApps":false,"createdAt":"2026-10-14T00:00:00Z",
             "source":"owned","owner":"account-a"}
        ]);
        value["activity"]["actions_sidebar_settings"] =
            serde_json::json!({"version":1,"order":{"root":["atlas-work"]},"hidden":[]});
        value["activity"]["actions_sidebar_error"] =
            serde_json::json!("並び設定を確認してください");
        value["activity"]["actions_scope"] = serde_json::json!("account-a");
        value["activity"]["actions_error"] = serde_json::json!("保存先を確認してください");
        let state: SidebarState = serde_json::from_value(value.clone()).unwrap();
        let roundtrip = serde_json::to_value(state).unwrap();
        for key in [
            "actions_atlases",
            "actions_sidebar_settings",
            "actions_sidebar_error",
            "actions_scope",
            "actions_error",
        ] {
            assert_eq!(roundtrip["activity"][key], value["activity"][key], "{key}");
        }
    }

    #[test]
    fn sidebar_state_ignores_retired_fields() {
        let json = r#"{"processes":[{"path":"/x","name":"x","expanded":true,"port":33000}],
            "widget":"activity","unread_notifications":{"x/lane/lead":2},
            "lane_inboxes":{"x/lane/lead":{"unread_count":0}},
            "active_component":{"repo_path":"","kind":"devices"},
            "activity":{"node_online":false,"repo_count":0,"running_repo_count":0}}"#;
        let parsed: SidebarState = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.processes.len(), 1);
        assert!(parsed.processes[0].expanded);
        assert!(!parsed.devices_active);
    }

    #[test]
    fn new_pane_prefs_survive_the_sidebar_wire_and_keep_none_distinct() {
        let health = serde_json::json!({
            "order": ["shell", "claude"],
            "hidden": [{ "engine": "codex", "mode": "gui" }],
            "quick": null
        });
        let prefs: NewPanePrefs = serde_json::from_value(health).unwrap();
        assert_eq!(prefs.quick, None);
        let mut s = SidebarState::default();
        assert!(
            serde_json::to_value(&s).unwrap()["activity"]
                .get("new_pane")
                .is_none(),
            "未取得は省略（webview が既定で動く）"
        );
        s.activity.new_pane = Some(prefs);
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(
            v["activity"]["new_pane"],
            serde_json::json!({ "order": ["shell", "claude"], "hidden": [{ "engine": "codex", "mode": "gui" }], "quick": null }),
            "quick: null（割り当てなし）は省略せず運ぶ"
        );
    }

    #[test]
    fn ts_rs_export_sidebar_state_generates_file() {
        // ts-rs 12 の `export_all` は Config 必須。`from_env()` で `TS_RS_EXPORT_DIR` を効かせ、自動 export test と出力先を揃える。
        <SidebarState as TS>::export_all(&ts_rs::Config::from_env())
            .expect("SidebarState binding export 失敗");
        let manifest = env!("CARGO_MANIFEST_DIR");
        let generated =
            std::path::Path::new(manifest).join("webview/src/generated/SidebarState.ts");
        assert!(
            generated.exists(),
            "SidebarState.ts が生成されていない: {}",
            generated.display()
        );
    }

    #[test]
    fn apply_device_event_replaces_gears_and_ignores_port_events() {
        use serde_json::json;
        let mut devs: Vec<DeviceSnapshot> = Vec::new();
        let gears = json!({"kind":"gears","gears":[
            {"gear_id":"roto","name":"ROTO-CONTROL","present":true,"held":true},
            {"gear_id":"lpd8","name":"LPD8","present":true,"held":false}
        ]});
        assert!(apply_device_event(&mut devs, &gears));
        assert_eq!(devs.len(), 2);
        assert_eq!(devs[0].gear_id, "roto");
        assert!(devs[0].held && !devs[1].held);
        assert!(!apply_device_event(&mut devs, &gears));
        for port_event in [
            json!({"kind":"device_connected","port_name":"Roto-Control","has_input":true,"held":false}),
            json!({"kind":"device_disconnected","port_name":"Roto-Control"}),
            json!({"kind":"control_event","port_name":"Roto-Control","event":{}}),
        ] {
            assert!(!apply_device_event(&mut devs, &port_event), "{port_event}");
        }
        assert_eq!(devs.len(), 2);
        assert!(!apply_device_event(
            &mut devs,
            &json!({"kind":"gears","gears":"x"})
        ));
        assert_eq!(devs.len(), 2);
        assert!(apply_device_event(
            &mut devs,
            &json!({"kind":"gears","gears":[]})
        ));
        assert!(devs.is_empty());
    }
}
