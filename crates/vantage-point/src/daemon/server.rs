use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::RwLock;
use unison::network::quic::QuicServer;
use unison::network::{
    CertSource, MessageType, NetworkError, ProtocolServer, channel::UnisonChannel,
};

use super::protocol::{ProcessLifecycleEvent, ProcessSnapshot};
use crate::capability::{RepoPresenceState, RunningRepo};

pub(crate) type ControlChannels = Arc<crate::repo::repo_registry::RepoRuntimes>;

pub struct DaemonState {
    /// 構築時に 1 度確定する。`Instant` から再計算すると sleep をまたいで wall clock とずれ、起動時刻が動いて見える。
    pub started_at: String,
    pub running_repos: Option<Arc<RwLock<HashMap<String, RunningRepo>>>>,
    pub repos: Option<Arc<RwLock<HashMap<String, crate::capability::RepoInfo>>>>,
    #[allow(clippy::type_complexity)]
    pub lane_registry: Option<Arc<RwLock<HashMap<String, Vec<crate::repo::lane::LaneInfo>>>>>,
    pub process_presence: Option<Arc<RwLock<HashMap<String, RepoPresenceState>>>>,
    pub process_lifecycle_tx: tokio::sync::broadcast::Sender<ProcessLifecycleEvent>,
    /// 生産者は repo 側の `publish_lanes`。`RepoRuntimes` と同じ Sender でないと生産者ゼロで永久沈黙する。
    pub lane_change_tx: tokio::sync::broadcast::Sender<String>,
    /// repo 停止では drop しない（retained canvas を再起動越しに保つ）。`RepoRuntimes` と同一の map で
    /// ないと、repo と gui が別々の router を使い、購読者に event が届かない。
    #[allow(clippy::type_complexity)]
    pub canvas_routers: Arc<RwLock<HashMap<String, Arc<crate::repo::topic_router::TopicRouter>>>>,
    /// `RepoRuntimes` と同一 Arc。nudge loop も同じ map を引くので、別実体だと forward 不能になる。
    pub(crate) control_channels: ControlChannels,
    pub daemon_cap: Option<Arc<RwLock<crate::capability::RepoManagerCapability>>>,
    pub vpdb: Option<crate::db::SharedVpDb>,
    pub devices_event_bus: Option<Arc<crate::capability::eventbus::EventBus>>,
    #[cfg(feature = "midi")]
    pub devices: Option<Arc<RwLock<crate::devices::DeviceRegistry>>>,
    pub wiremsg_store: Option<crate::capability::WiremsgStore>,
    pub wire_notifier: Option<crate::capability::WireNotifier>,
    pub delivery_notify: Option<Arc<tokio::sync::Notify>>,
    pub(crate) delegation_store: Option<crate::capability::DelegationStore>,
    pub event_log: super::event_log::EventLog,
    /// 30s poller と同一 Arc。別実体だと「書いたのに `/api/health` に出ない」になる。
    pub creo_actions: crate::creo::client::CreoActionsCache,
    pub update: Option<Arc<RwLock<crate::capability::UpdateCapability>>>,
    pub hub_status: crate::daemon::hub_client::HubFederationStatus,
    pub hub_nodes: crate::daemon::hub_client::HubNodesCache,
    pub hub_auth: crate::daemon::hub_client::HubAuthStatus,
    pub hub_relay: crate::daemon::hub_relay::HubRelaySession,
    /// `run_daemon` が作ったその 1 本を受け取る。handler 内で新設した token を cancel しても誰も止まらない。
    pub shutdown_token: tokio_util::sync::CancellationToken,
    pub actor_registry: Arc<RwLock<crate::capability::ActorRegistry>>,
    pub(crate) link: Arc<crate::daemon::link::LinkHub>,
    pub usage: Arc<crate::usage::UsageService>,
    pub process_metrics: crate::daemon::process_metrics::ProcessMetricsCache,
    /// Remote World listener が起動できた時だけ値を持つ。
    pub(crate) remote: super::remote::RemoteInfoCell,
}

impl Default for DaemonState {
    fn default() -> Self {
        let (process_lifecycle_tx, _) = tokio::sync::broadcast::channel(64);
        let (lane_change_tx, _) = tokio::sync::broadcast::channel(64);
        Self {
            started_at: chrono::Utc::now().to_rfc3339(),
            running_repos: None,
            repos: None,
            lane_registry: None,
            process_presence: None,
            process_lifecycle_tx,
            lane_change_tx,
            canvas_routers: Arc::new(RwLock::new(HashMap::new())),
            control_channels: Arc::new(crate::repo::repo_registry::RepoRuntimes::new()),
            daemon_cap: None,
            vpdb: None,
            devices_event_bus: None,
            #[cfg(feature = "midi")]
            devices: None,
            wiremsg_store: None,
            wire_notifier: None,
            delivery_notify: None,
            delegation_store: None,
            event_log: super::event_log::EventLog::new(),
            creo_actions: crate::creo::client::CreoActionsCache::new(),
            update: None,
            hub_status: crate::daemon::hub_client::HubFederationStatus::new(),
            hub_nodes: crate::daemon::hub_client::HubNodesCache::new(),
            hub_auth: crate::daemon::hub_client::HubAuthStatus::new(),
            hub_relay: crate::daemon::hub_relay::HubRelaySession::new(),
            shutdown_token: tokio_util::sync::CancellationToken::new(),
            actor_registry: Arc::new(RwLock::new(crate::capability::ActorRegistry::new())),
            link: Arc::new(crate::daemon::link::LinkHub::new()),
            usage: Arc::new(crate::usage::UsageService::inert()),
            process_metrics: crate::daemon::process_metrics::ProcessMetricsCache::new(),
            remote: Default::default(),
        }
    }
}

/// 全 field 必須 — 渡し忘れた field が既定の別実体で静かに埋まる経路を compile で塞ぐ。
pub(crate) struct DaemonAssembly {
    pub machine_capabilities: Arc<crate::daemon::machine_capabilities::MachineCapabilities>,
    pub hub_status: crate::daemon::hub_client::HubFederationStatus,
    pub hub_nodes: crate::daemon::hub_client::HubNodesCache,
    pub hub_auth: crate::daemon::hub_client::HubAuthStatus,
    pub hub_relay: crate::daemon::hub_relay::HubRelaySession,
    pub creo_actions: crate::creo::client::CreoActionsCache,
    pub shutdown_token: tokio_util::sync::CancellationToken,
    pub actor_registry: Arc<RwLock<crate::capability::ActorRegistry>>,
    pub started_at: String,
    pub vpdb: Option<crate::db::SharedVpDb>,
    pub control_channels: ControlChannels,
    pub canvas_routers: crate::repo::topic_router::CanvasRouters,
    pub lane_change_tx: tokio::sync::broadcast::Sender<String>,
    pub wiremsg_store: Option<crate::capability::WiremsgStore>,
    pub wire_notifier: crate::capability::WireNotifier,
    pub delivery_notify: Arc<tokio::sync::Notify>,
    pub delegation_store: Option<crate::capability::DelegationStore>,
    pub usage: Arc<crate::usage::UsageService>,
    pub process_metrics: crate::daemon::process_metrics::ProcessMetricsCache,
}

impl DaemonState {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) async fn assemble(a: DaemonAssembly) -> Self {
        let (running_repos, repos, lane_registry, process_presence) = {
            let rm = a.machine_capabilities.repo_manager.read().await;
            (
                rm.running_processes_ref(),
                rm.repos_ref(),
                rm.lane_registry_ref(),
                rm.process_presence_ref(),
            )
        };
        // event_bus は registry 内蔵 — 別に new() すると device event が vp-app に届かない。
        #[cfg(feature = "midi")]
        let (devices, devices_event_bus) = match a.machine_capabilities.devices.as_ref() {
            Some(d) => (Some(d.clone()), Some(d.read().await.event_bus().clone())),
            None => (None, None),
        };
        #[cfg(feature = "midi")]
        if let Some(d) = devices.as_ref() {
            d.write().await.set_lane_registry(lane_registry.clone());
        }
        #[cfg(not(feature = "midi"))]
        let devices_event_bus = None;
        let (process_lifecycle_tx, _) = tokio::sync::broadcast::channel(64);

        Self {
            started_at: a.started_at,
            running_repos: Some(running_repos),
            repos: Some(repos),
            lane_registry: Some(lane_registry),
            process_presence: Some(process_presence),
            process_lifecycle_tx,
            lane_change_tx: a.lane_change_tx,
            canvas_routers: a.canvas_routers,
            control_channels: a.control_channels,
            daemon_cap: Some(a.machine_capabilities.repo_manager.clone()),
            vpdb: a.vpdb,
            devices_event_bus,
            #[cfg(feature = "midi")]
            devices,
            wiremsg_store: a.wiremsg_store,
            wire_notifier: Some(a.wire_notifier),
            delivery_notify: Some(a.delivery_notify),
            delegation_store: a.delegation_store,
            event_log: super::event_log::EventLog::new(),
            creo_actions: a.creo_actions,
            update: Some(a.machine_capabilities.update.clone()),
            hub_status: a.hub_status,
            hub_nodes: a.hub_nodes,
            hub_auth: a.hub_auth,
            hub_relay: a.hub_relay,
            shutdown_token: a.shutdown_token,
            actor_registry: a.actor_registry,
            link: Arc::new(crate::daemon::link::LinkHub::new()),
            usage: a.usage,
            process_metrics: a.process_metrics,
            remote: Default::default(),
        }
    }
}

/// `UpdateCapability::new()` は `gh auth token` を叩き、`with_devices` は CoreMIDI thread と
/// lnx-server 接続を立てるので、test 用 constructor と手置きの registry を使う。
#[cfg(test)]
pub(crate) async fn build_test_daemon_state() -> Arc<DaemonState> {
    build_test_daemon_state_with_wire_store(None).await
}

#[cfg(test)]
pub(crate) async fn build_test_daemon_state_with_wire_store(
    wiremsg_store: Option<crate::capability::WiremsgStore>,
) -> Arc<DaemonState> {
    use crate::capability::{ActorRegistry, RepoManagerCapability, UpdateCapability};

    let repo_manager = Arc::new(RwLock::new(RepoManagerCapability::new()));
    let update = Arc::new(RwLock::new(UpdateCapability::new_for_test()));
    #[allow(unused_mut)]
    let mut machine_capabilities =
        crate::daemon::machine_capabilities::MachineCapabilities::new(repo_manager, update);
    #[cfg(feature = "midi")]
    {
        machine_capabilities.devices =
            Some(Arc::new(RwLock::new(crate::devices::DeviceRegistry::new(
                Arc::new(crate::capability::eventbus::EventBus::new()),
            ))));
    }
    let (lane_change_tx, _) = tokio::sync::broadcast::channel::<String>(64);
    Arc::new(
        DaemonState::assemble(DaemonAssembly {
            machine_capabilities: Arc::new(machine_capabilities),
            hub_status: crate::daemon::hub_client::HubFederationStatus::new(),
            hub_nodes: crate::daemon::hub_client::HubNodesCache::new(),
            hub_auth: crate::daemon::hub_client::HubAuthStatus::new(),
            hub_relay: crate::daemon::hub_relay::HubRelaySession::new(),
            creo_actions: crate::creo::client::CreoActionsCache::new(),
            shutdown_token: tokio_util::sync::CancellationToken::new(),
            actor_registry: Arc::new(RwLock::new(ActorRegistry::new())),
            started_at: chrono::Utc::now().to_rfc3339(),
            vpdb: None,
            control_channels: Arc::new(crate::repo::repo_registry::RepoRuntimes::new()),
            canvas_routers: Default::default(),
            lane_change_tx,
            wiremsg_store,
            wire_notifier: crate::capability::WireNotifier::new(),
            delivery_notify: Arc::new(tokio::sync::Notify::new()),
            delegation_store: None,
            usage: Arc::new(crate::usage::UsageService::inert()),
            process_metrics: crate::daemon::process_metrics::ProcessMetricsCache::new(),
        })
        .await,
    )
}

pub(crate) async fn registry_process_snapshot(
    running_repos: &Arc<RwLock<HashMap<String, RunningRepo>>>,
) -> Vec<serde_json::Value> {
    let procs = running_repos.read().await;
    procs
        .values()
        .map(|p| serde_json::to_value(p).unwrap_or_default())
        .collect()
}

/// cfg を呼び手へ漏らさないための alias（midi 無し build でも同じ arity で呼べる）。
#[cfg(feature = "midi")]
pub(crate) type MidiDevices = Option<Arc<RwLock<crate::devices::DeviceRegistry>>>;
#[cfg(not(feature = "midi"))]
pub(crate) type MidiDevices = Option<()>;

static SETTINGS_FILE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn update_settings_with_store<L, S>(
    lock: &std::sync::Mutex<()>,
    load: L,
    save: S,
    payload: &serde_json::Value,
) -> Result<crate::settings_file::SettingsFile, String>
where
    L: FnOnce() -> crate::settings_file::SettingsFile,
    S: FnOnce(&crate::settings_file::SettingsFile) -> Result<(), String>,
{
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut settings = load();
    apply_settings_set(&mut settings, payload)?;
    save(&settings)?;
    Ok(settings)
}

/// 保存できた値だけを、動いている daemon に効かせる。`SETTINGS_FILE_LOCK` の中で呼ぶ（並ぶ保存と順序を揃える）。
fn save_and_apply(
    s: &crate::settings_file::SettingsFile,
    save: impl FnOnce(&crate::settings_file::SettingsFile) -> Result<(), String>,
) -> Result<(), String> {
    save(s)?;
    crate::repo::lane::set_idle_teardown_after_minutes(s.idle_timeout_minutes_effective());
    Ok(())
}

/// 未設定の key は `null` でなく省略し、「未設定」と「明示的に空」を wire 上で区別する。
fn user_settings_json(s: &crate::settings_file::SettingsFile) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    if let Some(level) = &s.log_level {
        out.insert("log_level".into(), serde_json::json!(level));
    }
    if let Some(minutes) = s.idle_timeout_minutes {
        out.insert("idle_timeout_minutes".into(), serde_json::json!(minutes));
    }
    if let Some(agent) = s.default_lane.as_ref().and_then(|l| l.agent.as_ref()) {
        out.insert("default_agent".into(), serde_json::json!(agent));
    }
    // 能力判定は daemon 側でやる。vp-app は vantage-point crate に依存せず
    // `EngineKind::takes_model_intent` を知らないので、client 側に複製すると片方だけ古くなる。
    let effective_agent = s
        .default_lane
        .clone()
        .unwrap_or_default()
        .agent_effective()
        .to_string();
    out.insert(
        "default_agent_takes_model".into(),
        serde_json::json!(crate::settings_file::agent_accepts_model(&effective_agent)),
    );
    if crate::settings_file::agent_accepts_model(&effective_agent)
        && let Some(model) = s.engine_profile(&effective_agent).model
    {
        out.insert("default_model".into(), serde_json::json!(model));
    }
    out.insert(
        "engine_profiles".into(),
        engine_profiles_json(s, &crate::conversation::engine_profile::observed()),
    );
    // 実効値で返す。既定（全枠 ON・shell · Console）や能力表を client に複製させない。
    let np = s.new_pane_effective();
    out.insert(
        "new_pane".into(),
        serde_json::json!({
            "order": np.order,
            "hidden": np.hidden,
            "quick": np.quick,
            "quick_default": s.quick_pane_is_default(),
            "slots": crate::settings_file::new_pane_slots(),
        }),
    );
    serde_json::Value::Object(out)
}

/// engine ごとの既定プロファイルと、軸ごとの候補。`choices: null` = まだ観測していない。
fn engine_profiles_json(
    s: &crate::settings_file::SettingsFile,
    catalog: &crate::conversation::engine_profile::EngineCatalog,
) -> serde_json::Value {
    use crate::conversation::EngineKind;
    use crate::conversation::engine_profile::{ProfileAxis, auto_approves, mode_reaches_console};
    let lane_agent = s.default_lane.clone().unwrap_or_default();
    let lane_agent = lane_agent.agent_effective();
    s.new_pane_effective()
        .order
        .iter()
        .filter_map(|engine| {
            let kind = EngineKind::from_agent(engine)?;
            let profile = s.engine_profile(engine);
            let axes: Vec<_> = kind
                .profile_axes()
                .iter()
                .map(|axis| {
                    let value = match axis {
                        ProfileAxis::Model => &profile.model,
                        ProfileAxis::Effort => &profile.effort,
                        ProfileAxis::Mode => &profile.mode,
                    };
                    let value = value.as_deref().unwrap_or("");
                    let value = match axis {
                        ProfileAxis::Mode => {
                            crate::conversation::engine_profile::canonical_mode(kind, value)
                        }
                        _ => value,
                    };
                    serde_json::json!({
                        "axis": axis.name(),
                        "value": value,
                        "choices": catalog.choices(kind, *axis, profile.model.as_deref()),
                    })
                })
                .collect();
            Some(serde_json::json!({
                "engine": engine,
                "default_lane": crate::settings_file::SELECTABLE_AGENTS.contains(&engine.as_str()),
                "is_default_lane": engine == lane_agent,
                "mode_chat_only": !mode_reaches_console(kind),
                "auto_approves": auto_approves(kind),
                "axes": axes,
            }))
        })
        .collect()
}

