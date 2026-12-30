use std::sync::Arc;

use axum::{Json, extract::State, response::IntoResponse};

use crate::daemon::server::DaemonState;

#[derive(serde::Serialize)]
pub struct ServiceStatus {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
}

#[derive(serde::Serialize)]
pub struct HubNodeInfo {
    pub handle: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub node_id: String,
    pub endpoints_count: usize,
    pub connected: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub org: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub place: String,
}

#[derive(serde::Serialize)]
pub struct HealthResponse {
    pub world_path: String,
    pub status: &'static str,
    pub version: &'static str,
    pub pid: u32,
    pub started_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub services: Option<std::collections::HashMap<String, ServiceStatus>>,
    pub hub: &'static str,
    /// 既存 `hub` field は不変のまま additive に足す（旧 client は無視するだけで壊れない）。
    pub hub_nodes: Vec<HubNodeInfo>,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub hub_auth: &'static str,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub auth_targets: std::collections::BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub processes: Option<Vec<crate::capability::RepoHealthInfo>>,
    pub update_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
    pub actions: Vec<crate::creo::client::CreoAction>,
    /// 内容が変わった時だけ上がる。vp-app が毎回当て直すと編集中の行が書き戻され caret が飛ぶ。
    pub actions_rev: u32,
    pub actions_atlases: Vec<crate::creo::client::CreoAtlas>,
    pub actions_scope: String,
    pub actions_sidebar_settings: serde_json::Value,
    pub actions_sidebar_error: String,
    pub actions_error: String,
    pub actions_imported: bool,
    /// client のアイドル表示閾値と daemon の engine 停止猶予は同値なので、client に定数を二重に持たせない。
    pub idle_timeout_minutes: u64,
    /// `+` メニューの非表示枠と ⌘D の起動先。設定ページを開かなくても vp-app が起動直後から使えるように載せる。
    pub new_pane: crate::settings_file::NewPaneEffective,
    /// `vp-daemon` と常駐 `bokka` の最新リソース採取（I/O なしのキャッシュ読み取り）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process: Option<crate::daemon::process_metrics::ProcessHealthSnapshot>,
    /// Remote World listener が待ち受けている時だけ。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote: Option<crate::daemon::remote::RemoteInfo>,
}

fn bokka_service_status(st: &vp_bokka::resident::ResidentStatus) -> ServiceStatus {
    use vp_bokka::resident::ResidentState;
    let status = match st.state {
        ResidentState::Ready => {
            if st.latency_ms.is_some_and(|ms| ms > 1000) {
                "degraded"
            } else {
                "ok"
            }
        }
        ResidentState::Starting | ResidentState::Unavailable => "degraded",
        ResidentState::Disabled | ResidentState::Idle => "idle",
        ResidentState::Stopped => "down",
    };
    ServiceStatus {
        status,
        detail: Some(serde_json::json!({
            "state": st.state.label(),
            "backend": st.backend,
            "model": st.chat_model,
            "endpoint": st.endpoint,
            "pid": st.pid,
            "probe_ms": st.latency_ms,
            "metrics": st.metrics,
            "updated_at": st.updated_at,
        })),
    }
}

pub async fn health_handler(State(state): State<Arc<DaemonState>>) -> Json<HealthResponse> {
    Json(build_health_response(&state).await)
}