/// `{ engine, model?, effort?, mode? }` で 1 engine のプロファイルを部分更新する。空文字 = その軸を既定に戻す。
fn apply_engine_profile_set(
    next: &mut crate::settings_file::SettingsFile,
    raw: &serde_json::Value,
    catalog: &crate::conversation::engine_profile::EngineCatalog,
) -> Result<(), String> {
    use crate::conversation::EngineKind;
    use crate::conversation::engine_profile::{ProfileAxis, reconcile_effort, validate_axis};
    let fields = raw
        .as_object()
        .ok_or_else(|| format!("engine_profile が不正です: {raw}"))?;
    let engine = fields
        .get("engine")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let kind = EngineKind::from_agent(engine)
        .ok_or_else(|| format!("engine_profile の engine が不正です: {engine:?}"))?;
    if let Some(key) = fields
        .keys()
        .find(|k| *k != "engine" && !ProfileAxis::ALL.iter().any(|a| a.name() == *k))
    {
        return Err(format!("engine_profile に未知の項目があります: {key:?}"));
    }
    let mut profile = next.engine_profile(engine);
    for axis in ProfileAxis::ALL {
        let Some(raw) = fields.get(axis.name()) else {
            continue;
        };
        let value = raw
            .as_str()
            .ok_or_else(|| {
                format!(
                    "engine_profile の {} が不正です: {raw}（文字列で指定してください）",
                    axis.name()
                )
            })?
            .trim();
        if !value.is_empty() {
            validate_axis(kind, axis, value)?;
        }
        let slot = match axis {
            ProfileAxis::Model => &mut profile.model,
            ProfileAxis::Effort => &mut profile.effort,
            ProfileAxis::Mode => &mut profile.mode,
        };
        *slot = (!value.is_empty()).then(|| value.to_string());
    }
    if fields.contains_key("model") || fields.contains_key("effort") {
        reconcile_effort(kind, &mut profile, catalog);
    }
    next.set_engine_profile(profile);
    Ok(())
}

fn pane_slot_from_json(
    field: &str,
    raw: &serde_json::Value,
) -> Result<crate::settings_file::PaneSlot, String> {
    let text = |k: &str| raw.get(k).and_then(|v| v.as_str());
    let (Some(engine), Some(mode)) = (text("engine"), text("mode")) else {
        return Err(format!(
            "{field} が不正です: {raw}（{{ engine, mode }} で指定してください）"
        ));
    };
    crate::settings_file::validate_pane_slot(engine, mode).map_err(|e| format!("{field}: {e}"))
}

fn apply_new_pane_set(
    next: &mut crate::settings_file::SettingsFile,
    payload: &serde_json::Value,
) -> Result<(), String> {
    use crate::settings_file::{EngineOrder, HidePane, NewPane, QUICK_PANE_NONE, QuickPaneNode};
    let mut np = next.new_pane.clone().unwrap_or_default();
    if let Some(raw) = payload.get("new_pane_order") {
        // 並びは丸ごと置き換える。null / 空文字 / 空配列 = 既定順に戻す。
        let cleared = raw.is_null() || raw.as_str().is_some_and(|s| s.trim().is_empty());
        let mut explicit: Vec<String> = Vec::new();
        if let Some(items) = raw.as_array() {
            let known = crate::settings_file::default_engine_order();
            for item in items {
                let e = item
                    .as_str()
                    .map(str::trim)
                    .filter(|e| known.iter().any(|k| k == e))
                    .ok_or_else(|| {
                        format!(
                            "new_pane_order の engine が不正です: {item}（{}）",
                            known.join(" | ")
                        )
                    })?;
                explicit.push(e.to_string());
            }
        } else if !cleared {
            return Err(format!(
                "new_pane_order が不正です: {raw}（[\"claude\", ...] で指定してください）"
            ));
        }
        let resolved = crate::settings_file::resolve_engine_order(&explicit);
        // 既定順と同じなら書かない（将来 engine が増えた時に既定順へ自然に並ぶ）。
        np.order = (resolved != crate::settings_file::default_engine_order())
            .then_some(EngineOrder { engines: resolved });
    }
    if let Some(raw) = payload.get("new_pane_hidden") {
        // 一覧は丸ごと置き換える。null / 空文字 / 空配列 = 全枠を出す（未設定に戻す）。
        let mut hide: Vec<HidePane> = Vec::new();
        let cleared = raw.is_null() || raw.as_str().is_some_and(|s| s.trim().is_empty());
        if let Some(items) = raw.as_array() {
            for item in items {
                let slot = pane_slot_from_json("new_pane_hidden", item)?;
                let h = HidePane::of(&slot);
                if !hide.contains(&h) {
                    hide.push(h);
                }
            }
        } else if !cleared {
            return Err(format!(
                "new_pane_hidden が不正です: {raw}（[{{ engine, mode }}, ...] で指定してください）"
            ));
        }
        np.hide = hide;
    }
    if let Some(raw) = payload.get("quick_pane") {
        np.quick_pane = match raw.as_str().map(str::trim) {
            Some("") => None,
            Some(QUICK_PANE_NONE) => Some(QuickPaneNode::none()),
            Some(other) => {
                return Err(format!(
                    "quick_pane が不正です: {other:?}（{{ engine, mode }} | \"none\" | \"\"）"
                ));
            }
            // null は「割り当てなし」と「既定に戻す」のどちらにも読めるので引き受けない。
            None if raw.is_object() => {
                Some(QuickPaneNode::of(&pane_slot_from_json("quick_pane", raw)?))
            }
            None => {
                return Err(format!(
                    "quick_pane が不正です: {raw}（{{ engine, mode }} | \"none\"（割り当てなし）| \"\"（既定に戻す））"
                ));
            }
        };
    }
    next.new_pane = (np != NewPane::default()).then_some(np);
    Ok(())
}

fn apply_settings_set(
    settings: &mut crate::settings_file::SettingsFile,
    payload: &serde_json::Value,
) -> Result<(), String> {
    let mut next = settings.clone();
    if let Some(raw) = payload.get("log_level").filter(|v| !v.is_null()) {
        let v = raw
            .as_str()
            .ok_or_else(|| format!("log_level が不正です: {raw}（文字列で指定してください）"))?
            .trim();
        if v.is_empty() {
            next.log_level = None;
        } else {
            // 綴り違いはエラーで返す。黙って捨てると「設定したのに効かない」になる。
            let candidate = crate::settings_file::SettingsFile {
                log_level: Some(v.to_string()),
                ..Default::default()
            };
            if candidate.log_level_valid().is_none() {
                return Err(format!(
                    "log_level が不正です: {v:?}（trace|debug|info|warn|error）"
                ));
            }
            next.log_level = Some(v.to_ascii_lowercase());
        }
    }
    if let Some(raw) = payload.get("idle_timeout_minutes") {
        if raw.is_null() || raw.as_str().is_some_and(|s| s.trim().is_empty()) {
            next.idle_timeout_minutes = None;
        } else {
            // 0 はエラー。時間の値に「無効化」の意味を兼ねさせない。
            let minutes = raw
                .as_u64()
                .filter(|m| *m > 0)
                .ok_or_else(|| format!("idle_timeout_minutes が不正です: {raw}（1 以上の整数）"))?;
            next.idle_timeout_minutes = Some(minutes);
        }
    }
    // agent を先に確定してから model を検証する。逆順だと「codex / grok に claude の model」を弾けない。
    let touches = |key: &str| payload.get(key).is_some_and(|v| !v.is_null());
    if touches("default_agent") || touches("default_model") || touches("engine_profile") {
        next.absorb_legacy_model();
    }
    let mut lane = next.default_lane.clone().unwrap_or_default();
    if let Some(raw) = payload.get("default_agent").filter(|v| !v.is_null()) {
        let v = raw
            .as_str()
            .ok_or_else(|| format!("default_agent が不正です: {raw}（文字列で指定してください）"))?
            .trim();
        if v.is_empty() {
            lane.agent = None;
        } else if crate::settings_file::SELECTABLE_AGENTS.contains(&v) {
            lane.agent = Some(v.to_string());
        } else {
            return Err(format!(
                "default_agent が不正です: {v:?}（{}）",
                crate::settings_file::SELECTABLE_AGENTS.join(" | ")
            ));
        }
    }
    if let Some(raw) = payload.get("default_model").filter(|v| !v.is_null()) {
        let v = raw
            .as_str()
            .ok_or_else(|| format!("default_model が不正です: {raw}（文字列で指定してください）"))?
            .trim();
        // 既定 agent の model は、その engine のプロファイルに置く。
        let agent = lane.agent_effective().to_string();
        if !v.is_empty() {
            // model を受け付けない agent への指定は、保存しても無視されるだけなのでエラーで返す。
            if !crate::settings_file::agent_accepts_model(&agent) {
                return Err(format!(
                    "{agent} は VP から model を指定できません（model は {agent} 側で選択します）"
                ));
            }
            if !crate::lane::engine_model::is_valid_model(v) {
                return Err(format!("default_model の形式が不正です: {v:?}"));
            }
        }
        if crate::settings_file::agent_accepts_model(&agent) {
            apply_engine_profile_set(
                &mut next,
                &serde_json::json!({ "engine": agent, "model": v }),
                &crate::conversation::engine_profile::observed(),
            )?;
        }
    }
    if let Some(raw) = payload.get("engine_profile").filter(|v| !v.is_null()) {
        apply_engine_profile_set(
            &mut next,
            raw,
            &crate::conversation::engine_profile::observed(),
        )?;
    }
    next.default_lane = (lane != crate::settings_file::DefaultLane::default()).then_some(lane);
    apply_new_pane_set(&mut next, payload)?;
    *settings = next;
    Ok(())
}

pub(crate) async fn handle_daemon_control(
    state: &DaemonState,
    daemon_cap: &Arc<RwLock<crate::capability::RepoManagerCapability>>,
    creo_actions: &crate::creo::client::CreoActionsCache,
    machine_devices: &MidiDevices,
    method: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    // read guard は arm ごとに取り直して即解放する（outer guard を長時間共有させない）。
    match method {
        "repos/list" => {
            let list = daemon_cap.read().await.list_repos().await;
            serde_json::to_value(&list).map_err(|e| e.to_string())
        }
        "repos/add" => {
            let name = payload["name"]
                .as_str()
                .ok_or_else(|| "name is required".to_string())?;
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let info = daemon_cap
                .read()
                .await
                .add_repo(name, path)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_value(&info).map_err(|e| e.to_string())
        }
        "repos/remove" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            daemon_cap
                .read()
                .await
                .remove_repo(path)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({"status": "removed", "path": path}))
        }
        "repos/rename" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let name = payload["name"]
                .as_str()
                .ok_or_else(|| "name is required".to_string())?;
            daemon_cap
                .read()
                .await
                .rename_repo(path, name)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({"status": "renamed", "path": path, "name": name}))
        }
        "repos/set_enabled" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let enabled = payload["enabled"]
                .as_bool()
                .ok_or_else(|| "enabled is required".to_string())?;
            daemon_cap
                .read()
                .await
                .set_repo_enabled(path, enabled)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({"status": "ok", "path": path, "enabled": enabled}))
        }
        "repos/set_atlas" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            // null / 欠落 = `.vp.kdl` に戻す、"" = 明示的に解除、それ以外 = 昇格（カンマ区切りで複数所属、
            // 先頭 = Primary。正規化は repos_file::AtlasOverride）
            let atlas = payload["atlas"].as_str();
            daemon_cap
                .read()
                .await
                .set_repo_atlas(path, atlas)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({"status": "ok", "path": path, "atlas": atlas}))
        }
        "repos/update" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let name = payload["name"].as_str();
            let enabled = payload["enabled"].as_bool();
            let cap = daemon_cap.read().await;
            crate::daemon::control_ops::apply_repo_update(&cap, path, name, enabled).await?;
            Ok(serde_json::json!({"status": "updated", "path": path}))
        }
        "repos/sync" => {
            let outcome = daemon_cap
                .read()
                .await
                .sync_repos()
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({ "removed": outcome.removed }))
        }
        "repos/reload" => {
            daemon_cap.read().await.reload_config().await;
            Ok(serde_json::json!({"status": "reloaded"}))
        }
        "repos/reorder" => {
            let paths: Vec<String> = serde_json::from_value(payload["paths"].clone())
                .map_err(|e| format!("paths is required (string array): {}", e))?;
            daemon_cap
                .read()
                .await
                .reorder_repos(&paths)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({"status": "reordered", "count": paths.len()}))
        }
        "repos/start" => {
            let name = payload["name"]
                .as_str()
                .ok_or_else(|| "name is required".to_string())?;
            let proc = daemon_cap
                .read()
                .await
                .start_process(name)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({
                "status": "started",
                "name": proc.repo_name,
                "path": proc.repo_path.to_string_lossy(),
            }))
        }
        "repos/stop" => {
            let name = payload["name"]
                .as_str()
                .ok_or_else(|| "name is required".to_string())?;
            daemon_cap
                .read()
                .await
                .stop_process(name)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({"status": "stopped", "name": name}))
        }
        // 内部に grace sleep が入るので read guard を保持したまま await しない（clone してから解放）。
        // guard 越しだと restart 中の数秒、他のリクエストが全部待たされる。
        "repos/restart" => {
            let name = payload["name"]
                .as_str()
                .ok_or_else(|| "name is required".to_string())?;
            let cap = {
                let guard = daemon_cap.read().await;
                guard.clone()
            };
            let proc = cap.restart_process(name).await.map_err(|e| e.to_string())?;
            serde_json::to_value(&proc).map_err(|e| e.to_string())
        }
        "lanes/list" => {
            let query: crate::daemon::control_ops::LanesQuery =
                serde_json::from_value(payload).unwrap_or_default();
            let cap = daemon_cap.read().await;
            let lanes = crate::daemon::control_ops::collect_lanes(&cap, &query).await;
            Ok(serde_json::json!({ "count": lanes.len(), "lanes": lanes }))
        }
        "lanes/create" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let name = payload["name"]
                .as_str()
                .ok_or_else(|| "name is required".to_string())?;
            let (branch, agent) = crate::daemon::control_ops::resolve_create_lane_args(
                name,
                payload["branch"].as_str(),
                payload["agent"].as_str(),
            );
            let info = daemon_cap
                .read()
                .await
                .create_lane(path, name, &branch, &agent)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_value(&info).map_err(|e| e.to_string())
        }
        "lanes/set_active" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let address = payload["address"]
                .as_str()
                .ok_or_else(|| "address is required".to_string())?;
            daemon_cap
                .read()
                .await
                .set_active_lane(path, address)
                .await
                .map_err(|e| e.to_string())?;
            Ok(serde_json::json!({"status": "active_lane set", "path": path, "address": address}))
        }
        // 帳簿は surrealkv の OS 排他ロックで daemon が専有するので、CLI はこの RPC 経由でしか読み書きできない。
        // 名前 → id の解決はここでしない（CLI が `lane_id` を送る）。daemon が見たことのない disk 上の
        // worktree も対象なので、registry から引くとそれらが黙って記録から落ちる。
        "host/farewell_observe" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let observations: Vec<crate::host::ledger::FarewellObservation> =
                serde_json::from_value(payload["observations"].clone())
                    .map_err(|e| format!("observations が不正: {e}"))?;
            let db = daemon_cap.read().await.vpdb().cloned();
            let now = chrono::Utc::now().to_rfc3339();
            let pending = crate::host::ledger::record_farewell_observations(
                db.as_ref(),
                path,
                &observations,
                &now,
            )
            .await;
            Ok(serde_json::json!({ "pending": pending }))
        }
        "host/farewell_reclaimed" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let lanes: Vec<crate::host::ledger::FarewellObservation> =
                serde_json::from_value(payload["lanes"].clone())
                    .map_err(|e| format!("lanes が不正: {e}"))?;
            let db = daemon_cap.read().await.vpdb().cloned();
            let now = chrono::Utc::now().to_rfc3339();
            let recorded =
                crate::host::ledger::record_farewell_reclaimed(db.as_ref(), path, &lanes, &now)
                    .await;
            Ok(serde_json::json!({ "recorded": recorded }))
        }
        // `gh` 不在は `available:false`、失敗は `error` で返し、どちらも Err にしない。
        "lane/prs" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let prs = crate::lane::prs::list_open_prs(std::path::Path::new(path)).await;
            serde_json::to_value(&prs).map_err(|e| e.to_string())
        }
        // daemon が唯一の書き手なので cache を持たず file を都度読む（書き込み中の途中状態と交差しないよう同じ lock を通す）。
        "settings/get" => {
            let settings = {
                let _guard = SETTINGS_FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                crate::settings_file::SettingsFile::load()
            };
            Ok(user_settings_json(&settings))
        }
        // settings.kdl の書き手はここだけ。並列 RPC の read-modify-write 競合で片方の部分更新が消えないよう直列化する。
        "settings/set" => {
            let settings = update_settings_with_store(
                &SETTINGS_FILE_LOCK,
                crate::settings_file::SettingsFile::load,
                |s| save_and_apply(s, |s| s.save().map_err(|e| e.to_string())),
                &payload,
            )?;
            Ok(user_settings_json(&settings))
        }
        "pins/get" => Ok(super::midi_pins::get(&crate::config::vp_state_dir())),
        "pins/set" => {
            let repos: Vec<(String, String)> = daemon_cap
                .read()
                .await
                .list_repos()
                .await
                .into_iter()
                .map(|r| (r.name, r.path.to_string_lossy().into_owned()))
                .collect();
            super::midi_pins::set(&crate::config::vp_state_dir(), &repos, &payload)
        }
        "host/farewell_log" => {
            let path = payload["path"]
                .as_str()
                .ok_or_else(|| "path is required".to_string())?;
            let limit = payload["limit"].as_u64().unwrap_or(0) as usize;
            let db = daemon_cap.read().await.vpdb().cloned();
            let entries = crate::host::ledger::farewell_history(db.as_ref(), path, limit).await;
            Ok(serde_json::json!({ "entries": entries }))
        }
        "hub/discover" => {
            let Some(addr) = crate::daemon::hub_client::hub_addr() else {
                return Err(format!(
                    "hub addr 未設定（env {} / config.kdl hub-addr）— hub federation 無効",
                    crate::daemon::hub_client::HUB_ADDR_ENV
                ));
            };
            let client = crate::daemon::hub_client::HubClient::connect(&addr, 3)
                .await
                .map_err(|e| e.to_string())?;
            let nodes = client.discover().await.map_err(|e| e.to_string())?;
            // object で包む。vp-daemon.kdl の returns 記述（unison-mcp の synthesized tool）と一致させる。
            Ok(serde_json::json!({ "nodes": nodes }))
        }
        "hub/reconnect" => {
            crate::daemon::hub_client::request_hub_reconnect();
            Ok(serde_json::json!({ "ok": true }))
        }
        "devices/midi-use" => {
            #[cfg(feature = "midi")]
            {
                let devices = machine_devices
                    .as_ref()
                    .ok_or("MIDI registry unavailable")?;
                if let Some(request) = payload.get("set") {
                    let request: lnx_client::SetEnabled =
                        serde_json::from_value(request.clone()).map_err(|e| e.to_string())?;
                    crate::midi_use::set_device(devices, request)
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Ok(devices.read().await.midi_service_status())
            }
            #[cfg(not(feature = "midi"))]
            {
                Err("MIDI feature is unavailable".into())
            }
        }
        "devices/midi-nanokontrol" => {
            #[cfg(feature = "midi")]
            {
                let devices = machine_devices
                    .as_ref()
                    .ok_or("MIDI registry unavailable")?;
                crate::devices::run_nanokontrol_sysex(devices, &payload)
                    .await
                    .map_err(|e| e.to_string())
            }
            #[cfg(not(feature = "midi"))]
            {
                let _ = payload;
                Err("MIDI feature is unavailable".into())
            }
        }
        "actions/refresh" => {
            creo_actions.refresh().await.map_err(|e| e.to_string())?;
            let snapshot = creo_actions.get();
            if snapshot.scope.is_empty() {
                return Err("Creo にログインしてください".into());
            }
            if !snapshot.error.is_empty() {
                return Err(snapshot.error);
            }
            Ok(serde_json::json!({"ok":true}))
        }
        // cache の持ち主が書く（write-through）。vp-app が creo を直に叩くと「書いたのに戻る」が起きる。
        // `removed` に明示された id だけを消す。webview の一覧は push 前に短く見えることがあり、不在から推論すると全消しになる。
        "actions/save" => {
            let write: crate::creo::client::ActionsWrite = serde_json::from_value(payload)
                .map_err(|e| format!("actions/save の payload: {e}"))?;
            let saved = creo_actions.save(&write).await.map_err(|e| e.to_string())?;
            // `saved: false` = creo 未ログイン。error ではない。
            Ok(serde_json::json!({ "ok": true, "saved": saved }))
        }
        // vp-app の liveness probe。passive subscriber だけだと dead 検知が QUIC idle timeout 60s 任せになる。
        "ping" => Ok(serde_json::json!({ "pong": true })),
        // HTTP `/api/health` と同一の応答。loopback TCP :32000 が別プロセスに横取りされても vp-app が診断できる内部口。
        "health" => {
            serde_json::to_value(crate::repo::http::health::build_health_response(state).await)
                .map_err(|e| e.to_string())
        }
        other => Err(format!("不明なメソッド: daemon-control.{}", other)),
    }
}