/// HTTP `/api/health` と Unison `daemon-control.health` が同じ実体を返すための共有入口。
/// loopback TCP が別プロセスに横取りされても、vp-app は QUIC 側で同一の応答を読める。
pub(crate) async fn build_health_response(state: &DaemonState) -> HealthResponse {
    let services = {
        let mut map = std::collections::HashMap::new();
        #[cfg(feature = "midi")]
        if let Some(devices) = state.devices.as_ref() {
            let b = devices.read().await;
            let ports = b.devices().read().await.len();
            let present = b.gears().iter().filter(|g| g.present).count();
            let held = b.gears().iter().filter(|g| g.present && g.held).count();
            let lnx_connected = b.midi_client.is_some();
            map.insert(
                "devices".to_string(),
                ServiceStatus {
                    status: if held > 0 { "active" } else { "idle" },
                    detail: Some(serde_json::json!({
                        "devices": ports,
                        "gears_present": present,
                        "gears_held": held,
                        "lnx_connected": lnx_connected,
                    })),
                },
            );
        }
        let (status, detail) = state.link.health();
        map.insert(
            "link".to_string(),
            ServiceStatus {
                status,
                detail: Some(detail),
            },
        );
        // 純粋なメモリ内スナップショット読み取り（外部 HTTP / ディスク I/O ゼロ）。
        if let Some(bokka) = vp_bokka::resident::current_status() {
            map.insert("bokka".to_string(), bokka_service_status(&bokka));
        }
        Some(map)
    };

    let processes = match state.daemon_cap.as_ref() {
        Some(daemon) => Some(daemon.read().await.presence_snapshot().await),
        None => None,
    };

    let hub_nodes = state
        .hub_nodes
        .get()
        .into_iter()
        .map(|w| HubNodeInfo {
            handle: w.handle,
            node_id: w.node_id,
            endpoints_count: w.endpoints.len(),
            connected: w.connected,
            org: w.org,
            place: w.place,
        })
        .collect();

    let (update_available, latest_version) = match state.update.as_ref() {
        Some(update) => update.read().await.cached_update_status(),
        None => (false, None),
    };

    let actions_snapshot = state.creo_actions.get();

    HealthResponse {
        world_path: crate::resolve::world_dir(),
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
        pid: std::process::id(),
        started_at: state.started_at.clone(),
        services,
        hub: state.hub_status.get().as_str(),
        hub_nodes,
        hub_auth: state.hub_auth.get().as_str(),
        auth_targets: auth_target_states(),
        processes,
        update_available,
        latest_version,
        idle_timeout_minutes: crate::repo::lane::idle_teardown_after_minutes(),
        new_pane: crate::settings_file::SettingsFile::load().new_pane_effective(),
        actions: actions_snapshot.items,
        actions_rev: actions_snapshot.rev,
        actions_atlases: actions_snapshot.atlases,
        actions_scope: actions_snapshot.scope,
        actions_sidebar_settings: actions_snapshot.sidebar_settings,
        actions_sidebar_error: actions_snapshot.sidebar_error,
        actions_error: actions_snapshot.error,
        actions_imported: actions_snapshot.imported,
        process: state.process_metrics.get(),
        remote: state.remote.get().cloned(),
    }
}

fn auth_target_states() -> std::collections::BTreeMap<String, String> {
    use crate::commands::auth::AuthTarget;
    let store = crate::commands::auth::read_store().unwrap_or_default();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    [AuthTarget::Hub, AuthTarget::Creo]
        .into_iter()
        .map(|t| {
            let state = auth_target_state(store.get(&t.audience()), now);
            (t.label().to_string(), state.to_string())
        })
        .collect()
}

fn auth_target_state(creds: Option<&crate::commands::auth::Credentials>, now: u64) -> &'static str {
    match creds {
        None => "none",
        // expires_at 不明は valid 扱い（`Credentials::is_expired` と同じ規律）。
        // refresh_token が生きている間は次の poll で巻き直せるので valid。invalid_grant で
        // refresh_token が捨てられたら expired に落ちる。
        Some(c) => match c.expires_at {
            Some(exp) if exp <= now && !c.has_refresh_token() => "expired",
            _ => "valid",
        },
    }
}

pub async fn shutdown_handler(State(state): State<Arc<DaemonState>>) -> impl IntoResponse {
    tracing::info!("Shutdown requested via API");
    state.shutdown_token.cancel();
    Json(serde_json::json!({"status": "shutting_down"}))
}

#[cfg(test)]
mod tests {

    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::{get, post};
    use tower::ServiceExt;

    #[tokio::test]
    async fn shutdown_handler_cancels_shutdown_token() {
        let state = crate::daemon::server::build_test_daemon_state().await;
        let token = state.shutdown_token.clone();
        assert!(!token.is_cancelled(), "前提: まだ cancel されていない");

        let app = Router::new()
            .route("/api/shutdown", post(shutdown_handler))
            .with_state(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/shutdown")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            token.is_cancelled(),
            "POST /api/shutdown は shutdown_token を cancel する"
        );
    }