/// 失敗を成功の frame に `{"error": …}` で詰めない — 受け手が成功の形で decode して理由を取りこぼす。
pub(crate) async fn send_result(
    channel: &UnisonChannel,
    request_id: u64,
    method: &str,
    result: Result<serde_json::Value, String>,
) -> Result<(), NetworkError> {
    match result {
        Ok(value) => channel.send_response(request_id, method, &value).await,
        Err(reason) => send_refusal(channel, request_id, method, &reason).await,
    }
}

pub(crate) async fn send_refusal(
    channel: &UnisonChannel,
    request_id: u64,
    method: &str,
    reason: &str,
) -> Result<(), NetworkError> {
    channel
        .send_error(request_id, method, &serde_json::json!({ "error": reason }))
        .await
}

/// ロック順序: running_repos → lane_registry（deadlock 回避）。
#[allow(clippy::type_complexity)]
pub(crate) async fn build_node_lanes(
    running_repos: &Arc<RwLock<HashMap<String, RunningRepo>>>,
    lane_registry: &Option<Arc<RwLock<HashMap<String, Vec<crate::repo::lane::LaneInfo>>>>>,
    daemon_cap: &Option<Arc<RwLock<crate::capability::RepoManagerCapability>>>,
) -> Vec<serde_json::Value> {
    // 並び順は sidebar（repo_order）と一致させる。物理 controller の track button N が sidebar の N 番目に対応する。
    let order: Vec<String> = match daemon_cap {
        Some(w) => w
            .read()
            .await
            .list_repos()
            .await
            .into_iter()
            .map(|p| p.name)
            .collect(),
        None => Vec::new(),
    };
    // ロック順序: running_repos → lane_registry。
    let mut entries: Vec<(usize, serde_json::Value)> = Vec::new();
    {
        let procs = running_repos.read().await;
        let lanes_map = match lane_registry {
            Some(lr) => Some(lr.read().await),
            None => None,
        };
        for (key, p) in procs.iter() {
            let lanes = lanes_map
                .as_ref()
                .and_then(|m| m.get(key))
                .cloned()
                .unwrap_or_default();
            let idx = order
                .iter()
                .position(|n| n == &p.repo_name)
                .unwrap_or(usize::MAX);
            entries.push((
                idx,
                serde_json::json!({
                    "repo_name": p.repo_name,
                    "repo_path": p.repo_path.to_string_lossy(),
                    "port": p.port,
                    "lanes": lanes,
                }),
            ));
        }
    }
    entries.sort_by_key(|(idx, _)| *idx);
    entries.into_iter().map(|(_, v)| v).collect()
}

#[allow(clippy::type_complexity)]
async fn send_lanes_snapshot(
    channel: &UnisonChannel,
    lane_registry: &Arc<RwLock<HashMap<String, Vec<crate::repo::lane::LaneInfo>>>>,
    path_key: &str,
    wiremsg_store: &Option<crate::capability::WiremsgStore>,
    running_repos: &Option<Arc<RwLock<HashMap<String, RunningRepo>>>>,
    vpdb: &Option<crate::db::SharedVpDb>,
) -> Result<(), NetworkError> {
    let mut lanes = lane_registry
        .read()
        .await
        .get(path_key)
        .cloned()
        .unwrap_or_default();
    if let Some(store) = wiremsg_store {
        let repo_name = match running_repos {
            Some(rp) => rp.read().await.get(path_key).map(|p| p.repo_name.clone()),
            None => None,
        }
        .or_else(|| lanes.first().map(|l| l.address.repo.clone()));
        if let Some(repo_name) = repo_name {
            enrich_lanes_flow_state(&mut lanes, store, &repo_name).await;
        }
    }
    // 開発起点は repo 側 `publish_lanes` と同じ解決を通す。片方だけだと経路次第で起点が flicker する。
    let origin = crate::host::ledger::origin_name_for_lanes(vpdb.as_ref(), path_key, &lanes).await;
    let snapshot = crate::protocol::RepoMessage::LanesSnapshot {
        lanes,
        origin: Some(origin),
    };
    let json = serde_json::to_value(&snapshot).unwrap_or_default();
    channel.send_event("snapshot", &json).await
}

async fn enrich_lanes_flow_state(
    lanes: &mut [crate::repo::lane::LaneInfo],
    store: &crate::capability::WiremsgStore,
    repo_name: &str,
) {
    for lane in lanes.iter_mut() {
        if lane.address.is_root() {
            continue;
        }
        let agent_addr = format!("agent@{}/{}", repo_name, lane.address.name);
        let latest = store
            .latest_msg_for_agent(&agent_addr)
            .await
            .unwrap_or_default();
        let needs_user = store
            .pending_needs_user(&agent_addr)
            .await
            .unwrap_or_default();
        let ps_view = lane
            .sub_status
            .as_ref()
            .map(|ps| crate::flow::SubStatusView {
                dirty: ps.dirty_count > 0,
                has_commit: !ps.last_commit.is_empty() && ps.last_commit != "-",
            })
            .unwrap_or_default();
        let latest_view = latest.as_ref().map(wire_msg_view);
        let needs_view = needs_user.as_ref().map(wire_msg_view);
        let fsm = crate::flow::derive_flow_state(
            latest_view.as_ref(),
            ps_view,
            &agent_addr,
            needs_view.as_ref(),
        );
        lane.flow_state = Some(fsm.state);
    }
}

fn wire_msg_view(m: &crate::capability::WireMessage) -> crate::flow::LatestMsgView {
    crate::flow::LatestMsgView {
        from_addr: m.from.clone(),
        body_kind: m
            .body
            .get("kind")
            .and_then(|v| v.as_str())
            .map(String::from),
        created_at_ms: m.created_at as i64,
    }
}

pub(crate) fn collect_wire_repos(payload: &serde_json::Value) -> Vec<String> {
    collect_wire_repos_with_lanes(payload, None)
}

pub(crate) fn collect_wire_repos_with_lanes(
    payload: &serde_json::Value,
    lanes: Option<&[(String, crate::repo::lane::LaneInfo)]>,
) -> Vec<String> {
    let mut repos = std::collections::BTreeSet::new();
    let mut push_addr = |addr: &str| {
        if let Some(handle) = crate::lane::session_registry::SessionHandle::parse(addr) {
            if let Some(ls) = lanes {
                let mut in_mem_repos = std::collections::BTreeSet::new();
                for (_, lane) in ls {
                    let Some(sv) = lane.sessions.as_ref() else {
                        continue;
                    };
                    for s in &sv.sessions {
                        if let Some(sid) = s.id.as_deref()
                            && handle.matches_id_and_agent(
                                &crate::lane::session_registry::SessionId::from(sid),
                                &s.agent,
                            )
                            && !lane.address.repo.is_empty()
                        {
                            in_mem_repos.insert(lane.address.repo.clone());
                        }
                    }
                }
                if in_mem_repos.len() == 1 {
                    repos.extend(in_mem_repos);
                    return;
                }
            }
            if let Ok(resolved) = crate::lane::session_registry::resolve_handle(&handle)
                && !resolved.lane.repo.is_empty()
            {
                repos.insert(resolved.lane.repo);
            }
            return;
        }
        if let Some((_, rest)) = addr.split_once('@') {
            let repo = rest.split('/').next().unwrap_or("");
            if !repo.is_empty() {
                repos.insert(repo.to_string());
            }
        }
    };
    for key in ["from", "agent"] {
        if let Some(a) = payload.get(key).and_then(|v| v.as_str()) {
            push_addr(a);
        }
    }
    if let Some(to) = payload.get("to").and_then(|v| v.as_array()) {
        for a in to.iter().filter_map(|v| v.as_str()) {
            push_addr(a);
        }
    }
    repos.into_iter().collect()
}

pub(crate) async fn notify_lane_change_for_repos(state: &DaemonState, repos: &[String]) {
    let Some(rp) = &state.running_repos else {
        return;
    };
    if repos.is_empty() {
        return;
    }
    let procs = rp.read().await;
    for (path_key, proc) in procs.iter() {
        if repos.iter().any(|p| p == &proc.repo_name) {
            let _ = state.lane_change_tx.send(path_key.clone());
        }
    }
}

async fn canvas_router_for(
    canvas_routers: &crate::repo::topic_router::CanvasRouters,
    control_channels: &ControlChannels,
    path_key: &str,
) -> Arc<crate::repo::topic_router::TopicRouter> {
    let router = crate::repo::topic_router::shared_router(canvas_routers, path_key).await;
    router.init_demand_hooks(|| {
        register_terminal_demand(&router, control_channels.clone(), path_key.to_string());
        register_conversation_demand(&router, control_channels.clone(), path_key.to_string());
    });
    router
}

fn register_terminal_demand(
    router: &Arc<crate::repo::topic_router::TopicRouter>,
    control_channels: ControlChannels,
    path_key: String,
) {
    register_lane_demand(
        router,
        control_channels,
        path_key,
        "repo/terminal/data/+/out",
        "terminal_demand_start",
        "terminal_demand_stop",
    );
}

fn register_conversation_demand(
    router: &Arc<crate::repo::topic_router::TopicRouter>,
    control_channels: ControlChannels,
    path_key: String,
) {
    register_lane_demand(
        router,
        control_channels,
        path_key,
        // 会話の event（`data/.../event`）は sidebar も購読するので、engine を起こす理由に数えない。
        "repo/conversation/view/+/active",
        "conversation_demand_start",
        "conversation_demand_stop",
    );
}

/// cb は sync で呼ばれるため、async な dispatch は `tokio::spawn` に逃がす。
/// cb の増減方向（edge）で分岐せず現在の level を読む。GUI 死亡は QUIC idle timeout（~60s）まで
/// 気づかれず「新購読が先・旧購読の掃除が後」の順序逆転が起きるため。受け手の reconcile は冪等。
fn register_lane_demand(
    router: &Arc<crate::repo::topic_router::TopicRouter>,
    control_channels: ControlChannels,
    path_key: String,
    pattern: &str,
    start_method: &'static str,
    stop_method: &'static str,
) {
    let router_for_level = Arc::downgrade(router);
    router.register_demand(pattern, move |topic, _added| {
        // topic key は LaneAddress の '/' を '~' に encode したもの。
        let Some(lane_key) = topic.split('/').nth(3) else {
            return;
        };
        let lane = lane_key.replace('~', "/");
        // router が既に落ちていれば level を読めないので撃たない。
        let Some(router) = router_for_level.upgrade() else {
            return;
        };
        let method = if router.demand_active(&topic) {
            start_method
        } else {
            stop_method
        };
        let control_channels = control_channels.clone();
        let path_key = path_key.clone();
        tokio::spawn(async move {
            if let Err(err) = control_channels
                .dispatch(&path_key, method, &serde_json::json!({ "lane": lane }))
                .await
            {
                tracing::warn!(
                    "lane demand dispatch 失敗 (key={}, lane={}, {}): {}",
                    path_key,
                    lane,
                    method,
                    err
                );
            }
        });
    });
}

struct SubscribeRequest {
    id: u64,
    path_key: String,
    pattern: Option<String>,
}

impl SubscribeRequest {
    async fn recv(channel: &UnisonChannel) -> Option<Self> {
        loop {
            let msg = channel.recv().await.ok()?;
            if msg.msg_type != MessageType::Request || msg.method != "subscribe" {
                continue;
            }
            let payload = msg.payload_as_value().unwrap_or_default();
            let repo_path = payload["repo_path"].as_str().unwrap_or("");
            return Some(Self {
                id: msg.id,
                path_key: crate::capability::normalize_path_key(std::path::Path::new(repo_path)),
                pattern: payload["pattern"].as_str().map(str::to_string),
            });
        }
    }

    async fn accept(&self, channel: &UnisonChannel) {
        let _ = channel
            .send_response(self.id, "subscribe", &serde_json::json!({"status": "ok"}))
            .await;
    }
}

struct GuiSubscription {
    path_key: String,
    router: Arc<crate::repo::topic_router::TopicRouter>,
    id: u64,
    rx: tokio::sync::mpsc::Receiver<(String, crate::protocol::RepoMessage)>,
}