    async fn daemon_health_body() -> serde_json::Value {
        let state = crate::daemon::server::build_test_daemon_state().await;
        health_body_of(state).await
    }

    async fn health_body_of(state: Arc<DaemonState>) -> serde_json::Value {
        let app = Router::new()
            .route("/api/health", get(health_handler))
            .with_state(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn actions_catalog_health_contract_is_always_present() {
        let body = daemon_health_body().await;
        assert_eq!(body["actions_atlases"], serde_json::json!([]));
        assert_eq!(body["actions_scope"], "");
        assert_eq!(body["actions_error"], "");
    }

    #[tokio::test]
    async fn daemon_health_key_set_is_pinned() {
        let body = daemon_health_body().await;
        let mut keys: Vec<&str> = body
            .as_object()
            .expect("body は JSON object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();

        let mut expected = vec![
            "actions",
            "actions_rev",
            "actions_atlases",
            "actions_sidebar_settings",
            "actions_sidebar_error",
            "actions_scope",
            "actions_error",
            "actions_imported",
            "auth_targets",
            "hub",
            "hub_nodes",
            "idle_timeout_minutes",
            "new_pane",
            "pid",
            "processes",
            "started_at",
            "status",
            "update_available",
            "version",
            "world_path",
        ];
        if cfg!(feature = "midi") {
            expected.push("services");
        }
        expected.sort_unstable();

        assert_eq!(keys, expected, "起動直後の daemon の key 集合");

        for omitted in ["hub_auth", "latest_version", "process"] {
            assert!(
                body.get(omitted).is_none(),
                "{omitted} は起動直後の daemon では省略される"
            );
        }
    }

    #[test]
    fn bokka_service_status_maps_resident_states_and_latency() {
        use vp_bokka::resident::{ResidentMetrics, ResidentState, ResidentStatus};

        let mut ok = ResidentStatus::new(ResidentState::Ready, "llama-server", "ready");
        ok.chat_model = Some("sarashina2.2-3b".into());
        ok.latency_ms = Some(12);
        ok.pid = Some(1234);
        ok.metrics = Some(ResidentMetrics {
            n_ctx: Some(4096),
            is_processing: Some(false),
            prompt_tokens_total: Some(100),
            ..ResidentMetrics::default()
        });
        let mapped = bokka_service_status(&ok);
        assert_eq!(mapped.status, "ok");
        let detail = mapped.detail.expect("detail");
        assert_eq!(detail["state"], "ready");
        assert_eq!(detail["probe_ms"], 12);
        assert_eq!(detail["metrics"]["n_ctx"], 4096);

        ok.latency_ms = Some(1500);
        assert_eq!(bokka_service_status(&ok).status, "degraded");

        let starting = ResidentStatus::new(ResidentState::Starting, "llama-server", "loading");
        assert_eq!(bokka_service_status(&starting).status, "degraded");

        let idle = ResidentStatus::new(ResidentState::Idle, "none", "idle");
        assert_eq!(bokka_service_status(&idle).status, "idle");

        let stopped = ResidentStatus::new(ResidentState::Stopped, "none", "stopped");
        assert_eq!(bokka_service_status(&stopped).status, "down");
    }

    #[tokio::test]
    async fn daemon_health_includes_process_when_cached() {
        let state = DaemonState::default();
        state
            .process_metrics
            .set(crate::daemon::process_metrics::ProcessHealthSnapshot {
                uptime_s: 30,
                rss_mb: 45.2,
                cpu_pct: 1.8,
                log_dir_bytes: 2048,
                bokka_rss_mb: Some(512.0),
                bokka_cpu_pct: Some(0.1),
                sampled_at: "2026-12-30T00:00:00Z".into(),
            });
        let resp = build_health_response(&state).await;
        let body = serde_json::to_value(resp).expect("serialize");
        assert_eq!(body["process"]["uptime_s"], 30);
        assert_eq!(body["process"]["rss_mb"], 45.2);
        assert_eq!(body["process"]["log_dir_bytes"], 2048);
        assert_eq!(body["process"]["bokka_rss_mb"], 512.0);
    }

    #[tokio::test]
    async fn daemon_health_defaults_are_pinned() {
        let body = daemon_health_body().await;

        assert_eq!(body["status"], "ok");
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            body["pid"].as_u64(),
            Some(u64::from(std::process::id())),
            "pid は自プロセス"
        );

        let started_at = body["started_at"].as_str().expect("started_at は文字列");
        assert!(
            chrono::DateTime::parse_from_rfc3339(started_at).is_ok(),
            "started_at は RFC3339: {started_at}"
        );

        assert_eq!(body["hub"], "disabled");
        assert_eq!(body["hub_nodes"].as_array().map(Vec::len), Some(0));

        // credential は XDG zone 外（`~/.vp/credentials.json`）で隔離できないので、値でなく domain を固定する。
        let auth = body["auth_targets"]
            .as_object()
            .expect("auth_targets は object");
        let mut targets: Vec<&str> = auth.keys().map(String::as_str).collect();
        targets.sort_unstable();
        assert_eq!(targets, ["creo", "hub"], "auth の宛先は 2 つで固定");
        for (target, state) in auth {
            let state = state.as_str().unwrap_or_default();
            assert!(
                matches!(state, "none" | "expired" | "valid"),
                "{target} の状態は 3 値のいずれか（実際: {state}）"
            );
        }

        assert_eq!(
            body["processes"].as_array().map(Vec::len),
            Some(0),
            "daemon 形は必ず配列"
        );

        assert_eq!(body["update_available"], false);

        assert_eq!(body["actions"].as_array().map(Vec::len), Some(0));
        assert_eq!(body["actions_rev"].as_u64(), Some(0));

        assert_eq!(
            body["idle_timeout_minutes"].as_u64(),
            Some(crate::repo::lane::idle_teardown_after_minutes()),
            "idle_timeout_minutes は idle_teardown_after_minutes() の投影"
        );

        assert_eq!(
            body["new_pane"],
            serde_json::to_value(crate::settings_file::SettingsFile::load().new_pane_effective())
                .unwrap(),
            "new_pane は settings.kdl の実効値の投影（vp-app が起動直後から ⌘D に使う）"
        );
    }

    #[tokio::test]
    async fn daemon_health_projects_the_given_instances() {
        use crate::daemon::hub_client::{HubAuthState, HubFederationState, NodeEntry};

        let state = crate::daemon::server::build_test_daemon_state().await;

        state.hub_status.set(HubFederationState::Connected);
        state.hub_auth.set(HubAuthState::Credentialed);
        state.hub_nodes.set(vec![NodeEntry {
            node_id: "node-1".to_string(),
            endpoints: vec!["[::1]:12879".to_string(), "127.0.0.1:12879".to_string()],
            handle: "@someone".to_string(),
            name: "someone".to_string(),
            registered_at: "2026-09-10T00:00:00Z".to_string(),
            connected: true,
            ..Default::default()
        }]);
        let changed = state
            .creo_actions
            .set(vec![crate::creo::client::CreoAction {
                id: "act-1".to_string(),
                text: "棚卸し 9-2 を進める".to_string(),
                done: false,
                bucket: "today".to_string(),
                order: "a0".to_string(),
                ..Default::default()
            }]);
        assert!(changed, "前提: 内容が変わったので rev が上がる");

        state
            .update
            .as_ref()
            .expect("daemon 形は Some")
            .write()
            .await
            .seed_cached_release_for_test("999.0.0");

        {
            let cap = state
                .daemon_cap
                .as_ref()
                .expect("daemon 形は Some")
                .read()
                .await;
            cap.repos_ref().write().await.insert(
                "/repos/vp".to_string(),
                crate::capability::RepoInfo {
                    name: "vp".to_string(),
                    path: std::path::PathBuf::from("/repos/vp"),
                    process_status: crate::capability::RepoStatus::Stopped,
                    port: None,
                    enabled: true,
                    active_lane: None,
                    atlas: None,
                },
            );
            cap.set_presence("/repos/vp", crate::capability::RepoPresenceState::Connected)
                .await;
        }

        let body = health_body_of(state).await;

        assert_eq!(body["hub"], "connected", "hub_status の投影");
        assert_eq!(
            body["hub_auth"], "credentialed",
            "hub_auth の投影（Unknown を脱したので key 自体も現れる）"
        );

        let nodes = body["hub_nodes"].as_array().expect("hub_nodes は配列");
        assert_eq!(nodes.len(), 1, "hub_nodes の投影");
        assert_eq!(nodes[0]["handle"], "@someone");
        assert_eq!(nodes[0]["node_id"], "node-1");
        assert_eq!(
            nodes[0]["endpoints_count"], 2,
            "endpoints は数だけを返す（`HubNodeInfo`）"
        );
        assert_eq!(nodes[0]["connected"], true);

        let actions = body["actions"].as_array().expect("actions は配列");
        assert_eq!(actions.len(), 1, "creo_actions の投影");
        assert_eq!(actions[0]["id"], "act-1");
        assert_eq!(
            body["actions_rev"].as_u64(),
            Some(1),
            "rev も同じ cache から来る（set で 0 → 1）"
        );

        let processes = body["processes"].as_array().expect("processes は配列");
        assert_eq!(processes.len(), 1, "daemon capability の presence 投影");
        assert_eq!(processes[0]["repo"], "vp");
        assert_eq!(processes[0]["presence"], "connected");

        assert_eq!(
            body["update_available"], true,
            "update capability の投影（既定は false なので別実体なら赤くなる）"
        );
        assert_eq!(
            body["latest_version"], "999.0.0",
            "既定では omit される key。値が出ること自体が実体の証拠"
        );
    }

    #[cfg(feature = "midi")]
    #[tokio::test]
    async fn daemon_health_reports_devices_service() {
        let body = daemon_health_body().await;
        let devices = body["services"]["devices"]
            .as_object()
            .expect("midi build の daemon は services.devices を返す");
        let status = devices["status"].as_str().unwrap_or_default();
        assert_eq!(status, "idle", "lnx 未接続の registry は何も掴んでいない");
        let detail = &devices["detail"];
        assert_eq!(
            detail["devices"].as_u64(),
            Some(0),
            "貸与された port は無い"
        );
        assert_eq!(detail["gears_present"].as_u64(), Some(0));
        assert_eq!(detail["gears_held"].as_u64(), Some(0));
        assert_eq!(detail["lnx_connected"], false);
        assert!(
            detail.get("midi_enabled").is_none() && detail.get("discovering").is_none(),
            "撤去した全体スイッチ / polling の field は出さない"
        );
    }

    #[test]
    fn auth_target_state_keeps_refreshable_expired_token_valid() {
        use crate::commands::auth::Credentials;
        let now = 1_000_000;
        let creds = |expires_at: Option<u64>, refresh: Option<&str>| Credentials {
            access_token: "at".to_string(),
            token_type: None,
            expires_at,
            refresh_token: refresh.map(str::to_string),
            scope: None,
        };
        assert_eq!(auth_target_state(None, now), "none");
        assert_eq!(
            auth_target_state(Some(&creds(Some(now + 60), None)), now),
            "valid"
        );
        assert_eq!(auth_target_state(Some(&creds(None, None)), now), "valid");
        assert_eq!(
            auth_target_state(Some(&creds(Some(now - 60), Some("rt"))), now),
            "valid",
            "access_token が切れても refresh_token が生きていれば次の poll で巻き直せる"
        );
        assert_eq!(
            auth_target_state(Some(&creds(Some(now - 60), None)), now),
            "expired"
        );
        assert_eq!(
            auth_target_state(Some(&creds(Some(now - 60), Some(" "))), now),
            "expired",
            "空白だけの refresh_token は巻き直せない"
        );
    }

    #[tokio::test]
    async fn daemon_health_started_at_is_the_states_value() {
        let state = crate::daemon::server::build_test_daemon_state().await;
        let expected = state.started_at.clone();

        let first = health_body_of(state.clone()).await;
        let second = health_body_of(state).await;

        assert_eq!(
            first["started_at"], expected,
            "started_at は state の値の投影（再計算しない）"
        );
        assert_eq!(
            second["started_at"], expected,
            "2 回目も同じ — 構築時に 1 度確定して以後不変"
        );
    }
}