/// 応答は購読を張り終えてから返す。client は応答を見て別の channel で replay を頼むので、
/// 先に返すと retained でない会話の event が誰にも届かないまま流れ得る。
async fn accept_gui_subscription(
    channel: &UnisonChannel,
    canvas_routers: &crate::repo::topic_router::CanvasRouters,
    control_channels: &ControlChannels,
) -> Option<GuiSubscription> {
    let request = SubscribeRequest::recv(channel).await?;
    let router = canvas_router_for(canvas_routers, control_channels, &request.path_key).await;
    let pattern = request.pattern.as_deref().unwrap_or("repo/board/#");
    let (id, rx) = router.subscribe(pattern).await;
    request.accept(channel).await;
    Some(GuiSubscription {
        path_key: request.path_key,
        router,
        id,
        rx,
    })
}

async fn handle_repo_proxy(channel: &UnisonChannel, control_channels: &ControlChannels) {
    let mut path_key = None;

    loop {
        let msg = match channel.recv().await {
            Ok(m) => m,
            Err(_) => break,
        };
        if msg.msg_type != MessageType::Request {
            continue;
        }
        let id = msg.id;
        let method = msg.method.clone();
        let payload = msg.payload_as_value().unwrap_or_default();

        if path_key.is_none() {
            let repo_path = payload
                .get("repo_path")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if method != "subscribe" && repo_path.is_empty() {
                let _ = send_refusal(
                    channel,
                    id,
                    &method,
                    "repo-proxy: non-empty repo_path required on first request",
                )
                .await;
                break;
            }
            path_key = Some(crate::capability::normalize_path_key(std::path::Path::new(
                repo_path,
            )));
            if method == "subscribe" {
                if channel
                    .send_response(id, &method, &serde_json::json!({"status": "ok"}))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        }

        let result = forward_to_sp_control(
            control_channels,
            path_key.as_deref().unwrap(),
            &method,
            &payload,
        )
        .await;
        if send_result(channel, id, &method, result).await.is_err() {
            break;
        }
    }
}

pub(crate) async fn forward_to_sp_control(
    runtimes: &ControlChannels,
    path_key: &str,
    method: &str,
    payload: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    runtimes.dispatch(path_key, method, payload).await
}

/// `wire/send` の Err は「保存していない」時だけにする。federation の古い相手は断られると relay で
/// 再送するので、保存の後に Err を返す段を足すと二重配送になる。
async fn handle_wire_channel(
    state: &DaemonState,
    method: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    if method == "lane/session-changed" {
        let repo = payload
            .get("repo")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "lane/session-changed: 'repo' (repo 名) required".to_string())?;
        let label = payload
            .get("lane")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "lane/session-changed: 'lane' (lane label) required".to_string())?;
        let lr = state
            .lane_registry
            .as_ref()
            .ok_or_else(|| "lane registry not initialized".to_string())?;
        let path_key = {
            let registry = lr.read().await;
            registry
                .iter()
                .find(|(_k, lanes)| lanes.iter().any(|l| l.address.repo == repo))
                .map(|(k, _)| k.clone())
        }
        .ok_or_else(|| format!("lane/session-changed: repo '{repo}' の repo が registry に無い"))?;
        // spawn 済み agent の env は旧予約名のままのことがあるので現予約名へ寄せる。
        let label = if vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&label) {
            vp_paths::ROOT_LANE_NAME
        } else {
            label
        };
        let display = crate::repo::lane::LaneAddress::new(repo, label).canonical();
        // 会話報告の field が無い hook は変化通知のみとして扱われる（新旧 binary 混在に安全）。
        // daemon は routing のみで、欠けた値を補完しない。
        let fwd = forward_conversation_report(&display, &payload);
        return forward_to_sp_control(
            &state.control_channels,
            &path_key,
            "lane_session_changed",
            &fwd,
        )
        .await;
    }
    if method == "lane/title-tick" {
        // TUI / wire で進む session の「1 ターン進んだ」合図（Claude の UserPromptSubmit hook）。
        // 命名は repo 側で非同期に走るので、ここは routing だけ（失敗しても hook は止めない）。
        let repo = payload
            .get("repo")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "lane/title-tick: 'repo' (repo 名) required".to_string())?;
        let label = payload
            .get("lane")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "lane/title-tick: 'lane' (lane label) required".to_string())?;
        let lr = state
            .lane_registry
            .as_ref()
            .ok_or_else(|| "lane registry not initialized".to_string())?;
        let path_key = {
            let registry = lr.read().await;
            registry
                .iter()
                .find(|(_k, lanes)| lanes.iter().any(|l| l.address.repo == repo))
                .map(|(k, _)| k.clone())
        }
        .ok_or_else(|| format!("lane/title-tick: repo '{repo}' の repo が registry に無い"))?;
        let label = if vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&label) {
            vp_paths::ROOT_LANE_NAME
        } else {
            label
        };
        let mut fwd = serde_json::json!({
            "lane": crate::repo::lane::LaneAddress::new(repo, label).canonical(),
        });
        for key in ["session", "session_id"] {
            if let Some(v) = payload.get(key).filter(|v| !v.is_null()) {
                fwd[key] = v.clone();
            }
        }
        return forward_to_sp_control(
            &state.control_channels,
            &path_key,
            "session_title_tick",
            &fwd,
        )
        .await;
    }
    if let Some(sub) = method.strip_prefix("wire/") {
        if sub == "federate"
            && payload
                .get("node")
                .and_then(|v| v.as_str())
                .is_none_or(str::is_empty)
        {
            return Err("wire/federate: 'node' (宛先 daemon handle) required".into());
        }
        if sub == "discover-lanes" {
            let daemon = payload
                .get("node")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "wire/discover-lanes: 'daemon' (宛先 daemon handle) required".to_string()
                })?
                .to_string();
            let hub_addr = crate::daemon::hub_client::hub_addr().ok_or_else(|| {
                "wire/discover-lanes: hub addr 未設定（env CHRONISTA_HUB_ADDR / config.kdl hub-addr）— federation 無効"
                    .to_string()
            })?;
            let lanes = crate::daemon::hub_client::federate_discover_lanes(&hub_addr, &daemon)
                .await
                .map_err(|e| e.to_string())?;
            return Ok(serde_json::json!({ "status": "ok", "node": daemon, "lanes": lanes }));
        }
        let store = state.wiremsg_store.as_ref().ok_or_else(|| {
            "wire store not initialized (daemon DB 接続失敗 or repo mode)".to_string()
        })?;
        let notifier = state
            .wire_notifier
            .as_ref()
            .ok_or_else(|| "wire notifier not initialized".to_string())?;
        let delivery = state
            .delivery_notify
            .as_ref()
            .ok_or_else(|| "wire delivery_notify not initialized".to_string())?;
        let lanes_snapshot: Option<Vec<(String, crate::repo::lane::LaneInfo)>> =
            match state.lane_registry.as_ref() {
                Some(reg) => Some(
                    reg.read()
                        .await
                        .iter()
                        .flat_map(|(k, v)| v.iter().map(move |l| (k.clone(), l.clone())))
                        .collect(),
                ),
                None => None,
            };
        let wire_repos = if matches!(sub, "send" | "federate" | "ack") {
            collect_wire_repos_with_lanes(&payload, lanes_snapshot.as_deref())
        } else {
            Vec::new()
        };
        let result = if matches!(sub, "send" | "federate") {
            let hub_addr = crate::daemon::hub_client::hub_addr();
            crate::daemon::federation_wire::send(
                store,
                notifier,
                delivery,
                lanes_snapshot.as_deref(),
                payload,
                &crate::daemon::hub_client::resolve_handle(None),
                hub_addr
                    .as_deref()
                    .map(|addr| crate::daemon::hub_relay::HubRoute::shared(addr, &state.hub_relay)),
            )
            .await
        } else {
            crate::daemon::wire_ops::dispatch_wire_with_lanes(
                store,
                notifier,
                delivery,
                lanes_snapshot.as_deref(),
                sub,
                payload,
            )
            .await
        };
        if result.is_ok() {
            notify_lane_change_for_repos(state, &wire_repos).await;
        }
        result
    } else if let Some(sub) = method.strip_prefix("delegation/") {
        let store = state.delegation_store.as_ref().ok_or_else(|| {
            "delegation store not initialized (daemon DB 接続失敗 or repo mode)".to_string()
        })?;
        crate::daemon::delegation_ops::dispatch_delegation(store, sub, payload).await
    } else {
        Err(format!("不明な wire channel method: {method}"))
    }
}

fn forward_conversation_report(lane: &str, payload: &serde_json::Value) -> serde_json::Value {
    let mut fwd = serde_json::json!({ "lane": lane });
    // 不正な field も保持する。欠落に変えると受信側の Claude/root 互換に化ける。
    for key in ["session_id", "event", "session", "engine"] {
        if let Some(value) = payload.get(key) {
            fwd[key] = value.clone();
        }
    }
    fwd
}

/// repo を 1 つも起動する前に呼び手のタスク上で済ませる。`autostart_enabled_repos` と並走すると、
/// 先に起動した repo が新名で空の state を書き、migration が旧名を置き去りにして会話 id が失われる。
pub fn prepare_state_dir_on_boot() {
    let reclaimed = crate::db::reclaim_legacy_repo_dbs();
    if reclaimed > 0 {
        tracing::info!("旧 repo DB を回収: {reclaimed} dir（doc 44 §5.2 で破棄と確認済み）");
    }

    // lane spawn より前に済ませる。先に boot すると新名で空の state ができ、旧名の id が取り残される。
    let renamed = vp_paths::migrate_root_lane_state_files(&crate::config::vp_state_dir());
    if renamed > 0 {
        tracing::info!(
            "予約 lane 名 migration: state file {renamed} 件を {} へ改名",
            vp_paths::ROOT_LANE_NAME
        );
    }
}

/// credential なしの面なので loopback にだけ bind する（LAN からは `remote` の認証必須 listener へ）。
/// `[::1]` は CLI / vp-app / watchdog の接続先なので必須、`127.0.0.1` は IPv4 で繋ぐ client 用。
async fn bind_loopback_quic(
    server: &Arc<ProtocolServer>,
    port: u16,
) -> anyhow::Result<(QuicServer, Option<QuicServer>)> {
    let build = || {
        QuicServer::builder(server.clone())
            .cert_source(CertSource::dev_localhost())
            .build()
    };
    let mut v6 = build();
    v6.bind(&format!("[::1]:{port}")).await?;
    let port = v6.local_addr().map_or(port, |addr| addr.port());
    let mut v4 = build();
    let v4 = match v4.bind(&format!("127.0.0.1:{port}")).await {
        Ok(()) => Some(v4),
        Err(e) => {
            tracing::warn!("127.0.0.1:{port} の QUIC bind 失敗（[::1] のみで継続）: {e}");
            None
        }
    };
    Ok((v6, v4))
}

/// ⚠️ disk state の整え（[`prepare_state_dir_on_boot`]）はここでは**やらない** — 呼び手が
/// 本関数を `tokio::spawn` するため、repo 起動と並走して race になる。
pub async fn start_daemon_server(state: Arc<DaemonState>, port: u16) {
    let server =
        ProtocolServer::with_identity("vp-daemon", env!("CARGO_PKG_VERSION"), "vantage-point");

    // discovery 有効化の失敗は致命ではない（既存 channel は無影響）ので log で握る。
    if let Err(e) = server
        .enable_discovery(include_str!("../../schema/vp-daemon.kdl"))
        .await
    {
        tracing::error!(
            "vp-daemon discovery の有効化に失敗（KDL parse エラー等、schema/vp-daemon.kdl を確認）: {e}"
        );
    }

    {
        let event_log = state.event_log.clone();
        let mut rx = state.process_lifecycle_tx.subscribe();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(ProcessLifecycleEvent::Add {
                        repo_path,
                        repo_name,
                        port,
                        pid,
                    }) => {
                        event_log
                            .emit(
                                "process.up",
                                Some(repo_name),
                                serde_json::json!({ "path": repo_path, "port": port, "pid": pid }),
                            )
                            .await;
                    }
                    Ok(ProcessLifecycleEvent::Remove { repo_path }) => {
                        event_log
                            .emit(
                                "process.down",
                                None,
                                serde_json::json!({ "path": repo_path }),
                            )
                            .await;
                    }
                    Ok(ProcessLifecycleEvent::ReposChanged) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    register_daemon_channels(&server, &state).await;

    // listen は内部で cert なし固定の QuicServer::new() を使うので、CertSource 明示には builder が要る。
    let (v6, v4) = match bind_loopback_quic(&Arc::new(server), port).await {
        Ok(bound) => bound,
        Err(e) => {
            tracing::error!("Daemon Unison サーバー bind 失敗: {}", e);
            return;
        }
    };
    tracing::info!(
        "Daemon Unison QUIC listening on {:?} / {:?}",
        v6.local_addr(),
        v4.as_ref().and_then(|q| q.local_addr())
    );
    // quic.start() は永久 block するため watchdog は別 task で並走させる。
    tokio::spawn(quic_liveness_watchdog(port));
    tokio::spawn(crate::conversation::vpcode_catalog::refresh_loop());
    tokio::spawn(crate::daemon::scratch_gc::run_loop());
    let serve = async |quic: &QuicServer| {
        if let Err(e) = quic.start().await {
            tracing::error!("Daemon Unison サーバーエラー: {}", e);
        }
    };
    // 同じ task で回す（呼び出し側の abort で両方止まる）。
    tokio::join!(serve(&v6), async {
        if let Some(v4) = &v4 {
            serve(v4).await;
        }
    });
}

pub(crate) async fn register_usage_channel(
    server: &ProtocolServer,
    usage: Arc<crate::usage::UsageService>,
) {
    server
        .register_channel("daemon-usage", move |_ctx, stream| {
            let usage = usage.clone();
            async move {
                handle_usage_channel(Arc::new(UnisonChannel::new(stream)), usage).await;
                Ok(())
            }
        })
        .await;
}

async fn handle_usage_channel(channel: Arc<UnisonChannel>, usage: Arc<crate::usage::UsageService>) {
    let mut rx = usage.subscribe();
    let first = serde_json::to_value(&*rx.borrow_and_update()).unwrap_or_default();
    if channel.send_event("snapshot", &first).await.is_err() {
        return;
    }
    // 下りは別 task（recv と send を 1 本の select に混ぜない）。
    let push_channel = channel.clone();
    let pusher = tokio::spawn(async move {
        while rx.changed().await.is_ok() {
            let snapshot = serde_json::to_value(&*rx.borrow_and_update()).unwrap_or_default();
            if push_channel
                .send_event("snapshot", &snapshot)
                .await
                .is_err()
            {
                break;
            }
        }
    });
    while let Ok(msg) = channel.recv().await {
        if msg.msg_type == MessageType::Event && msg.method == "refresh" {
            let usage = usage.clone();
            tokio::spawn(async move { usage.refresh(crate::usage::Trigger::Manual).await });
        }
    }
    pusher.abort();
}

pub(crate) async fn register_daemon_channels(server: &ProtocolServer, state: &Arc<DaemonState>) {
    if let Some(ref running_repos) = state.running_repos {
        let running_processes_snapshot = running_repos.clone();
        let process_lifecycle_tx_for_channel = state.process_lifecycle_tx.clone();
        let lane_registry_for_channel = state.lane_registry.clone();
        let daemon_cap_for_channel = state.daemon_cap.clone();
        server
            .register_channel("daemon-repo", {
                move |_ctx, stream| {
                    let running_repos = running_processes_snapshot.clone();
                    let process_lifecycle_tx = process_lifecycle_tx_for_channel.clone();
                    let lane_registry = lane_registry_for_channel.clone();
                    let daemon_cap = daemon_cap_for_channel.clone();
                    async move {
                        let channel = UnisonChannel::new(stream);
                        loop {
                            let msg = match channel.recv().await {
                                Ok(msg) => msg,
                                Err(_) => break,
                            };

                            if msg.msg_type != MessageType::Request {
                                continue;
                            }

                            let method = msg.method.clone();
                            let request_id = msg.id;

                            match method.as_str() {
                                "list" => {
                                    let snapshot: Vec<ProcessSnapshot> = running_repos
                                        .read()
                                        .await
                                        .values()
                                        .map(|p| ProcessSnapshot {
                                            repo_path: p
                                                .repo_path
                                                .to_string_lossy()
                                                .to_string(),
                                            repo_name: p.repo_name.clone(),
                                            port: p.port,
                                            pid: p.pid,
                                        })
                                        .collect();
                                    if channel
                                        .send_response(
                                            request_id,
                                            "list",
                                            &serde_json::json!({"processes": snapshot}),
                                        )
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                "list_all_lanes" => {
                                    let repos =
                                        build_node_lanes(&running_repos, &lane_registry, &daemon_cap)
                                            .await;
                                    if channel
                                        .send_response(
                                            request_id,
                                            "list_all_lanes",
                                            &serde_json::json!({"repos": repos}),
                                        )
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                "subscribe" => {
                                    if channel
                                        .send_response(
                                            request_id,
                                            "subscribe",
                                            &serde_json::json!({"status": "ok"}),
                                        )
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                    let mut rx = process_lifecycle_tx.subscribe();
                                    loop {
                                        match rx.recv().await {
                                            Ok(event) => {
                                                let payload = match serde_json::to_value(&event) {
                                                    Ok(v) => v,
                                                    Err(e) => {
                                                        tracing::warn!(
                                                            "daemon-repo event serialize 失敗: {}",
                                                            e
                                                        );
                                                        continue;
                                                    }
                                                };
                                                if channel
                                                    .send_event("event", &payload)
                                                    .await
                                                    .is_err()
                                                {
                                                    break;
                                                }
                                            }
                                            Err(
                                                tokio::sync::broadcast::error::RecvError::Lagged(n),
                                            ) => {
                                                tracing::warn!(
                                                    "daemon-repo subscribe lagged: {} events dropped",
                                                    n
                                                );
                                                // 落とした中に ReposChanged が含まれうるので、取り直しを促す 1 発を送る。
                                                let resync = serde_json::to_value(
                                                    ProcessLifecycleEvent::ReposChanged,
                                                )
                                                .unwrap_or(serde_json::Value::Null);
                                                if channel.send_event("event", &resync).await.is_err() {
                                                    break;
                                                }
                                            }
                                            Err(
                                                tokio::sync::broadcast::error::RecvError::Closed,
                                            ) => break,
                                        }
                                    }
                                    break;
                                }
                                _ => {
                                    let _ = send_refusal(
                                        &channel,
                                        request_id,
                                        &method,
                                        &format!("不明なメソッド: daemon-repo.{}", method),
                                    )
                                    .await;
                                }
                            }
                        }
                        Ok(())
                    }
                }
            })
            .await;
    }

    if let Some(ref lane_registry) = state.lane_registry {
        let lane_registry = lane_registry.clone();
        let lane_change_tx = state.lane_change_tx.clone();
        let wiremsg_store = state.wiremsg_store.clone();
        let running_repos = state.running_repos.clone();
        let vpdb = state.vpdb.clone();
        server
            .register_channel("lanes", {
                move |_ctx, stream| {
                    let lane_registry = lane_registry.clone();
                    let lane_change_tx = lane_change_tx.clone();
                    let wiremsg_store = wiremsg_store.clone();
                    let running_repos = running_repos.clone();
                    let vpdb = vpdb.clone();
                    async move {
                        let channel = UnisonChannel::new(stream);

                        let Some(request) = SubscribeRequest::recv(&channel).await else {
                            return Ok(());
                        };
                        request.accept(&channel).await;
                        let path_key = request.path_key;

                        // 購読を初期 snapshot の前に張り、間の diff を取りこぼさない（snapshot は全置換なので重複は冪等）。
                        let mut rx = lane_change_tx.subscribe();

                        if send_lanes_snapshot(&channel, &lane_registry, &path_key, &wiremsg_store, &running_repos, &vpdb)
                            .await
                            .is_err()
                        {
                            return Ok(());
                        }

                        loop {
                            match rx.recv().await {
                                Ok(changed_key) => {
                                    if changed_key != path_key {
                                        continue;
                                    }
                                    if send_lanes_snapshot(&channel, &lane_registry, &path_key, &wiremsg_store, &running_repos, &vpdb)
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                                    // lag 後は最新 snapshot を送って resync (全置換なので diff 欠落を吸収)。
                                    tracing::warn!(
                                        "lanes channel subscribe lagged: {} events dropped (resync)",
                                        n
                                    );
                                    if send_lanes_snapshot(&channel, &lane_registry, &path_key, &wiremsg_store, &running_repos, &vpdb)
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            }
                        }
                        Ok(())
                    }
                }
            })
            .await;
    }

    {
        let canvas_routers = state.canvas_routers.clone();
        let control_channels = state.control_channels.clone();
        server
            .register_channel("gui", {
                move |_ctx, stream| {
                    let canvas_routers = canvas_routers.clone();
                    let control_channels = control_channels.clone();
                    async move {
                        // recv と send_event を同一 task の select! で混ぜると cancel-safety が怪しいので、
                        // 下り push を別 task に分け、main task は上り request 専従にする。
                        let channel = Arc::new(UnisonChannel::new(stream));
                        let Some(GuiSubscription {
                            path_key,
                            router,
                            id: sub_id,
                            mut rx,
                        }) = accept_gui_subscription(&channel, &canvas_routers, &control_channels)
                            .await
                        else {
                            return Ok(());
                        };

                        let push_channel = channel.clone();
                        let pusher = tokio::spawn(async move {
                            while let Some((_topic, msg)) = rx.recv().await {
                                let json = serde_json::to_value(&msg).unwrap_or_default();
                                if push_channel.send_event("pane", &json).await.is_err() {
                                    break;
                                }
                            }
                        });

                        loop {
                            let msg = match channel.recv().await {
                                Ok(m) => m,
                                Err(_) => break,
                            };
                            if msg.msg_type != MessageType::Request {
                                continue;
                            }
                            let id = msg.id;
                            let method = msg.method.clone();
                            let payload = msg.payload_as_value().unwrap_or_default();
                            // channel を閉じずに購読だけ降りる。conversation は lane ごとに channel を張り直さない経路があり、
                            // これが無いと demand が接続断まで下がらない。
                            if method == "unsubscribe" {
                                router.unsubscribe(sub_id).await;
                                let _ = channel
                                    .send_response(
                                        id,
                                        &method,
                                        &serde_json::json!({"status": "ok"}),
                                    )
                                    .await;
                                break;
                            }
                            let result = forward_to_sp_control(
                                &control_channels,
                                &path_key,
                                &method,
                                &payload,
                            )
                            .await;
                            if send_result(&channel, id, &method, result).await.is_err() {
                                break;
                            }
                        }

                        pusher.abort();
                        router.unsubscribe(sub_id).await;
                        Ok(())
                    }
                }
            })
            .await;
    }

    {
        let control_channels = state.control_channels.clone();
        server
            .register_channel("repo-proxy", {
                move |_ctx, stream| {
                    let control_channels = control_channels.clone();
                    async move {
                        let channel = UnisonChannel::new(stream);
                        handle_repo_proxy(&channel, &control_channels).await;
                        Ok(())
                    }
                }
            })
            .await;
    }

    if let Some(ref devices_event_bus) = state.devices_event_bus {
        let devices_event_bus = devices_event_bus.clone();
        #[cfg(feature = "midi")]
        let devices = state.devices.clone();
        server
            .register_channel("daemon-device", {
                move |_ctx, stream| {
                    let event_bus = devices_event_bus.clone();
                    #[cfg(feature = "midi")]
                    let devices = devices.clone();
                    async move {
                        let channel = std::sync::Arc::new(UnisonChannel::new(stream));
                        // subscriber id は接続ごとにユニーク化する（複数 vp-app の同時購読でメタデータが last-write-wins で衝突しない）。
                        let sub_id = format!("daemon-device-bridge-{}", uuid::Uuid::new_v4());
                        let sub = event_bus.subscribe(&sub_id, "devices.*").await;
                        let mut filtered =
                            crate::capability::eventbus::FilteredSubscription::new(sub);

                        // subscribe の後に snapshot を送るので delta の取りこぼしは無い（重複は受け手が冪等に吸収）。
                        // registry lock は collect で解放してから送る（send を跨いで保持しない）。
                        #[cfg(feature = "midi")]
                        if let Some(devices) = devices.as_ref() {
                            let devices_arc = {
                                let b = devices.read().await;
                                std::sync::Arc::clone(b.devices())
                            };
                            let entries: Vec<(String, bool, bool)> = {
                                let devs = devices_arc.read().await;
                                devs.values()
                                    .map(|d| (d.port_name.clone(), d.has_input, d.has_output))
                                    .collect()
                            };
                            // hold 状態は snapshot にも載せる。delta だけだと GUI 再接続の窓で抜け、誤認が次の変化まで残る。
                            let mut snapshot: Vec<serde_json::Value> = Vec::new();
                            for (port_name, has_input, has_output) in entries {
                                let (held, reason) =
                                    devices.read().await.hold_state(&port_name).await;
                                snapshot.push(serde_json::json!({
                                    "kind": "device_connected",
                                    "port_name": port_name,
                                    "has_input": has_input,
                                    "has_output": has_output,
                                    "held": held,
                                    "hold_reason": reason,
                                }));
                            }
                            // `devices.gears` は変化時にしか出ないので、接続時に 1 回送らないと badge が出ない。
                            let gears = devices.read().await.gears().to_vec();
                            snapshot.push(serde_json::json!({ "kind": "gears", "gears": gears }));
                            for payload in snapshot {
                                if channel.send_event("event", &payload).await.is_err() {
                                    return Ok(());
                                }
                            }
                        }
                        // TODO: FilteredSubscription は lag を silent skip する（lag 警告が出ない）。
                        let push_channel = channel.clone();
                        let pusher = tokio::spawn(async move {
                            while let Some(cap_event) = filtered.recv().await {
                                let Some(device_event) =
                                    crate::daemon::protocol::DeviceEvent::from_capability_event(
                                        &cap_event.event_type,
                                        &cap_event.payload,
                                    )
                                else {
                                    continue;
                                };
                                let payload = match serde_json::to_value(&device_event) {
                                    Ok(v) => v,
                                    Err(e) => {
                                        tracing::warn!("DeviceEvent serialize 失敗: {}", e);
                                        continue;
                                    }
                                };
                                if push_channel.send_event("event", &payload).await.is_err() {
                                    break;
                                }
                            }
                        });

                        loop {
                            let msg = match channel.recv().await {
                                Ok(m) => m,
                                Err(_) => break,
                            };
                            if msg.msg_type != MessageType::Event || msg.method != "feedback" {
                                continue;
                            }
                            #[cfg(feature = "midi")]
                            if let Some(devices) = devices.as_ref() {
                                let Ok(value) = msg.payload_as_value() else {
                                    continue;
                                };
                                match serde_json::from_value::<
                                    crate::daemon::protocol::FleetFeedback,
                                >(value)
                                {
                                    Ok(fb) => devices.read().await.apply_feedback(&fb).await,
                                    Err(e) => {
                                        tracing::warn!("fleet feedback decode 失敗: {}", e);
                                    }
                                }
                            }
                        }
                        pusher.abort();
                        Ok(())
                    }
                }
            })
            .await;
    }

    register_usage_channel(server, state.usage.clone()).await;

    if let Some(ref running_repos) = state.running_repos {
        let running_repos = running_repos.clone();
        server
            .register_channel("registry", {
                move |_ctx, stream| {
                    let running_repos = running_repos.clone();
                    async move {
                        let channel = UnisonChannel::new(stream);

                        loop {
                            let msg = match channel.recv().await {
                                Ok(msg) => msg,
                                Err(_) => break,
                            };

                            if msg.msg_type != MessageType::Request {
                                continue;
                            }

                            let method = msg.method.clone();
                            let request_id = msg.id;

                            match method.as_str() {
                                "list" => {
                                    let list = registry_process_snapshot(&running_repos).await;
                                    if channel
                                        .send_response(
                                            request_id,
                                            "list",
                                            &serde_json::json!({"processes": list}),
                                        )
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                _ => {
                                    let _ = send_refusal(
                                        &channel,
                                        request_id,
                                        &method,
                                        &format!("不明なメソッド: registry.{}", method),
                                    )
                                    .await;
                                }
                            }
                        }

                        Ok(())
                    }
                }
            })
            .await;
    }

    {
        let event_log = state.event_log.clone();
        server
            .register_channel("events", {
                move |_ctx, stream| {
                    let event_log = event_log.clone();
                    async move {
                        let channel = UnisonChannel::new(stream);
                        loop {
                            let msg = match channel.recv().await {
                                Ok(msg) => msg,
                                Err(_) => break,
                            };
                            if msg.msg_type != MessageType::Request {
                                continue;
                            }
                            let payload = msg.payload_as_value().unwrap_or_default();
                            let request_id = msg.id;
                            match msg.method.as_str() {
                                "emit" => {
                                    let kind = payload["kind"].as_str().unwrap_or("").to_string();
                                    let source = payload["source"].as_str().map(|s| s.to_string());
                                    let data = payload
                                        .get("data")
                                        .cloned()
                                        .unwrap_or(serde_json::Value::Null);
                                    if kind.is_empty() {
                                        let _ = send_refusal(
                                            &channel,
                                            request_id,
                                            "emit",
                                            "kind は必須",
                                        )
                                        .await;
                                        continue;
                                    }
                                    let seq = event_log.emit(kind, source, data).await;
                                    if channel
                                        .send_response(
                                            request_id,
                                            "emit",
                                            &serde_json::json!({ "seq": seq }),
                                        )
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                "query" => {
                                    let since = payload["since"].as_u64().unwrap_or(0);
                                    let limit = payload["limit"].as_u64().unwrap_or(0) as usize;
                                    let events = event_log.query(since, limit).await;
                                    if channel
                                        .send_response(
                                            request_id,
                                            "query",
                                            &serde_json::json!({ "events": events }),
                                        )
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                other => {
                                    let _ = send_refusal(
                                        &channel,
                                        request_id,
                                        other,
                                        &format!("不明なメソッド: events.{}", other),
                                    )
                                    .await;
                                }
                            }
                        }
                        Ok(())
                    }
                }
            })
            .await;
    }

    if let Some(ref daemon_cap) = state.daemon_cap {
        let daemon_cap = daemon_cap.clone();
        let creo_actions = state.creo_actions.clone();
        #[cfg(feature = "midi")]
        let machine_devices: MidiDevices = state.devices.clone();
        #[cfg(not(feature = "midi"))]
        let machine_devices: MidiDevices = None;
        let link = state.link.clone();
        let health_state = Arc::clone(state);
        server
            .register_channel("daemon-control", {
                move |_ctx, stream| {
                    let health_state = health_state.clone();
                    let daemon_cap = daemon_cap.clone();
                    let creo_actions = creo_actions.clone();
                    let machine_devices = machine_devices.clone();
                    let link = link.clone();
                    async move {
                        let channel = UnisonChannel::new(stream);
                        loop {
                            let msg = match channel.recv().await {
                                Ok(msg) => msg,
                                Err(_) => break,
                            };
                            if msg.msg_type != MessageType::Request {
                                continue;
                            }
                            let payload = msg.payload_as_value().unwrap_or_default();
                            let method = msg.method.clone();
                            let request_id = msg.id;
                            let result = handle_daemon_control(
                                &health_state,
                                &daemon_cap,
                                &creo_actions,
                                &machine_devices,
                                &method,
                                payload,
                            )
                            .await;
                            // Editor Link の Controller が見る `activeLane` は記録 active lane から引くので送り直させる
                            // （`lane_change_tx` は vp-app の lanes 購読にも届くので、ここでは鳴らさない）
                            if method == "lanes/set_active" && result.is_ok() {
                                link.notify_external_change();
                            }
                            if send_result(&channel, request_id, &method, result)
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(())
                    }
                }
            })
            .await;
    }

    server
        .register_channel("wire", {
            let state = state.clone();
            move |_ctx, stream| {
                let state = state.clone();
                async move {
                    // 直列だと wire/recv long-poll（≤25s）の間に同一 channel の後続 request を塞ぐので request ごとに spawn する。
                    // 応答は message id で対応付き、送信は UnisonStream 内部の Mutex で frame 単位に直列化される。
                    let channel = Arc::new(UnisonChannel::new(stream));
                    loop {
                        let msg = match channel.recv().await {
                            Ok(msg) => msg,
                            Err(_) => break,
                        };
                        if msg.msg_type != MessageType::Request {
                            continue;
                        }
                        let payload = msg.payload_as_value().unwrap_or_default();
                        let method = msg.method.clone();
                        let request_id = msg.id;
                        let state = state.clone();
                        let channel = Arc::clone(&channel);
                        tokio::spawn(async move {
                            // federation の古い相手は Error frame でも relay に回すが、断る wire/send は何も保存していない。
                            let result = handle_wire_channel(&state, &method, payload).await;
                            // 送信失敗 = 接続断。loop 側の recv Err で channel ごと終了するので無視してよい。
                            let _ = send_result(&channel, request_id, &method, result).await;
                        });
                    }
                    Ok(())
                }
            }
        })
        .await;

    server
        .register_channel("link", {
            let state = state.clone();
            move |_ctx, stream| {
                let state = state.clone();
                async move {
                    let channel = UnisonChannel::new(stream);
                    loop {
                        let msg = match channel.recv().await {
                            Ok(msg) => msg,
                            Err(_) => break,
                        };
                        if msg.msg_type != MessageType::Request {
                            continue;
                        }
                        let payload = msg.payload_as_value().unwrap_or_default();
                        let method = msg.method.clone();
                        let request_id = msg.id;
                        let result =
                            crate::daemon::link::handle_link_channel(&state.link, &method, payload)
                                .await;
                        if send_result(&channel, request_id, &method, result)
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Ok(())
                }
            }
        })
        .await;
}

/// HTTP 面は生きたまま QUIC accept だけが wedge する故障は `quic.start()` の中で起き Err で拾えない。
/// self-connect が `MAX_FAILURES` 回連続で失敗したら exit し、supervisor の再起動に任せる。
async fn quic_liveness_watchdog(port: u16) {
    if std::env::var_os("VP_DISABLE_QUIC_WATCHDOG").is_some() {
        tracing::info!(
            "QUIC liveness watchdog は VP_DISABLE_QUIC_WATCHDOG により無効化されています"
        );
        return;
    }
    const STARTUP_GRACE: Duration = Duration::from_secs(30);
    const PROBE_INTERVAL: Duration = Duration::from_secs(30);
    const MAX_FAILURES: u32 = 3;

    tokio::time::sleep(STARTUP_GRACE).await;
    let addr = format!("[::1]:{port}");
    tracing::info!(
        "QUIC liveness watchdog 起動 (probe 先={addr}、 間隔={}s)",
        PROBE_INTERVAL.as_secs()
    );
    let mut consecutive: u32 = 0;
    loop {
        tokio::time::sleep(PROBE_INTERVAL).await;
        // probe_quic_once は内部 timeout で自己完結する（disconnect まで到達させる）ので外側 timeout を重ねない。
        match probe_quic_once(&addr).await {
            Ok(()) => {
                if consecutive > 0 {
                    tracing::info!("QUIC liveness probe 回復 ({} 回連続失敗の後)", consecutive);
                }
                consecutive = 0;
            }
            Err(e) => {
                consecutive += 1;
                tracing::warn!("QUIC liveness probe 失敗 ({consecutive}/{MAX_FAILURES}): {e}");
            }
        }
        if consecutive >= MAX_FAILURES {
            tracing::error!(
                "QUIC 面の wedge を検知 ({MAX_FAILURES} 回連続 probe 失敗)。 self-heal: supervisor \
                 による fresh 再起動のため exit します (mem_1CcvYA5TRF4EcFafbyKqPg)"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
            std::process::exit(70);
        }
    }
}

/// QUIC(UDP) は dead port への connect が RST 無しで handshake timeout までハングする。timeout は内部に
/// 持ち、ハング時も必ず `disconnect()` に到達させて UDP socket leak を防ぐ（drop 任せでは残る）。
async fn probe_quic_once(addr: &str) -> Result<(), String> {
    const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
    const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(3);

    // QUIC(rustls) は CryptoProvider install が前提（install 済みなら no-op）。
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let transport = unison::network::quic::QuicClient::builder()
        .trust_anchors(unison::network::TrustAnchors::SkipVerification)
        .build()
        .map_err(|e| format!("probe client build 失敗: {e}"))?;
    let client = unison::ProtocolClient::new(transport);
    let inner = async {
        client
            .connect(addr)
            .await
            .map_err(|e| format!("connect 失敗: {e}"))?;
        client
            .open_channel("registry")
            .await
            .map_err(|e| format!("open_channel 失敗: {e}"))?;
        Ok::<(), String>(())
    };
    let result = match tokio::time::timeout(PROBE_TIMEOUT, inner).await {
        Ok(r) => r,
        Err(_) => Err(format!(
            "probe timeout ({}s 無応答)",
            PROBE_TIMEOUT.as_secs()
        )),
    };
    // 成否に関わらず接続を解放 (UDP socket leak 防止)。 disconnect 自体のハングにも上限。
    let _ = tokio::time::timeout(DISCONNECT_TIMEOUT, client.disconnect()).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_console_report_forwarding_preserves_identity() {
        for engine in [
            serde_json::json!("codex"),
            serde_json::json!(7),
            serde_json::Value::Null,
        ] {
            for session in [serde_json::json!(2), serde_json::json!("invalid")] {
                let original = serde_json::json!({"repo":"vp", "lane":"lead", "session_id":"thread-id", "event":"issued", "engine":engine, "session":session});
                let fwd = forward_conversation_report("vp/root", &original);
                assert_eq!(fwd["lane"], "vp/root");
                for key in ["engine", "session", "session_id", "event"] {
                    assert_eq!(
                        fwd.get(key),
                        original.get(key),
                        "relay must preserve {key}, including malformed input for the receiver to reject"
                    );
                }
            }
        }
    }
    use std::sync::Arc;

    #[cfg(feature = "midi")]
    #[tokio::test]
    async fn midi_use_reports_disconnected_and_rejects_unconfirmed_device_changes() {
        let cap = Arc::new(RwLock::new(crate::capability::RepoManagerCapability::new()));
        let registry = Arc::new(RwLock::new(crate::devices::DeviceRegistry::new(Arc::new(
            crate::capability::eventbus::EventBus::new(),
        ))));
        let devices = Some(Arc::clone(&registry));
        let actions = crate::creo::client::CreoActionsCache::new();
        let status = handle_daemon_control(
            &DaemonState::new(),
            &cap,
            &actions,
            &devices,
            "devices/midi-use",
            serde_json::json!({}),
        )
        .await
        .unwrap();
        assert_eq!(status["connected"], false);
        assert!(status["snapshot"].is_null());
        let invalid = handle_daemon_control(
            &DaemonState::new(),
            &cap,
            &actions,
            &devices,
            "devices/midi-use",
            serde_json::json!({"set":{"gear_id":"roto","enabled":true}}),
        )
        .await;
        assert!(invalid.unwrap_err().contains("expected_revision"));
        let disconnected = handle_daemon_control(&DaemonState::new(), &cap, &actions, &devices, "devices/midi-use", serde_json::json!({"set":{"gear_id":"roto","enabled":true,"expected_revision":3,"takeover":true}})).await;
        assert!(disconnected.is_err());
        assert!(registry.read().await.midi_snapshot.is_none());
    }

    fn new_daemon_cap() -> Arc<RwLock<crate::capability::RepoManagerCapability>> {
        Arc::new(RwLock::new(crate::capability::RepoManagerCapability::new()))
    }

    async fn control(
        cap: &Arc<RwLock<crate::capability::RepoManagerCapability>>,
        method: &str,
        payload: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        handle_daemon_control(
            &DaemonState::new(),
            cap,
            &crate::creo::client::CreoActionsCache::new(),
            &None,
            method,
            payload,
        )
        .await
    }

    /// loopback TCP が横取りされても QUIC で HTTP `/api/health` と同じ形が読めること（vp-app のフォールバック口）。
    #[tokio::test]
    async fn daemon_control_health_returns_same_shape_as_http_health() {
        let cap = new_daemon_cap();
        let resp = control(&cap, "health", serde_json::json!({}))
            .await
            .expect("health arm が無いと vp-app の QUIC フォールバックが成立しない");
        assert_eq!(resp["status"], "ok");
        assert_eq!(resp["version"], env!("CARGO_PKG_VERSION"));
        assert!(resp["started_at"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(resp["auth_targets"].is_object());
    }

    #[tokio::test]
    async fn local_quic_needs_no_credential_on_both_loopbacks() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let state = build_test_daemon_state().await;
        let server = Arc::new(ProtocolServer::new());
        register_daemon_channels(&server, &state).await;
        let (v6, v4) = bind_loopback_quic(&server, 0).await.unwrap();
        let v4 = v4.expect("IPv4 loopback");
        let addrs = [v6.local_addr().unwrap(), v4.local_addr().unwrap()];
        assert_eq!(addrs[0].port(), addrs[1].port());
        tokio::spawn(async move { tokio::join!(v6.start(), v4.start()) });
        for addr in addrs {
            assert!(addr.ip().is_loopback(), "LAN に bind しない: {addr}");
            let client = unison::ProtocolClient::insecure_localhost().unwrap();
            client.connect(&format!("quic://{addr}")).await.unwrap();
            let channel = client.open_channel("daemon-control").await.unwrap();
            let _: serde_json::Value = channel
                .request("lanes/list", &serde_json::json!({}))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn probe_quic_fails_on_unbound_port() {
        // QUIC connect はハングするが probe 内部 timeout で Err に落ちるはず。外側 guard は無限ハングの回帰検出用。
        let addr = "[::1]:59321";
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            super::probe_quic_once(addr),
        )
        .await;
        assert!(
            result.is_ok(),
            "probe が 15s 以内に返らなかった — 内部 timeout が効いていない (socket leak / 無限ハングの回帰)"
        );
        assert!(
            result.unwrap().is_err(),
            "unbound port への probe は Err を返すべき (死を死と判定できる = self-heal の前提)"
        );
    }

    #[tokio::test]
    async fn daemon_control_add_list_remove() {
        let cap = new_daemon_cap();
        let path = std::env::temp_dir().to_string_lossy().to_string();

        let added = control(
            &cap,
            "repos/add",
            serde_json::json!({"name": "wc-test", "path": path}),
        )
        .await
        .expect("add ok");
        assert_eq!(added["name"], "wc-test");

        let list = control(&cap, "repos/list", serde_json::json!({}))
            .await
            .expect("list ok");
        let arr = list.as_array().expect("list is array");
        assert!(
            arr.iter().any(|p| p["name"] == "wc-test"),
            "added repo が list に出る"
        );

        control(&cap, "repos/remove", serde_json::json!({"path": path}))
            .await
            .expect("remove ok");
        let list2 = control(&cap, "repos/list", serde_json::json!({}))
            .await
            .expect("list ok");
        assert!(list2.as_array().unwrap().is_empty(), "remove 後は空になる");
    }

    #[tokio::test]
    async fn daemon_control_unknown_method_errors() {
        let cap = new_daemon_cap();
        let r = control(&cap, "repos/bogus", serde_json::json!({})).await;
        assert!(r.is_err(), "未知 method は Err");
    }

    #[tokio::test]
    async fn daemon_control_repos_update_applies_rename_and_enabled() {
        let path = std::env::temp_dir().to_string_lossy().to_string();
        let cap = new_daemon_cap();
        control(
            &cap,
            "repos/add",
            serde_json::json!({"name": "update-target", "path": path}),
        )
        .await
        .expect("add ok");

        control(
            &cap,
            "repos/update",
            serde_json::json!({"path": path, "name": "renamed", "enabled": false}),
        )
        .await
        .expect("update ok");

        let after = control(&cap, "repos/list", serde_json::json!({}))
            .await
            .expect("list ok");
        assert_eq!(after[0]["name"], "renamed", "rename が効いている");
        assert_eq!(after[0]["enabled"], false, "disable が効いている");

        let empty = control(&cap, "repos/update", serde_json::json!({"path": path})).await;
        assert_eq!(
            empty.unwrap_err(),
            "No fields to update",
            "field 無し update は明示エラー"
        );
    }

    #[tokio::test]
    async fn daemon_control_lanes_list_filters_and_sorts() {
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};

        let cap = new_daemon_cap();

        let mk = |repo: &str, name: &str, created_at: &str, agent: &str| LaneInfo {
            id: Default::default(),
            address: LaneAddress::new(repo, name),
            state: LaneState::Running,
            agent: agent.to_string(),
            created_at: created_at.to_string(),
            pid: Some(4321),
            cwd: "/tmp".to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        };
        {
            let registry = cap.read().await.lane_registry_ref();
            let mut registry = registry.write().await;
            registry.insert(
                "/repos/zeta".to_string(),
                vec![
                    mk("zeta", "later", "2026-07-02T00:00:00Z", "shell"),
                    mk("zeta", "lead", "2026-07-03T00:00:00Z", "claude"),
                    mk("zeta", "earlier", "2026-07-01T00:00:00Z", "claude"),
                ],
            );
            registry.insert(
                "/repos/alpha".to_string(),
                vec![mk("alpha", "lead", "2026-07-01T00:00:00Z", "claude")],
            );
        }

        let cases: [(serde_json::Value, Vec<&str>); 5] = [
            (
                serde_json::json!({}),
                vec!["lead", "lead", "earlier", "later"],
            ),
            (
                serde_json::json!({"repo": "zeta"}),
                vec!["lead", "earlier", "later"],
            ),
            (
                serde_json::json!({"agent": "claude"}),
                vec!["lead", "lead", "earlier"],
            ),
            (serde_json::json!({"lane": "lead"}), vec!["lead", "lead"]),
            (serde_json::json!({"repo": "nonexistent"}), vec![]),
        ];

        for (payload, expected) in cases {
            let resp = control(&cap, "lanes/list", payload.clone())
                .await
                .expect("lanes/list ok");
            let names: Vec<&str> = resp["lanes"]
                .as_array()
                .expect("lanes は配列")
                .iter()
                .map(|l| l["address"]["name"].as_str().unwrap_or("?"))
                .collect();
            assert_eq!(names, expected, "lanes/list {payload} の filter + 並び");
            assert_eq!(
                resp["count"],
                serde_json::json!(expected.len()),
                "count は lanes の長さと一致する"
            );
        }
    }

    #[tokio::test]
    async fn daemon_control_repos_sync_returns_removed_list() {
        let cap = new_daemon_cap();
        let resp = control(&cap, "repos/sync", serde_json::json!({}))
            .await
            .expect("sync ok");
        assert_eq!(resp["removed"], serde_json::json!([]), "ghost 無しなら空");
    }

    #[tokio::test]
    async fn registry_list_snapshot_carries_name_and_port() {
        let cap = new_daemon_cap();
        let running = cap.read().await.running_processes_ref();
        running.write().await.insert(
            "/tmp/snapshot-proc".to_string(),
            RunningRepo {
                repo_name: "snapshot-proc".to_string(),
                port: 33000,
                pid: 4242,
                repo_path: "/tmp/snapshot-proc".into(),
            },
        );

        let snapshot = registry_process_snapshot(&running).await;
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0]["repo_name"], "snapshot-proc");
        assert_eq!(snapshot[0]["port"], 33000);
        assert_eq!(snapshot[0]["pid"], 4242);
    }

    #[tokio::test]
    async fn daemon_control_reorder_orders_repos() {
        let base = tempfile::tempdir().expect("tempdir");
        let first = base.path().join("alpha");
        let second = base.path().join("beta");
        std::fs::create_dir_all(&first).expect("mkdir alpha");
        std::fs::create_dir_all(&second).expect("mkdir beta");
        let first = first.to_string_lossy().to_string();
        let second = second.to_string_lossy().to_string();

        let cap = new_daemon_cap();
        for (name, path) in [("alpha", &first), ("beta", &second)] {
            control(
                &cap,
                "repos/add",
                serde_json::json!({"name": name, "path": path}),
            )
            .await
            .expect("add ok");
        }

        control(
            &cap,
            "repos/reorder",
            serde_json::json!({ "paths": [second, first] }),
        )
        .await
        .expect("reorder ok");

        let list = control(&cap, "repos/list", serde_json::json!({}))
            .await
            .expect("list ok");
        let names: Vec<&str> = list
            .as_array()
            .expect("array")
            .iter()
            .filter_map(|p| p["name"].as_str())
            .collect();
        assert_eq!(names, ["beta", "alpha"], "指定した順に並ぶこと");
    }

    #[tokio::test]
    async fn daemon_control_new_methods_require_their_fields() {
        let cap = new_daemon_cap();
        for (method, payload) in [
            ("repos/update", serde_json::json!({})),
            ("repos/restart", serde_json::json!({})),
            ("lanes/create", serde_json::json!({"path": "/tmp"})),
            ("lanes/set_active", serde_json::json!({"path": "/tmp"})),
        ] {
            assert!(
                control(&cap, method, payload).await.is_err(),
                "{method} は必須 field 欠落を Err にする"
            );
        }
    }

    #[test]
    fn create_lane_defaults_are_derived() {
        use crate::daemon::control_ops::resolve_create_lane_args;

        let (branch, agent) = resolve_create_lane_args("sub", None, None);
        assert_eq!(
            branch, "wip/sub",
            "branch 未指定なら `wip/<name>` を導出する（branch-step、旧 `<user>/<name>`）"
        );
        assert!(
            !agent.is_empty(),
            "agent 未指定でも default が入る: {agent}"
        );

        let (branch, agent) = resolve_create_lane_args("sub", Some("feat/x"), Some("shell"));
        assert_eq!((branch.as_str(), agent.as_str()), ("feat/x", "shell"));
        let (branch, _) = resolve_create_lane_args("sub", Some("   "), None);
        assert_eq!(branch, "wip/sub", "空白 branch は導出に落ちる");
        let (branch, _) = resolve_create_lane_args(" foo ", None, None);
        assert_eq!(branch, "wip/foo");
    }

    #[tokio::test]
    async fn daemon_control_add_missing_field_errors() {
        let cap = new_daemon_cap();
        let r = control(&cap, "repos/add", serde_json::json!({"path": "/tmp"})).await;
        assert!(r.is_err(), "name 欠落は Err");
    }

    #[test]
    fn test_daemon_state_new() {
        let state = DaemonState::new();
        let t = chrono::DateTime::parse_from_rfc3339(&state.started_at)
            .expect("started_at は RFC 3339")
            .with_timezone(&chrono::Utc);
        assert!(
            (chrono::Utc::now() - t).num_seconds().abs() < 5,
            "started_at が現在時刻から離れすぎている: {}",
            state.started_at
        );
    }

    /// 同じ型の別実体は compile でも clippy でも検出できないので、渡した側を非初期値へ動かし、
    /// state 側から同じ値が見えることで結線を固定する。
    #[tokio::test]
    async fn assemble_projects_the_given_instances() {
        use crate::capability::{ActorRegistry, RepoManagerCapability, UpdateCapability};
        use crate::daemon::hub_client::{
            HubAuthState, HubAuthStatus, HubFederationState, HubFederationStatus, HubNodesCache,
            NodeEntry,
        };

        let repo_manager = Arc::new(RwLock::new(RepoManagerCapability::new()));
        let update = Arc::new(RwLock::new(UpdateCapability::new_for_test()));
        let machine_capabilities = Arc::new(
            crate::daemon::machine_capabilities::MachineCapabilities::new(
                repo_manager.clone(),
                update.clone(),
            ),
        );
        let hub_status = HubFederationStatus::new();
        let hub_nodes = HubNodesCache::new();
        let hub_auth = HubAuthStatus::new();
        let hub_relay = crate::daemon::hub_relay::HubRelaySession::new();
        let creo_actions = crate::creo::client::CreoActionsCache::new();
        let shutdown_token = tokio_util::sync::CancellationToken::new();
        let actor_registry = Arc::new(RwLock::new(ActorRegistry::new()));
        let control_channels: ControlChannels =
            Arc::new(crate::repo::repo_registry::RepoRuntimes::new());
        let canvas_routers: crate::repo::topic_router::CanvasRouters = Default::default();
        let (lane_change_tx, _) = tokio::sync::broadcast::channel::<String>(64);
        let wire_notifier = crate::capability::WireNotifier::new();
        let delivery_notify = Arc::new(tokio::sync::Notify::new());
        let started_at = "2026-09-10T00:00:00+00:00".to_string();
        let db = crate::db::VpDb::connect_mem().await.expect("connect_mem");
        db.define_schema().await.expect("define_schema");
        let vpdb: crate::db::SharedVpDb = Arc::new(db);
        let wiremsg_store = crate::capability::WiremsgStore::new(Arc::new(vpdb.inner().clone()))
            .await
            .expect("WiremsgStore::new");
        let delegation_store =
            crate::capability::DelegationStore::new(Arc::new(vpdb.inner().clone()));
        let usage = Arc::new(crate::usage::UsageService::inert());

        let state = DaemonState::assemble(DaemonAssembly {
            machine_capabilities,
            hub_status: hub_status.clone(),
            hub_nodes: hub_nodes.clone(),
            hub_auth: hub_auth.clone(),
            hub_relay: hub_relay.clone(),
            creo_actions: creo_actions.clone(),
            shutdown_token: shutdown_token.clone(),
            actor_registry: actor_registry.clone(),
            started_at: started_at.clone(),
            vpdb: Some(vpdb.clone()),
            control_channels: control_channels.clone(),
            canvas_routers: canvas_routers.clone(),
            lane_change_tx: lane_change_tx.clone(),
            wiremsg_store: Some(wiremsg_store.clone()),
            wire_notifier: wire_notifier.clone(),
            delivery_notify: delivery_notify.clone(),
            delegation_store: Some(delegation_store),
            usage: usage.clone(),
            process_metrics: crate::daemon::process_metrics::ProcessMetricsCache::new(),
        })
        .await;

        assert!(Arc::ptr_eq(&state.usage, &usage), "usage");

        hub_status.set(HubFederationState::Connected);
        assert_eq!(state.hub_status.get().as_str(), "connected", "hub_status");
        hub_auth.set(HubAuthState::Credentialed);
        assert_eq!(state.hub_auth.get().as_str(), "credentialed", "hub_auth");
        assert!(state.hub_relay.shares_with(&hub_relay), "hub_relay");
        hub_nodes.set(vec![NodeEntry {
            node_id: "node-1".to_string(),
            endpoints: vec!["[::1]:12879".to_string()],
            handle: "@someone".to_string(),
            name: "someone".to_string(),
            registered_at: "2026-09-10T00:00:00Z".to_string(),
            connected: true,
            ..Default::default()
        }]);
        assert_eq!(state.hub_nodes.get()[0].handle, "@someone", "hub_nodes");
        creo_actions.set(vec![crate::creo::client::CreoAction {
            id: "act-1".to_string(),
            text: "棚卸し 9-2 を進める".to_string(),
            done: false,
            bucket: "today".to_string(),
            order: "a0".to_string(),
            ..Default::default()
        }]);
        let snap = state.creo_actions.get();
        assert_eq!(
            (snap.rev, snap.items[0].id.as_str()),
            (1, "act-1"),
            "creo_actions"
        );
        update.write().await.seed_cached_release_for_test("999.0.0");
        assert_eq!(
            state
                .update
                .as_ref()
                .expect("update は MachineCapabilities から取り出す")
                .read()
                .await
                .cached_update_status(),
            (true, Some("999.0.0".to_string())),
            "update は MachineCapabilities.update と同一"
        );
        shutdown_token.cancel();
        assert!(
            state.shutdown_token.is_cancelled(),
            "shutdown_token は run_daemon の 1 本（新設した token では誰も止まらない）"
        );
        let mut rx = state.lane_change_tx.subscribe();
        lane_change_tx.send("/repos/vp".to_string()).expect("send");
        assert_eq!(
            rx.recv().await.expect("recv"),
            "/repos/vp",
            "lane_change_tx"
        );
        repo_manager
            .read()
            .await
            .set_presence("/repos/vp", crate::capability::RepoPresenceState::Connected)
            .await;
        assert!(
            state
                .process_presence
                .as_ref()
                .expect("view は repo_manager から取り出す")
                .read()
                .await
                .contains_key("/repos/vp"),
            "process_presence は repo_manager の view（空 map で補っていない）"
        );
        assert_eq!(
            state.started_at, started_at,
            "started_at は渡した値そのもの"
        );

        let rm = repo_manager.read().await;
        assert!(Arc::ptr_eq(
            state.running_repos.as_ref().unwrap(),
            &rm.running_processes_ref()
        ));
        assert!(Arc::ptr_eq(state.repos.as_ref().unwrap(), &rm.repos_ref()));
        assert!(Arc::ptr_eq(
            state.lane_registry.as_ref().unwrap(),
            &rm.lane_registry_ref()
        ));
        drop(rm);
        assert!(Arc::ptr_eq(
            state.daemon_cap.as_ref().unwrap(),
            &repo_manager
        ));
        assert!(Arc::ptr_eq(&state.actor_registry, &actor_registry));
        assert!(Arc::ptr_eq(&state.control_channels, &control_channels));
        assert!(Arc::ptr_eq(&state.canvas_routers, &canvas_routers));
        assert!(Arc::ptr_eq(
            state.delivery_notify.as_ref().unwrap(),
            &delivery_notify
        ));
        assert!(Arc::ptr_eq(state.vpdb.as_ref().unwrap(), &vpdb), "vpdb");
        assert!(
            Arc::ptr_eq(
                &state.wire_notifier.as_ref().unwrap().handle("a@b").await,
                &wire_notifier.handle("a@b").await
            ),
            "wire_notifier は渡した実体（別に new() すると wire_recv が起きない）"
        );
        let store = state.wiremsg_store.as_ref().expect("wiremsg_store は Some");
        wiremsg_store
            .send_root("a@b", &["c@d".to_string()], serde_json::json!({"k": "v"}))
            .await
            .expect("send_root");
        assert_eq!(
            store.fetch_unread("c@d").await.expect("fetch_unread").len(),
            1,
            "渡した store で送った物が state 側の store から読める"
        );
        assert!(state.delegation_store.is_some(), "delegation_store は Some");
    }

    #[cfg(feature = "midi")]
    #[tokio::test]
    async fn assemble_shares_devices_from_machine_capabilities() {
        use crate::capability::{ActorRegistry, RepoManagerCapability, UpdateCapability};

        let repo_manager = Arc::new(RwLock::new(RepoManagerCapability::new()));
        let update = Arc::new(RwLock::new(UpdateCapability::new_for_test()));
        let mut wc =
            crate::daemon::machine_capabilities::MachineCapabilities::new(repo_manager, update);
        let devices = Arc::new(RwLock::new(crate::devices::DeviceRegistry::new(Arc::new(
            crate::capability::eventbus::EventBus::new(),
        ))));
        wc.devices = Some(devices.clone());
        let (lane_change_tx, _) = tokio::sync::broadcast::channel::<String>(64);

        let state = DaemonState::assemble(DaemonAssembly {
            machine_capabilities: Arc::new(wc),
            hub_status: Default::default(),
            hub_nodes: Default::default(),
            hub_auth: Default::default(),
            hub_relay: Default::default(),
            creo_actions: Default::default(),
            shutdown_token: tokio_util::sync::CancellationToken::new(),
            actor_registry: Arc::new(RwLock::new(ActorRegistry::new())),
            started_at: String::new(),
            vpdb: None,
            control_channels: Arc::new(crate::repo::repo_registry::RepoRuntimes::new()),
            canvas_routers: Default::default(),
            lane_change_tx,
            wiremsg_store: None,
            wire_notifier: Default::default(),
            delivery_notify: Arc::new(tokio::sync::Notify::new()),
            delegation_store: None,
            usage: Arc::new(crate::usage::UsageService::inert()),
            process_metrics: crate::daemon::process_metrics::ProcessMetricsCache::new(),
        })
        .await;

        assert!(Arc::ptr_eq(state.devices.as_ref().unwrap(), &devices));
        assert!(Arc::ptr_eq(
            state.devices_event_bus.as_ref().unwrap(),
            devices.read().await.event_bus()
        ));
    }

    #[test]
    fn test_daemon_state_has_process_lifecycle_tx() {
        let state = DaemonState::new();
        let _rx = state.process_lifecycle_tx.subscribe();
        assert_eq!(state.process_lifecycle_tx.receiver_count(), 1);
    }

    #[tokio::test]
    async fn test_process_lifecycle_broadcast_add_remove() {
        let state = DaemonState::new();
        let mut rx = state.process_lifecycle_tx.subscribe();

        let add = ProcessLifecycleEvent::Add {
            repo_path: "/x".to_string(),
            repo_name: "creo".to_string(),
            port: 33000,
            pid: 1,
        };
        state.process_lifecycle_tx.send(add.clone()).unwrap();

        let received = rx.recv().await.unwrap();
        assert_eq!(received, add);

        let remove = ProcessLifecycleEvent::Remove {
            repo_path: "/x".to_string(),
        };
        state.process_lifecycle_tx.send(remove.clone()).unwrap();

        let received = rx.recv().await.unwrap();
        assert_eq!(received, remove);
    }

    #[tokio::test]
    async fn test_process_lifecycle_broadcast_no_subscriber_is_ok() {
        let state = DaemonState::new();
        let event = ProcessLifecycleEvent::Add {
            repo_path: "/x".to_string(),
            repo_name: "vp".to_string(),
            port: 33002,
            pid: 99,
        };
        let result = state.process_lifecycle_tx.send(event);
        assert!(
            result.is_err(),
            "subscriber 不在では SendError が想定通り返る"
        );
    }

    #[test]
    fn collect_wire_repos_extracts_from_send_and_ack_payloads() {
        let send = serde_json::json!({
            "from": "agent@vantage-point",
            "to": ["agent@vantage-point/fsm-projection", "notify@creo-memories"],
            "body": {"kind": "task"}
        });
        assert_eq!(
            collect_wire_repos(&send),
            vec!["creo-memories".to_string(), "vantage-point".to_string()],
            "from + to[] の repo を dedup して抽出 (BTreeSet = 辞書順)"
        );

        let ack = serde_json::json!({
            "message_id": "x",
            "agent": "agent@vantage-point"
        });
        assert_eq!(collect_wire_repos(&ack), vec!["vantage-point".to_string()]);

        assert!(collect_wire_repos(&serde_json::json!({})).is_empty());
        assert!(
            collect_wire_repos(&serde_json::json!({"from": "bare-name"})).is_empty(),
            "@ 無しの address は repo を持たない"
        );
    }

    #[test]
    fn settings_set_accepts_agy_and_grok_and_never_leaks_a_model_across_agents() {
        let mut settings = crate::settings_file::SettingsFile {
            default_lane: Some(crate::settings_file::DefaultLane {
                agent: Some("claude".into()),
                model: Some("opus".into()),
            }),
            ..Default::default()
        };
        apply_settings_set(
            &mut settings,
            &serde_json::json!({ "default_agent": "agy" }),
        )
        .expect("agy は受理される");
        let lane = settings.default_lane.as_ref().expect("default_lane あり");
        assert_eq!(lane.agent.as_deref(), Some("agy"));
        assert_eq!(
            lane.model, None,
            "旧 agent の model を新しい agent に残さない"
        );
        let json = user_settings_json(&settings);
        assert_eq!(json["default_agent"], "agy");
        assert!(json.get("default_model").is_none());
        assert_eq!(json["default_agent_takes_model"], true);
        assert_eq!(
            settings.engine_profile("claude").model.as_deref(),
            Some("opus"),
            "既定 agent を替えても Claude の既定は残る"
        );

        apply_settings_set(
            &mut settings,
            &serde_json::json!({ "default_agent": "grok", "default_model": "" }),
        )
        .expect("grok + empty model は受理される");
        let json = user_settings_json(&settings);
        assert_eq!(json["default_agent"], "grok");
        assert!(json.get("default_model").is_none());
        assert_eq!(json["default_agent_takes_model"], false);

        let err = apply_settings_set(
            &mut settings,
            &serde_json::json!({ "default_model": "grok-3" }),
        )
        .unwrap_err();
        assert!(err.contains("grok"), "err={err}");
    }

    #[test]
    fn settings_set_keeps_the_profile_when_agent_reset_to_empty() {
        let mut settings = crate::settings_file::SettingsFile {
            default_lane: Some(crate::settings_file::DefaultLane {
                agent: Some("claude".into()),
                model: Some("opus".into()),
            }),
            ..Default::default()
        };
        apply_settings_set(&mut settings, &serde_json::json!({ "default_agent": "" })).unwrap();
        assert_eq!(settings.default_lane, None);
        assert_eq!(
            settings.engine_profile("claude").model.as_deref(),
            Some("opus")
        );
    }

    #[test]
    fn settings_set_preserves_model_when_agent_unchanged_or_explicitly_paired() {
        let mut settings = crate::settings_file::SettingsFile {
            default_lane: Some(crate::settings_file::DefaultLane {
                agent: Some("claude".into()),
                model: Some("opus".into()),
            }),
            ..Default::default()
        };
        apply_settings_set(&mut settings, &serde_json::json!({ "log_level": "debug" })).unwrap();
        assert_eq!(
            settings.engine_profile("claude").model.as_deref(),
            Some("opus")
        );

        apply_settings_set(
            &mut settings,
            &serde_json::json!({ "default_agent": "claude" }),
        )
        .unwrap();
        assert_eq!(
            settings.engine_profile("claude").model.as_deref(),
            Some("opus")
        );

        apply_settings_set(
            &mut settings,
            &serde_json::json!({
                "default_agent": "agy",
                "default_model": "gemini-3-pro"
            }),
        )
        .unwrap();
        let lane = settings.default_lane.as_ref().unwrap();
        assert_eq!(lane.agent.as_deref(), Some("agy"));
        assert_eq!(
            settings.engine_profile("agy").model.as_deref(),
            Some("gemini-3-pro")
        );

        let err = apply_settings_set(
            &mut settings,
            &serde_json::json!({ "default_agent": "opencode" }),
        )
        .unwrap_err();
        assert!(err.contains("agy"), "エラー文に候補一覧が出る: {err}");
        assert!(err.contains("grok"), "エラー文に候補一覧が出る: {err}");
        let lane = settings.default_lane.as_ref().unwrap();
        assert_eq!(lane.agent.as_deref(), Some("agy"));
        assert_eq!(
            settings.engine_profile("agy").model.as_deref(),
            Some("gemini-3-pro")
        );
    }

    #[test]
    fn settings_set_rejects_type_mismatches_and_handles_boundary_inputs_atomically() {
        let initial = crate::settings_file::SettingsFile {
            log_level: Some("info".into()),
            default_lane: Some(crate::settings_file::DefaultLane {
                agent: Some("claude".into()),
                model: Some("opus".into()),
            }),
            ..Default::default()
        };

        for bad_payload in [
            serde_json::json!({ "log_level": 123 }),
            serde_json::json!({ "default_agent": 123 }),
            serde_json::json!({ "default_model": 123 }),
            serde_json::json!({ "default_agent": "agy", "default_model": 123 }),
        ] {
            let mut settings = initial.clone();
            assert!(
                apply_settings_set(&mut settings, &bad_payload).is_err(),
                "型不一致は Err: {bad_payload}"
            );
            assert_eq!(
                settings, initial,
                "失敗時に元の設定を壊さない: {bad_payload}"
            );
        }

        let mut settings = initial.clone();
        assert!(
            apply_settings_set(
                &mut settings,
                &serde_json::json!({ "default_agent": "grok", "default_model": "grok-3" }),
            )
            .is_err()
        );
        assert_eq!(settings, initial);

        let mut settings = initial.clone();
        apply_settings_set(
            &mut settings,
            &serde_json::json!({ "default_agent": "", "default_model": "opus" }),
        )
        .unwrap();
        assert_eq!(settings.default_lane, None);
        assert_eq!(
            settings.engine_profile("claude").model.as_deref(),
            Some("opus")
        );

        let mut settings = initial.clone();
        apply_settings_set(
            &mut settings,
            &serde_json::json!({ "default_agent": "  agy  " }),
        )
        .unwrap();
        assert_eq!(
            settings.default_lane,
            Some(crate::settings_file::DefaultLane {
                agent: Some("agy".into()),
                model: None,
            })
        );

        let mut settings = initial.clone();
        apply_settings_set(
            &mut settings,
            &serde_json::json!({ "default_agent": "   " }),
        )
        .unwrap();
        assert_eq!(settings.default_lane, None);
    }

    #[test]
    fn engine_profile_updates_one_axis_of_one_engine() {
        let mut settings =
            crate::settings_file::SettingsFile::from_kdl("default-lane agent=claude model=opus\n")
                .unwrap();
        for profile in [
            serde_json::json!({ "engine": "claude", "mode": "plan" }),
            serde_json::json!({ "engine": "agy", "model": "gemini", "effort": "low" }),
            serde_json::json!({ "engine": "agy", "mode": "auto" }),
            serde_json::json!({ "engine": "agy", "effort": "" }),
        ] {
            apply_settings_set(
                &mut settings,
                &serde_json::json!({ "engine_profile": profile }),
            )
            .unwrap();
        }
        assert_eq!(
            settings.to_kdl().unwrap(),
            concat!(
                "default-lane agent=claude\n",
                "engine-profiles {\n",
                "    profile engine=claude model=opus mode=plan\n",
                "    profile engine=agy model=gemini mode=auto\n",
                "}\n",
            )
        );
        let before = settings.clone();
        for bad in [
            serde_json::json!({ "engine": "shell", "model": "x" }),
            serde_json::json!({ "engine": "opencode", "model": "x" }),
            serde_json::json!({ "engine": "grok", "mode": "plan" }),
            serde_json::json!({ "engine": "claude", "model": "a; b" }),
            serde_json::json!({ "engine": "claude", "model": 1 }),
            serde_json::json!({ "engine": "claude", "thinking": "x" }),
            serde_json::json!("claude"),
        ] {
            assert!(
                apply_settings_set(&mut settings, &serde_json::json!({ "engine_profile": bad }))
                    .is_err(),
                "{bad}"
            );
            assert_eq!(settings, before);
        }
    }

    #[test]
    fn engine_profiles_report_values_and_unobserved_choices() {
        let settings = crate::settings_file::SettingsFile::from_kdl(
            "engine-profiles {\n    profile engine=agy model=gemini\n}\n",
        )
        .unwrap();
        let json = engine_profiles_json(&settings, &Default::default());
        let row = |engine: &str| {
            json.as_array()
                .unwrap()
                .iter()
                .find(|r| r["engine"] == engine)
                .unwrap_or_else(|| panic!("{engine} がない: {json}"))
        };
        assert_eq!(
            row("agy")["axes"][0],
            serde_json::json!({ "axis": "model", "value": "gemini", "choices": null })
        );
        assert_eq!(row("agy")["default_lane"], true);
        assert_eq!(row("agy")["is_default_lane"], false);
        assert_eq!(row("agy")["mode_chat_only"], false);
        assert_eq!(row("agy")["auto_approves"], true);
        assert_eq!(row("codex")["mode_chat_only"], true);
        assert_eq!(row("codex")["auto_approves"], false);
        assert_eq!(row("claude")["is_default_lane"], true, "未設定なら claude");
        assert_eq!(row("muse")["default_lane"], false);
        assert_eq!(row("opencode")["axes"], serde_json::json!([]));
        assert!(row("claude")["axes"][2]["choices"].is_array());
        assert!(!json.to_string().contains("\"shell\""));
    }

    #[test]
    fn settings_get_reports_effective_new_pane_defaults() {
        let json = user_settings_json(&crate::settings_file::SettingsFile::default());
        let np = &json["new_pane"];
        assert_eq!(np["hidden"], serde_json::json!([]));
        assert_eq!(
            np["quick"],
            serde_json::json!({ "engine": "shell", "mode": "tui" })
        );
        assert_eq!(np["quick_default"], true);
        assert_eq!(np["slots"].as_array().map(Vec::len), Some(14));
    }

    #[test]
    fn settings_set_new_pane_hidden_and_quick_pane_roundtrip() {
        let mut settings = crate::settings_file::SettingsFile::default();
        apply_settings_set(
            &mut settings,
            &serde_json::json!({
                "new_pane_hidden": [
                    { "engine": "codex", "mode": "gui" },
                    { "engine": "shell", "mode": "tui" },
                    { "engine": "codex", "mode": "gui" }
                ],
                "quick_pane": { "engine": "claude", "mode": "gui" }
            }),
        )
        .unwrap();
        let np = &user_settings_json(&settings)["new_pane"];
        assert_eq!(
            np["hidden"],
            serde_json::json!([
                { "engine": "codex", "mode": "gui" },
                { "engine": "shell", "mode": "tui" }
            ]),
            "重複は 1 つにまとめる"
        );
        assert_eq!(
            np["quick"],
            serde_json::json!({ "engine": "claude", "mode": "gui" })
        );
        assert_eq!(np["quick_default"], false);

        apply_settings_set(&mut settings, &serde_json::json!({ "quick_pane": "none" })).unwrap();
        let np = &user_settings_json(&settings)["new_pane"];
        assert_eq!(np["quick"], serde_json::Value::Null, "none = 割り当てなし");
        assert_eq!(np["quick_default"], false, "none は未設定と区別される");
        assert_eq!(
            np["hidden"].as_array().map(Vec::len),
            Some(2),
            "他の key は不変"
        );

        apply_settings_set(
            &mut settings,
            &serde_json::json!({ "quick_pane": "", "new_pane_hidden": [] }),
        )
        .unwrap();
        assert_eq!(
            settings.new_pane, None,
            "両方を戻したら new-pane 節ごと消える（未設定 = 全枠 ON + shell · Console）"
        );
    }

    #[test]
    fn settings_set_new_pane_order_fills_the_tail_and_omits_the_default() {
        let mut settings = crate::settings_file::SettingsFile::default();
        apply_settings_set(
            &mut settings,
            &serde_json::json!({ "new_pane_order": ["shell", "agy", "shell"] }),
        )
        .unwrap();
        assert_eq!(
            user_settings_json(&settings)["new_pane"]["order"],
            serde_json::json!([
                "shell", "agy", "claude", "codex", "grok", "opencode", "muse", "bokka"
            ])
        );
        apply_settings_set(
            &mut settings,
            &serde_json::json!({
                "new_pane_order": ["claude", "codex", "grok", "opencode", "agy", "muse", "bokka", "shell"]
            }),
        )
        .unwrap();
        assert_eq!(settings.new_pane, None, "既定順に戻したら order は書かない");
        for bad in [
            serde_json::json!({ "new_pane_order": ["nonexistent"] }),
            serde_json::json!({ "new_pane_order": ["vpcode"] }),
            serde_json::json!({ "new_pane_order": [1] }),
            serde_json::json!({ "new_pane_order": "shell,agy" }),
        ] {
            let mut s = settings.clone();
            assert!(apply_settings_set(&mut s, &bad).is_err(), "不正: {bad}");
            assert_eq!(s, settings);
        }
    }

    #[test]
    fn settings_set_rejects_invalid_new_pane_values_atomically() {
        let initial = crate::settings_file::SettingsFile {
            log_level: Some("info".into()),
            ..Default::default()
        };
        for bad in [
            serde_json::json!({ "new_pane_hidden": [{ "engine": "nonexistent", "mode": "tui" }] }),
            serde_json::json!({ "new_pane_hidden": [{ "engine": "shell", "mode": "gui" }] }),
            serde_json::json!({ "new_pane_hidden": [{ "engine": "claude" }] }),
            serde_json::json!({ "new_pane_hidden": "codex/gui" }),
            serde_json::json!({ "new_pane_hidden": 1 }),
            serde_json::json!({ "quick_pane": { "engine": "shell", "mode": "gui" } }),
            serde_json::json!({ "quick_pane": { "engine": "vpcode", "mode": "tui" } }),
            serde_json::json!({ "quick_pane": null }),
            serde_json::json!({ "quick_pane": "shell" }),
            serde_json::json!({ "log_level": "debug", "quick_pane": 3 }),
        ] {
            let mut settings = initial.clone();
            let err = apply_settings_set(&mut settings, &bad);
            assert!(err.is_err(), "不正な値は Err: {bad}");
            assert_eq!(settings, initial, "失敗時に元の設定を壊さない: {bad}");
        }
        let mut settings = initial.clone();
        let err = apply_settings_set(
            &mut settings,
            &serde_json::json!({ "quick_pane": { "engine": "shell", "mode": "gui" } }),
        )
        .unwrap_err();
        assert!(err.contains("shell"), "理由が分かるエラー文: {err}");
    }

    #[test]
    fn a_saved_idle_timeout_takes_effect_without_a_restart() {
        use crate::repo::lane::idle_teardown_after_minutes;
        let lock = std::sync::Mutex::new(());
        let set = |minutes: serde_json::Value, saved: Result<(), String>| {
            update_settings_with_store(
                &lock,
                Default::default,
                |s| save_and_apply(s, |_| saved),
                &serde_json::json!({ "idle_timeout_minutes": minutes }),
            )
        };
        set(serde_json::json!(3), Ok(())).unwrap();
        assert_eq!(idle_teardown_after_minutes(), 3);
        assert!(set(serde_json::json!(0), Ok(())).is_err());
        assert_eq!(idle_teardown_after_minutes(), 3, "断った値は効かせない");
        assert!(set(serde_json::json!(9), Err("disk full".into())).is_err());
        assert_eq!(
            idle_teardown_after_minutes(),
            3,
            "保存できなかった値は効かせない"
        );
        set(serde_json::Value::Null, Ok(())).unwrap();
        assert_eq!(idle_teardown_after_minutes(), 15, "未設定に戻すと既定");
    }

    #[tokio::test]
    async fn a_subscription_is_acknowledged_only_after_it_is_registered() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let canvas_routers: crate::repo::topic_router::CanvasRouters = Default::default();
        let runtimes: ControlChannels = Arc::new(crate::repo::repo_registry::RepoRuntimes::new());
        let server = Arc::new(ProtocolServer::with_identity("t", "1", "test"));
        let routers = canvas_routers.clone();
        server
            .register_channel("gui", move |_ctx, stream| {
                let (routers, runtimes) = (routers.clone(), runtimes.clone());
                async move {
                    let channel = UnisonChannel::new(stream);
                    let _held = accept_gui_subscription(&channel, &routers, &runtimes).await;
                    std::future::pending().await
                }
            })
            .await;
        let handle = server.listener("[::1]:0").spawn().await.unwrap();
        let transport = unison::network::quic::QuicClient::insecure_localhost().unwrap();
        let client = unison::ProtocolClient::new(transport);
        client
            .connect(&handle.local_addr().to_string())
            .await
            .unwrap();
        let channel = client.open_channel("gui").await.unwrap();

        // 登録を止めている間は、応答も来ない。
        let stalled = canvas_routers.write().await;
        let topic = "repo/conversation/data/ack~lane~lead/event";
        let payload = serde_json::json!({ "repo_path": "/w/ack", "pattern": topic });
        let subscribed =
            channel.request::<serde_json::Value, serde_json::Value>("subscribe", &payload);
        tokio::pin!(subscribed);
        let quiet = std::time::Duration::from_millis(300);
        assert!(tokio::time::timeout(quiet, &mut subscribed).await.is_err());
        drop(stalled);
        tokio::time::timeout(std::time::Duration::from_secs(5), subscribed)
            .await
            .expect("応答が来ない")
            .unwrap();
        let routers = canvas_routers.read().await;
        assert!(routers.values().any(|router| router.demand_active(topic)));
    }

    /// 見せる会話はあるが CLI は起こせない lane と、まだ起動していない repo。
    async fn repo_about_to_start(
        name: &str,
        dir: &std::path::Path,
    ) -> (
        ControlChannels,
        crate::repo::topic_router::CanvasRouters,
        Arc<crate::repo::state::RepoState>,
    ) {
        let state = crate::repo::state::build_test_app_state().await;
        let mode = crate::lane::session_registry::SessionMode::Gui;
        let addr = crate::repo::state::insert_test_lane(&state, name, mode).await;
        {
            let mut pool = state.lane_pool.write().await;
            let mut lane = pool.get(&addr).unwrap().clone();
            lane.cwd = dir.join("absent").to_string_lossy().into();
            pool.insert(lane);
        }
        let routers: crate::repo::topic_router::CanvasRouters = Default::default();
        let shared = state.topic_router.clone();
        routers.write().await.insert(format!("/w/{name}"), shared);
        let runtimes = Arc::new(crate::repo::repo_registry::RepoRuntimes::new());
        (runtimes, routers, state)
    }

    type Events = tokio::sync::mpsc::Receiver<(String, crate::protocol::RepoMessage)>;

    async fn assert_no_event(events: &mut Events, why: &str) {
        let quiet = std::time::Duration::from_millis(300);
        let event = tokio::time::timeout(quiet, events.recv()).await;
        assert!(event.is_err(), "{why}");
    }

    async fn assert_replay_starts(events: &mut Events) {
        let limit = std::time::Duration::from_secs(5);
        let (_, first) = tokio::time::timeout(limit, events.recv())
            .await
            .expect("replay が届かない")
            .unwrap();
        assert!(matches!(
            first,
            crate::protocol::RepoMessage::ConversationEvent {
                event: crate::conversation::ConversationEvent::ReplayStart,
                ..
            }
        ));
    }

    /// sidebar は全 lane の event を購読する。それで engine を起こすと、見ていない lane の数だけ常駐する。
    #[tokio::test]
    async fn only_the_view_subscription_demands_a_replay() {
        let isolated = crate::test_env::state_dir_async().await;
        let (runtimes, routers, state) = repo_about_to_start("demand", isolated.path()).await;
        runtimes.publish_for_test("/w/demand", state).await;
        let router = canvas_router_for(&routers, &runtimes, "/w/demand").await;
        let (_, mut events) = router
            .subscribe("repo/conversation/data/demand~lane~lead/event")
            .await;
        assert_no_event(&mut events, "event の購読だけでは demand を出さない").await;
        let (_, _view) = router
            .subscribe("repo/conversation/view/demand~lane~lead/active")
            .await;
        assert_replay_starts(&mut events).await;
    }

    #[tokio::test]
    async fn a_window_opened_before_the_repo_started_gets_its_replay() {
        let isolated = crate::test_env::state_dir_async().await;
        let (runtimes, routers, state) = repo_about_to_start("early", isolated.path()).await;
        let router = canvas_router_for(&routers, &runtimes, "/w/early").await;
        let (_, mut events) = router
            .subscribe("repo/conversation/data/early~lane~lead/event")
            .await;
        let (_, _view) = router
            .subscribe("repo/conversation/view/early~lane~lead/active")
            .await;
        assert_no_event(&mut events, "まだ起動していない").await;
        runtimes.publish_for_test("/w/early", state).await;
        assert_replay_starts(&mut events).await;
    }

    #[test]
    fn concurrent_partial_settings_set_preserves_both_fields() {
        let lock = std::sync::Mutex::new(());
        let store = std::sync::Mutex::new(String::new());
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let run = |payload: serde_json::Value| {
                let lock = &lock;
                let store = &store;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    update_settings_with_store(
                        lock,
                        || {
                            let kdl = store.lock().unwrap().clone();
                            crate::settings_file::SettingsFile::from_kdl(&kdl).unwrap()
                        },
                        |s| {
                            *store.lock().unwrap() = s.to_kdl().map_err(|e| e.to_string())?;
                            Ok(())
                        },
                        &payload,
                    )
                    .unwrap();
                })
            };
            let a = run(serde_json::json!({
                "new_pane_hidden": [{ "engine": "codex", "mode": "gui" }]
            }));
            let b = run(serde_json::json!({ "quick_pane": "none" }));
            a.join().unwrap();
            b.join().unwrap();
        });
        let final_kdl = store.lock().unwrap().clone();
        let merged = crate::settings_file::SettingsFile::from_kdl(&final_kdl).unwrap();
        let np = &user_settings_json(&merged)["new_pane"];
        assert_eq!(
            np["hidden"],
            serde_json::json!([{ "engine": "codex", "mode": "gui" }]),
            "並列の部分更新で hidden が消えない"
        );
        assert_eq!(
            np["quick"],
            serde_json::Value::Null,
            "並列の部分更新で quick_pane=none も消えない"
        );
        assert_eq!(np["quick_default"], false);
    }
}

#[cfg(test)]
#[path = "repo_proxy_tests.rs"]
mod repo_proxy_tests;

#[cfg(test)]
#[path = "send_error_tests.rs"]
mod send_error_tests;

#[cfg(test)]
#[path = "usage_channel_tests.rs"]
mod usage_channel_tests;
