//! DeviceRegistry 🧲 — machine scope の物理 device 集約 registry (doc 23 §5)
//!
//! 旧 `MidiCapability`（single-device monitor、2026-07-27 撤去済）を multi-device registry に発展させたもの。
//!
//! 設計 SSOT: `docs/design/23-bastet-justice-stand-wiring.md`
//!
//! 責務:
//! - **registry**: lnx-server が VP に貸与した port を `HashMap<port_displayName, ConnectedDevice>` で hold。
//!   登録元は lnx の snapshot（[`DeviceRegistry::apply_midi_snapshot`]）**だけ** — OS の CoreMIDI
//!   port を列挙して載せる経路は持たない（使用権の SSOT は lnx）
//! - **gear 要約**: lnx 上の機材（present / VP が lease 中か）を `devices.gears` で配る（sidebar の台数 badge）
//! - **input parse**: lease 中の仮想 port の byte → parser / Luau スクリプト → `ControlEvent` / `ScriptAction`
//! - **feedback**: 場の状態を lease 中の仮想出力 port に写す（LED / fader）

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{RwLock, mpsc};
use tokio::task::JoinHandle;

use crate::capability::component_service::{LayerScope, Service};
use crate::capability::core::CapabilityEvent;
use crate::capability::eventbus::EventBus;
use crate::daemon::protocol::GearSummary;
use crate::gear_input::GearInput;

// ─── data ──────────────────────────────────────────────────

/// DeviceRegistry registry に登録される、lnx が VP に貸与中の機材 port。
///
/// HashMap の value 型。key = 物理 port の displayName（lnx の仮想 port 名 `Lnx/… | <名前>` の後半）。
#[derive(Debug)]
pub struct ConnectedDevice {
    /// CoreMIDI port の displayName（HashMap key と一致）
    pub port_name: String,
    /// input port（device → VP）が存在するか
    pub has_input: bool,
    /// output port（VP → device）が存在するか
    pub has_output: bool,
    /// registry に登録された時刻
    pub connected_at: Instant,
}

/// port name から対応するレガシー GearInput parser を生成する factory。
///
/// ROTO / X-Touch / LPD8 は既存の Rust/TS 実装を維持する。
/// nanoKONTROL2 および `~/.config/vp/midi/` に `.luau` を置いた機材は `vp-midi-script` が担う。
fn create_device_input(port_name: &str) -> Option<Box<dyn GearInput + Send>> {
    use crate::gear_input::lpd8::Lpd8Input;
    use crate::gear_input::xtouch::XTouchInput;
    use crate::roto_midi::RotoMidiInput;

    if port_name.contains("Roto") {
        Some(Box::new(RotoMidiInput))
    } else if port_name.contains("X-Touch") {
        Some(Box::new(XTouchInput))
    } else if port_name.contains("LPD8") {
        Some(Box::new(Lpd8Input))
    } else {
        None
    }
}

// ─── actions（I/O）────────────────────────────────────────

/// LNX が貸与した仮想 MIDI output port を名前完全一致で開く（物理ポートには接続しない）。
fn open_output(native_name: &str) -> Option<midir::MidiOutputConnection> {
    crate::coremidi_notify::warn_if_not_started("feedback output");
    let midi_out = midir::MidiOutput::new("vp-devices-feedback").ok()?;
    let ports = midi_out.ports();
    let (name, port) = ports
        .into_iter()
        .filter_map(|p| midi_out.port_name(&p).ok().map(|n| (n, p)))
        .find(|(n, _)| n == native_name)?;
    midi_out.connect(&port, &format!("vp-feedback-{name}")).ok()
}

/// この機材を VP の session が active な lease で握っているか（純粋関数）。
///
/// 許可表（`MidiAccess`）・registry の port・sidebar badge の `held` はすべてこの 1 つの判定から
/// 作る — 判定が食い違うと「badge は掴んでいるのに port が開かない」が起きる。
fn is_own_active_lease(state: &lnx_client::protocol::GearState, session_id: &str) -> bool {
    state.phase == lnx_client::protocol::Phase::Active
        && state
            .lease
            .as_ref()
            .is_some_and(|lease| lease.session_id == session_id)
}

/// lnx が VP に貸与中の port の displayName（物理 port を直接開く経路の代わりではない）。
fn snapshot_ports(snapshot: Option<&lnx_client::Snapshot>) -> HashMap<String, (bool, bool)> {
    let mut ports = HashMap::new();
    let Some(snapshot) = snapshot else {
        return ports;
    };
    for device in &snapshot.gears {
        if !is_own_active_lease(&device.state, &snapshot.session_id) {
            continue;
        }
        for (names, input) in [
            (&device.native_ports.inputs, true),
            (&device.native_ports.outputs, false),
        ] {
            for native in names {
                // Same display-name suffix used by MidiAccess to resolve the owned bridge.
                let Some((_, physical)) = native.split_once(" | ") else {
                    continue;
                };
                if physical.is_empty() {
                    continue;
                }
                let flags = ports.entry(physical.to_string()).or_insert((false, false));
                if input {
                    flags.0 = true;
                } else {
                    flags.1 = true;
                }
            }
        }
    }
    ports
}

/// lnx 上の機材を sidebar 用の要約に畳む（純粋関数）。
///
/// `held` = VP の session が active な lease を持っている（[`is_own_active_lease`]）。
/// snapshot 無し（lnx 未接続）は空 = badge 非表示。
pub(crate) fn gear_summaries(snapshot: Option<&lnx_client::Snapshot>) -> Vec<GearSummary> {
    let Some(snapshot) = snapshot else {
        return Vec::new();
    };
    snapshot
        .gears
        .iter()
        .map(|gear| GearSummary {
            gear_id: gear.state.gear_id.clone(),
            name: gear.state.name.clone(),
            present: gear.state.present,
            held: is_own_active_lease(&gear.state, &snapshot.session_id),
        })
        .collect()
}

/// 共有の input listener 管理 map（native port 名 → listener task）。
///
/// spawn 判定はこの map を通す 1 本に畳む（[[one-edge-two-jobs]]）。
type InputListeners = Arc<RwLock<HashMap<String, InputListener>>>;

/// task の生存と port の接続を分ける（retry 中は接続を保持していない）。
struct InputListener {
    task: JoinHandle<()>,
    connected: Arc<AtomicBool>,
}

impl InputListener {
    fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    fn abort(&self) {
        self.task.abort();
    }
}

/// input port を開けなかった理由（log を分ける — 1 文に潰すと原因を取り違える）。
#[derive(Debug)]
enum OpenError {
    /// 探した名前が列挙に無い。`candidates` = その時に見えていた仮想 port（`Lnx/…`）
    NotFound {
        listed: usize,
        candidates: Vec<String>,
    },
    /// port はあったが midir が開けなかった（再試行しない）
    Midir(String),
}

/// 開いた input 接続。`_conn` を drop すると切断されるので listener task が保持する。
struct OpenedInput {
    _conn: Box<dyn Send>,
    rx: mpsc::Receiver<Vec<u8>>,
}

/// port を開く関数（本番 = midir、test = 「N 回目で現れる」等の差し替え）。
type PortOpener = Arc<dyn Fn(&str) -> Result<OpenedInput, OpenError> + Send + Sync>;

/// テスト用の MIDI 出力シンク（`None` 時は本番 midir 仮想ポート出力を使用）。
type OutputSender = Arc<dyn Fn(&str, &[u8]) -> Result<(), String> + Send + Sync>;

/// 前面 `midi_target` Window から `FleetFeedback` 経由で届く UI 状態（Luau スクリプト供給用）。
#[derive(Debug, Default, Clone)]
struct ScriptUiState {
    active_lane: Option<String>,
    currents: Vec<crate::daemon::protocol::ScriptLaneRef>,
    /// VP Editor の開閉・タブ・ノブのバンク（正本は webview、ここは写し）
    editor: vp_midi_script::EditorSnapshot,
}

/// `midi-pins.json` のパース済み 1 枠。
#[derive(Debug, Clone)]
struct ParsedPin {
    address: String,
    path: String,
    color: String,
}

/// `midi-pins.json` のキャッシュ（破損時は直前の正常値を維持）。
struct MidiPinsCache {
    path: std::path::PathBuf,
    last_bytes: Option<Vec<u8>>,
    pins: [Option<ParsedPin>; 8],
}

impl MidiPinsCache {
    fn new(state_dir: &std::path::Path) -> Self {
        Self {
            path: state_dir.join("midi-pins.json"),
            last_bytes: None,
            pins: std::array::from_fn(|_| None),
        }
    }

    fn refresh(&mut self) -> [Option<ParsedPin>; 8] {
        use std::io::Read;
        let read = (|| -> std::io::Result<Vec<u8>> {
            let file = match std::fs::File::open(&self.path) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(b"null".to_vec()),
                Err(e) => return Err(e),
            };
            let mut bytes = Vec::new();
            file.take(16_385).read_to_end(&mut bytes)?;
            Ok(bytes)
        })();
        if let Ok(bytes) = read
            && self.last_bytes.as_ref() != Some(&bytes)
        {
            if bytes.len() <= 16_384
                && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes)
                && let Some(parsed) = parse_midi_pins_value(&val)
            {
                self.pins = parsed;
            }
            self.last_bytes = Some(bytes);
        }
        self.pins.clone()
    }
}

fn parse_midi_pins_value(value: &serde_json::Value) -> Option<[Option<ParsedPin>; 8]> {
    if value.is_null() {
        return Some(std::array::from_fn(|_| None));
    }
    let slots = value.get("slots")?.as_array()?;
    let colors = value.get("colors")?.as_array()?;
    if !matches!(slots.len(), 4 | 8) || slots.len() != colors.len() {
        return None;
    }
    let mut out: [Option<ParsedPin>; 8] = std::array::from_fn(|_| None);
    for i in 0..slots.len() {
        let color = colors[i].as_str()?;
        if color.len() != 7
            || !color.starts_with('#')
            || !color.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
        {
            return None;
        }
        if slots[i].is_null() {
            continue;
        }
        let address = slots[i].get("address")?.as_str()?;
        let path = slots[i].get("path")?.as_str()?;
        if address.is_empty() || path.is_empty() {
            return None;
        }
        out[i] = Some(ParsedPin {
            address: address.to_string(),
            path: path.to_string(),
            color: color.to_string(),
        });
    }
    Some(out)
}

fn split_lane_address(address: &str) -> (String, String) {
    if let Some((repo, name)) = address.split_once("/lane/") {
        return (repo.to_string(), name.to_string());
    }
    if let Some((repo, name)) = address.split_once('/') {
        return (repo.to_string(), name.to_string());
    }
    (String::new(), address.to_string())
}

async fn build_vp_state(
    lane_registry: Option<LaneRegistryHandle>,
    ui_state: &ScriptUiState,
    pins: &[Option<ParsedPin>; 8],
) -> vp_midi_script::VpState {
    let mut lane_map: HashMap<String, (String, String, bool)> = HashMap::new();
    if let Some(reg) = lane_registry {
        let map = reg.read().await;
        for lane in map.values().flatten() {
            let addr = lane.address.canonical();
            let needs_you = crate::roto_surface::needs_you(lane);
            lane_map.insert(
                addr,
                (
                    lane.address.repo.clone(),
                    lane.address.name.clone(),
                    needs_you,
                ),
            );
        }
    }

    let currents_set: HashSet<&str> = ui_state
        .currents
        .iter()
        .map(|c| c.address.as_str())
        .collect();

    let active_lane = ui_state.active_lane.clone();
    let pin_snapshots: [Option<vp_midi_script::PinSnapshot>; 8] = std::array::from_fn(|i| {
        pins[i].as_ref().map(|p| {
            let needs_you = lane_map
                .get(&p.address)
                .map(|(_, _, ny)| *ny)
                .unwrap_or(false);
            let present =
                lane_map.contains_key(&p.address) || currents_set.contains(p.address.as_str());
            vp_midi_script::PinSnapshot {
                slot: (i + 1) as u8,
                address: p.address.clone(),
                path: p.path.clone(),
                color: p.color.clone(),
                present,
                active: active_lane.as_deref() == Some(p.address.as_str()),
                needs_you,
            }
        })
    });

    let lanes: Vec<vp_midi_script::LaneSnapshot> = if !ui_state.currents.is_empty() {
        ui_state
            .currents
            .iter()
            .map(|c| {
                let (repo, name, needs_you) =
                    lane_map.get(&c.address).cloned().unwrap_or_else(|| {
                        let (r, n) = split_lane_address(&c.address);
                        (r, n, false)
                    });
                vp_midi_script::LaneSnapshot {
                    address: c.address.clone(),
                    repo,
                    name,
                    active: active_lane.as_deref() == Some(c.address.as_str()),
                    needs_you,
                }
            })
            .collect()
    } else {
        let mut entries: Vec<_> = lane_map.into_iter().collect();
        entries.sort_by(|a, b| {
            a.1.0
                .cmp(&b.1.0)
                .then_with(|| {
                    let a_sub = a.1.1 != "lead" && a.1.1 != "root";
                    let b_sub = b.1.1 != "lead" && b.1.1 != "root";
                    a_sub.cmp(&b_sub)
                })
                .then_with(|| a.1.1.cmp(&b.1.1))
        });
        entries
            .into_iter()
            .map(
                |(address, (repo, name, needs_you))| vp_midi_script::LaneSnapshot {
                    active: active_lane.as_deref() == Some(address.as_str()),
                    address,
                    repo,
                    name,
                    needs_you,
                },
            )
            .collect()
    };

    vp_midi_script::VpState {
        active_lane,
        pins: pin_snapshots,
        lanes,
        editor: ui_state.editor.clone(),
    }
}

/// 入力リスナーが持つ実行時ディスパッチャ。
///
/// 毎メッセージでスクリプト有無を再確認するため、lease 中に `~/.config/vp/midi/<gear>.luau` を
/// 追加・削除しても再接続なしで Script ⇄ Legacy を無停止で切り替えられる。
struct DynamicInputHandler {
    legacy_parser: Option<Box<dyn GearInput + Send>>,
}

/// port 不在のときの開き直し方。
///
/// CoreMIDI 通知 thread（`coremidi_notify`）が居れば、lnx-server が lease で作った仮想 port は
/// 数百 ms で列挙に現れる（2026-10-14 実測 ~600ms）。その隙間を吸うだけの短い backoff。
#[derive(Clone, Copy, Debug)]
struct RetryPolicy {
    first: Duration,
    max: Duration,
    give_up_after: Duration,
}

const LISTENER_RETRY: RetryPolicy = RetryPolicy {
    first: Duration::from_millis(100),
    max: Duration::from_secs(2),
    give_up_after: Duration::from_secs(5),
};

/// input listener を張るのに要る持ち物一式（registry と listener task が clone して共有）。
#[derive(Clone)]
struct ListenerDeps {
    listeners: InputListeners,
    devices: Arc<RwLock<HashMap<String, ConnectedDevice>>>,
    event_bus: Arc<EventBus>,
    access: Arc<std::sync::RwLock<crate::midi_access::MidiAccess>>,
    script_host: Arc<std::sync::Mutex<vp_midi_script::MidiScriptHost>>,
    script_ui_state: Arc<std::sync::RwLock<ScriptUiState>>,
    pins_cache: Arc<std::sync::Mutex<MidiPinsCache>>,
    lane_registry: Arc<std::sync::RwLock<Option<LaneRegistryHandle>>>,
    /// 受信 SysEx のタップ（`(native_port_name, raw_sysex_bytes)`）
    sysex_tx: tokio::sync::broadcast::Sender<(String, Vec<u8>)>,
    opener: PortOpener,
    retry: RetryPolicy,
}

impl ListenerDeps {
    fn gear_for_port(&self, port_name: &str) -> Option<(String, String)> {
        self.access
            .read()
            .expect("MIDI access poisoned")
            .gear_for_port(port_name)
            .or_else(|| {
                port_name
                    .to_ascii_lowercase()
                    .contains("nanokontrol")
                    .then(|| ("nanokontrol".to_string(), "nanokontrol".to_string()))
            })
    }

    fn is_port_supported(&self, port_name: &str) -> bool {
        if let Some((gear_id, profile_id)) = self.gear_for_port(port_name)
            && self
                .script_host
                .lock()
                .expect("script host poisoned")
                .has_script(&gear_id, &profile_id)
        {
            return true;
        }
        create_device_input(port_name).is_some()
    }

    fn create_dynamic_handler(&self, port_name: &str) -> Option<DynamicInputHandler> {
        if !self.is_port_supported(port_name) {
            return None;
        }
        Some(DynamicInputHandler {
            legacy_parser: create_device_input(port_name),
        })
    }

    async fn snapshot_vp_state(&self) -> vp_midi_script::VpState {
        let lane_reg = self
            .lane_registry
            .read()
            .expect("lane_registry lock poisoned")
            .clone();
        let ui_state = self
            .script_ui_state
            .read()
            .expect("script_ui_state lock poisoned")
            .clone();
        let pins = self
            .pins_cache
            .lock()
            .expect("pins_cache lock poisoned")
            .refresh();
        build_vp_state(lane_reg, &ui_state, &pins).await
    }
}

/// parser または Luau スクリプト対応 device の input listener を冪等に張る。
///
/// - **lnx が貸与した port だけ**に張る（`MidiAccess` に無い = 張らない）。ここが gate の要
/// - ROTO も MIDI-mode の input-only listener（DAW handshake / output は無し）
/// - 生存中の listener が既に居れば no-op（二重接続の防止）。**開き直し中の task も
///   同じ map に入る**ので、再試行中に ensure が重なっても 2 本目は立たない
/// - port がまだ列挙に無ければ短い backoff で開き直す（[`RetryPolicy`]）。lease が変わる /
///   release で map から外されたら（= abort）そこで止まる
async fn ensure_input_listener(deps: &ListenerDeps, port_name: &str) {
    // 許可表の更新・旧 task の join と直列化する。待機前に native 名を控えない。
    let mut map = deps.listeners.write().await;
    let Some(native_name) = deps
        .access
        .read()
        .expect("MIDI access poisoned")
        .input(port_name)
    else {
        return;
    };
    let Some(handler) = deps.create_dynamic_handler(port_name) else {
        // parser もスクリプトも無し = VP が最初から掴まない機材（unsupported）。通常の状態なので静か
        return;
    };
    if let Some(handle) = map.get(&native_name)
        && !handle.is_finished()
    {
        return;
    }
    let connected = Arc::new(AtomicBool::new(false));
    let task = tokio::spawn(run_input_listener(
        deps.clone(),
        native_name.clone(),
        port_name.to_string(),
        handler,
        connected.clone(),
    ));
    map.insert(native_name, InputListener { task, connected });
}

/// 抜線通知の物理名を MidiAccess で解決し、再接続より先に旧接続を解放する。
async fn stop_input_listener(deps: &ListenerDeps, port_name: &str) {
    let mut map = deps.listeners.write().await;
    let native = deps
        .access
        .read()
        .expect("MIDI access poisoned")
        .input(port_name);
    if let Some(listener) = native.and_then(|name| map.remove(&name)) {
        listener.abort();
        let _ = listener.task.await;
    }
}

/// 開き直しの完了・断念を既存の device delta に載せ、GUI の取得台数も追随させる。
async fn publish_listener_hold_state(
    deps: &ListenerDeps,
    port_name: &str,
    held: bool,
    reason: &str,
) {
    let devices = deps.devices.read().await;
    let Some(device) = devices.get(port_name) else {
        return;
    };
    deps.event_bus
        .emit(
            CapabilityEvent::new("devices.device_connected", "devices").with_payload(
                &serde_json::json!({
                    "port_name": port_name,
                    "has_input": device.has_input,
                    "has_output": device.has_output,
                    "held": held,
                    "hold_reason": reason,
                }),
            ),
        )
        .await;
}

/// listener task 本体: port を開く（不在なら backoff で開き直す）→ parse / script 実行して EventBus に emit。
async fn run_input_listener(
    deps: ListenerDeps,
    native_name: String,
    event_name: String,
    mut handler: DynamicInputHandler,
    connected: Arc<AtomicBool>,
) {
    publish_listener_hold_state(&deps, &event_name, false, "connecting").await;
    let started = Instant::now();
    let mut delay = deps.retry.first;
    let mut attempts = 0u32;
    let mut opened = loop {
        // 開き直しの合間に状況が変わっていたら取りやめる（abort が届く前の窓を塞ぐ）
        let still_ours = deps
            .access
            .read()
            .expect("MIDI access poisoned")
            .permits_input(&native_name);
        if !still_ours {
            tracing::info!("🧲 input listener 取りやめ（lease 変更 / 解放）: {native_name}");
            return;
        }
        attempts += 1;
        match (deps.opener)(&native_name) {
            Ok(opened) => break opened,
            Err(OpenError::Midir(e)) => {
                tracing::warn!("🧲 input listener 接続失敗（midir error）: {native_name}: {e}");
                publish_listener_hold_state(&deps, &event_name, false, "idle").await;
                return;
            }
            Err(OpenError::NotFound { listed, candidates }) => {
                if started.elapsed() >= deps.retry.give_up_after {
                    tracing::warn!(
                        "🧲 input listener 接続失敗（port 不在、{attempts} 回 / {:?} 試して断念）: \
                         {native_name} — 列挙 {listed} ports、仮想 port 候補: {candidates:?}",
                        started.elapsed()
                    );
                    publish_listener_hold_state(&deps, &event_name, false, "idle").await;
                    return;
                }
                tracing::debug!(
                    "🧲 input listener 待機（port 不在、{attempts} 回目、{delay:?} 後に再試行）: \
                     {native_name}"
                );
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(deps.retry.max);
            }
        }
    };

    connected.store(true, Ordering::Release);
    publish_listener_hold_state(&deps, &event_name, true, "listener").await;
    tracing::info!("🧲 input listener started: {}", event_name);

    while let Some(msg) = opened.rx.recv().await {
        // SysEx は全リスナー共通でタップ配信する（`vp midi nanokontrol` 等の LNX 経由 SysEx 対話用）
        if msg.first() == Some(&0xF0) {
            let _ = deps.sysex_tx.send((native_name.clone(), msg.clone()));
        }
        // スクリプト配置の動的追加・削除に無停止追随する（Script 優先、未配置時は Legacy へフォールバック）
        let script_gear = deps
            .gear_for_port(&event_name)
            .filter(|(gear_id, profile_id)| {
                deps.script_host
                    .lock()
                    .expect("script host poisoned")
                    .has_script(gear_id, profile_id)
            });
        if let Some((gear_id, profile_id)) = script_gear {
            let state = deps.snapshot_vp_state().await;
            let actions = deps
                .script_host
                .lock()
                .expect("script host poisoned")
                .on_midi(&gear_id, &profile_id, &msg, &state);
            for action in actions {
                tracing::debug!(
                    "🧲 script action from {} ({}): {:?}",
                    event_name,
                    gear_id,
                    action
                );
                let cap_event = CapabilityEvent::new("devices.script_action", "devices")
                    .with_payload(&serde_json::json!({
                        "port_name": event_name,
                        "action": action,
                    }));
                deps.event_bus.emit(cap_event).await;
            }
        } else if let Some(parser) = handler.legacy_parser.as_mut()
            && let Some(event) = parser.parse(&msg)
        {
            tracing::debug!("🧲 control event from {}: {:?}", event_name, event);
            let cap_event = CapabilityEvent::new("devices.control_event", "devices").with_payload(
                &serde_json::json!({
                    "port_name": event_name,
                    "event": event,
                }),
            );
            deps.event_bus.emit(cap_event).await;
        }
    }

    drop(opened);
    connected.store(false, Ordering::Release);
    publish_listener_hold_state(&deps, &event_name, false, "idle").await;
    tracing::info!("🧲 input listener stopped: {}", event_name);
}

/// midir で名前が完全一致する input port を開く（本番の [`PortOpener`]）。
fn open_midir_input(native_name: &str) -> Result<OpenedInput, OpenError> {
    crate::coremidi_notify::warn_if_not_started("input listener");
    let mut midi_in =
        midir::MidiInput::new("vp-devices-input").map_err(|e| OpenError::Midir(e.to_string()))?;
    // LNX 仮想ポート経由で SysEx 応答やスクリプト向け SysEx を受信するため Ignore::None が必須
    midi_in.ignore(midir::Ignore::None);
    let ports = midi_in.ports();
    let names: Vec<String> = ports
        .iter()
        .map(|p| midi_in.port_name(p).unwrap_or_default())
        .collect();
    let Some(port_idx) = names.iter().position(|n| n == native_name) else {
        return Err(OpenError::NotFound {
            listed: names.len(),
            candidates: names
                .into_iter()
                .filter(|n| n.starts_with("Lnx/"))
                .collect(),
        });
    };

    let (tx, rx) = mpsc::channel::<Vec<u8>>(256);
    // midir callback は別スレッドで走る → try_send で async 側へ bridge
    let connection = midi_in
        .connect(
            &ports[port_idx],
            "vp-devices-input",
            move |_timestamp, message, _| {
                let _ = tx.try_send(message.to_vec());
            },
            (),
        )
        .map_err(|e| OpenError::Midir(e.to_string()))?;
    Ok(OpenedInput {
        _conn: Box::new(connection),
        rx,
    })
}

// ─── DeviceRegistry struct ─────────────────────────────────────────

/// daemon の lane_registry（repo path_key → その repo の lanes）の購読 handle。SSOT は
/// RepoManagerCapability（`lane_registry_ref`）で、devices は読むだけ（ROTO surface の needs-you 照合）
pub(crate) type LaneRegistryHandle = Arc<RwLock<HashMap<String, Vec<crate::repo::lane::LaneInfo>>>>;

/// machine scope の機材 registry（DeviceRegistry 🧲）。
///
/// key = lnx が VP に貸与した port の displayName。登録元は lnx の snapshot だけ。
pub struct DeviceRegistry {
    /// lease 中の port を displayName で引く（listener task と共有）
    devices: Arc<RwLock<HashMap<String, ConnectedDevice>>>,
    /// 最後に配った lnx 上の機材要約（`devices.gears`。daemon-device 接続時の snapshot にも使う）
    gears: Vec<GearSummary>,
    /// daemon の lane_registry（repo path_key → lanes）の購読 handle。ROTO surface（`roto_surface`）が
    /// needs-you を読む。None = 未注入（test / 単体利用）。SSOT は RepoManagerCapability、ここは読むだけ
    lane_registry: Option<LaneRegistryHandle>,
    /// Capability event bus（接続/切断イベント配信用）
    event_bus: Arc<EventBus>,
    /// input listener 管理（native port 名 → listener task）
    input_listeners: InputListeners,
    /// listener を張る持ち物一式（`input_listeners` / `midi_access` と同じ Arc を指す）
    listener_deps: ListenerDeps,
    /// フィードバック方向（LE-19）の出力接続（port displayName → output conn）。
    /// 必要時に開き、send 失敗で捨てて次回再接続する（X-Touch / LPD8 / ROTO の LED — ROTO は lease 中に
    /// service が作る仮想 port だけ、`roto_surface`）
    outputs: Arc<tokio::sync::Mutex<HashMap<String, midir::MidiOutputConnection>>>,
    /// テスト用の出力シンク（本番は None）
    output_override: Option<OutputSender>,
    /// LPD8 pad LED の shadow（RGB 一括 sysex は全 pad 分を持つため差分計算に要る）
    lpd8_profile: Arc<tokio::sync::Mutex<crate::gear_profile::lpd8::Lpd8Profile>>,
    /// 前回 apply した feedback（section 単位の dedupe — 変わらない sysex を機材に投げない）
    last_feedback: Arc<tokio::sync::Mutex<crate::daemon::protocol::FleetFeedback>>,
    pub(crate) midi_access: Arc<std::sync::RwLock<crate::midi_access::MidiAccess>>,
    pub(crate) midi_snapshot: Option<lnx_client::Snapshot>,
    pub(crate) midi_client: Option<Arc<lnx_client::Client>>,
    pub(crate) midi_error: Option<String>,
    /// Luau MIDI スクリプトランタイム（ホットリロード + LED reconciler）
    script_host: Arc<std::sync::Mutex<vp_midi_script::MidiScriptHost>>,
    /// 前面 Window の `active_lane` / `currents`（`FleetFeedback` 経由で更新）
    script_ui_state: Arc<std::sync::RwLock<ScriptUiState>>,
    /// `ListenerDeps` と共有する `lane_registry` ハンドル
    lane_registry_shared: Arc<std::sync::RwLock<Option<LaneRegistryHandle>>>,
    /// 受信 SysEx タップ（`vp midi nanokontrol` が LNX lease 入力から応答を購読する）
    sysex_tx: tokio::sync::broadcast::Sender<(String, Vec<u8>)>,
    /// 並行した `devices/midi-nanokontrol` 呼び出しの SysEx フレーム混線を防ぐ直列化ロック
    sysex_op_lock: Arc<tokio::sync::Mutex<()>>,
    /// state ディレクトリ（バックアップ保存先・`midi-pins.json` 読み込み元）
    state_dir: std::path::PathBuf,
}

impl DeviceRegistry {
    /// 空の registry で構築
    pub fn new(event_bus: Arc<EventBus>) -> Self {
        Self::with_dirs(
            event_bus,
            vp_midi_script::default_scripts_dir(),
            vp_paths::vp_state_dir(),
        )
    }

    /// スクリプト配置先と state ディレクトリを明示して構築（テスト隔離用）
    pub(crate) fn with_dirs(
        event_bus: Arc<EventBus>,
        scripts_dir: std::path::PathBuf,
        state_dir: std::path::PathBuf,
    ) -> Self {
        let input_listeners: InputListeners = Arc::new(RwLock::new(HashMap::new()));
        let devices = Arc::new(RwLock::new(HashMap::new()));
        let midi_access: Arc<std::sync::RwLock<crate::midi_access::MidiAccess>> =
            Arc::new(std::sync::RwLock::new(Default::default()));
        let script_host = Arc::new(std::sync::Mutex::new(vp_midi_script::MidiScriptHost::new(
            scripts_dir,
        )));
        let script_ui_state = Arc::new(std::sync::RwLock::new(ScriptUiState::default()));
        let pins_cache = Arc::new(std::sync::Mutex::new(MidiPinsCache::new(&state_dir)));
        let lane_registry_shared = Arc::new(std::sync::RwLock::new(None));
        let (sysex_tx, _) = tokio::sync::broadcast::channel(64);
        let listener_deps = ListenerDeps {
            listeners: Arc::clone(&input_listeners),
            devices: Arc::clone(&devices),
            event_bus: Arc::clone(&event_bus),
            access: Arc::clone(&midi_access),
            script_host: Arc::clone(&script_host),
            script_ui_state: Arc::clone(&script_ui_state),
            pins_cache: Arc::clone(&pins_cache),
            lane_registry: Arc::clone(&lane_registry_shared),
            sysex_tx: sysex_tx.clone(),
            opener: Arc::new(open_midir_input),
            retry: LISTENER_RETRY,
        };
        Self {
            devices,
            gears: Vec::new(),
            lane_registry: None,
            event_bus,
            input_listeners,
            listener_deps,
            outputs: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            output_override: None,
            lpd8_profile: Arc::new(tokio::sync::Mutex::new(Default::default())),
            last_feedback: Arc::new(tokio::sync::Mutex::new(Default::default())),
            midi_access,
            midi_snapshot: None,
            midi_client: None,
            midi_error: None,
            script_host,
            script_ui_state,
            lane_registry_shared,
            sysex_tx,
            sysex_op_lock: Arc::new(tokio::sync::Mutex::new(())),
            state_dir,
        }
    }

    /// フィードバック方向（LE-19）: 場の状態を機材の出力面に写す。
    ///
    /// 送り手（webview）が throttle + diff 済みだが、section 単位でもう一段 dedupe する
    /// （knob だけ動いた frame で pad の RGB 一括 sysex を再送しない）。
    /// 出力接続は必要時に開き、send 失敗で捨てて次回再接続（hot-unplug 耐性）。
    pub async fn apply_feedback(&self, fb: &crate::daemon::protocol::FleetFeedback) {
        // UI の active_lane / currents / editor は純粋なメモリ状態（ハードウェア I/O なし）なので、
        // lease が無い間も最新値へ追従させ、次に lease を得た時に古い Lane が点灯するのを防ぐ。
        {
            let mut ui = self
                .script_ui_state
                .write()
                .expect("script_ui_state lock poisoned");
            ui.active_lane = fb.active_lane.clone();
            ui.currents = fb.currents.clone();
            ui.editor = fb.editor.clone();
        }
        // 出力は lnx が貸与した仮想 port にしか送らない（`send_output_checked` が MidiAccess で弾く）。
        let mut last = self.last_feedback.lock().await;

        // X-Touch fader 1（index 0）= t の表示。transition 無し（None）は動かさない
        if fb.fader != last.fader
            && let Some(t) = fb.fader
        {
            let msg = crate::gear_profile::xtouch::fader_position(0, t);
            self.send_output("X-Touch INT", &[msg]).await;
        }

        // LPD8 pad RGB: Scene slot の filled 状態（filled = 琥珀 / empty = 消灯）
        if fb.pads != last.pads && !fb.pads.is_empty() {
            let msgs = {
                use crate::gear_profile::GearProfile;
                let mut profile = self.lpd8_profile.lock().await;
                let mut msgs: Vec<Vec<u8>> = Vec::new();
                for pad in fb.pads.iter().filter(|p| p.index < 8) {
                    let color = if let Some([r, g, b]) = pad.color {
                        crate::gear_profile::Rgb::new(r, g, b)
                    } else if pad.filled {
                        crate::gear_profile::Rgb::new(255, 180, 40)
                    } else {
                        crate::gear_profile::Rgb::new(0, 0, 0)
                    };
                    // project_track は shadow 更新 + LED 一括 sysex を返す — 最後の 1 回分で足りる
                    msgs = profile.project_track(pad.index, "", color, false);
                }
                msgs
            };
            self.send_output("LPD8", &msgs).await;
        }

        let script_state_changed = fb.active_lane != last.active_lane
            || fb.currents != last.currents
            || fb.editor != last.editor;

        *last = fb.clone();
        drop(last);

        if script_state_changed {
            self.project_script_leds().await;
        }
    }

    /// アクティブな LNX lease を持つ全スクリプト対象機材の `render_leds` → `LedReconciler` を回し、
    /// 差分 MIDI バイト列を出力仮想ポートへ送出する。
    ///
    /// ホット追加された `.luau` ファイルがあれば、すでに lease 済みの入力ポートにもリスナーを自動確保する。
    pub(crate) async fn project_script_leds(&self) {
        let owned = self
            .midi_access
            .read()
            .expect("MIDI access poisoned")
            .owned
            .clone();
        if owned.is_empty() {
            return;
        }
        let state = self.listener_deps.snapshot_vp_state().await;
        let mut ensured_any = false;

        for ports in owned {
            let has_script = {
                let mut host = self.script_host.lock().expect("script host poisoned");
                if host.has_script(&ports.device_id, &ports.profile_id) {
                    true
                } else {
                    host.evict_gear(&ports.device_id);
                    false
                }
            };
            if !has_script {
                continue;
            }
            // 新規 `.luau` 配置で未知機材が対象になった場合、既存 lease にリスナーを自動確保
            for native_in in &ports.inputs {
                let needs_listener = {
                    let map = self.input_listeners.read().await;
                    map.get(native_in).is_none_or(InputListener::is_finished)
                };
                if needs_listener
                    && let Some((_, physical)) = native_in.split_once(" | ")
                    && !physical.is_empty()
                {
                    ensure_input_listener(&self.listener_deps, physical).await;
                    ensured_any = true;
                }
            }
            let ready = !ports.outputs.is_empty();
            let msgs = self
                .script_host
                .lock()
                .expect("script host poisoned")
                .render_leds(&ports.device_id, &ports.profile_id, ready, &state);
            if let Some(out_port) = ports.outputs.first()
                && !msgs.is_empty()
                && let Err(err) = self.send_output_checked(out_port, &msgs).await
            {
                // CoreMIDI の仮想出力ポート出現待ち（~600ms）や一時的な送信失敗で LED 初期投影を
                // 取りこぼさないよう reconciler をリセットし、次の 200ms tick で全件再送させる。
                tracing::debug!(
                    "🧲 script LED output retry scheduled ({}): {}",
                    ports.device_id,
                    err
                );
                self.script_host
                    .lock()
                    .expect("script host poisoned")
                    .reset_leds(&ports.device_id);
            }
        }
        if ensured_any {
            self.republish_hold_state().await;
        }
    }

    /// 出力接続を必要時に開いて送る。send 失敗は接続を捨てる（次回再接続）。
    /// port は displayName の部分一致（複数候補は "INT" 優先 — X-Touch INT/EXT の別）
    pub(crate) async fn send_output(&self, pattern: &str, msgs: &[Vec<u8>]) {
        if let Err(err) = self.send_output_checked(pattern, msgs).await {
            tracing::debug!("🧲 feedback output skip ({pattern}): {err}");
        }
    }

    /// LNX lease 仮想出力ポートへ送信し、失敗を Err で返す（SysEx 対話用）。
    pub(crate) async fn send_output_checked(
        &self,
        pattern: &str,
        msgs: &[Vec<u8>],
    ) -> Result<(), String> {
        if msgs.is_empty() {
            return Ok(());
        }
        let native_name = self
            .midi_access
            .read()
            .expect("MIDI access poisoned")
            .output(pattern)
            .ok_or_else(|| format!("LNX 出力ポートが lease されていません: {pattern}"))?;
        send_to_owned_output(
            &self.outputs,
            self.output_override.as_ref(),
            &native_name,
            msgs,
        )
        .await
    }

    /// この port を VP が今**掴んでいるか**と、その理由（Devices pane の計器表示用）。
    ///
    /// | reason | 意味 |
    /// |---|---|
    /// | `"listener"` | 掴んでいる |
    /// | `"connecting"` | 仮想 port の接続待ち |
    /// | `"unsupported"` | VP に parser / スクリプトが無い機材（最初から掴んでいない） |
    /// | `"idle"` | lease が無い / listener が止まっている |
    ///
    /// `held == false` の `device_connected` は vp-app 側で ROTO の押しっぱなし解除
    /// （`vp:midi-unavailable`）の合図にもなる。
    pub async fn hold_state(&self, port_name: &str) -> (bool, &'static str) {
        if !self.listener_deps.is_port_supported(port_name) {
            return (false, "unsupported");
        }
        let Some(native_name) = self
            .midi_access
            .read()
            .expect("MIDI access poisoned")
            .input(port_name)
        else {
            return (false, "idle");
        };
        let listeners = self.input_listeners.read().await;
        match listeners.get(&native_name).filter(|h| !h.is_finished()) {
            Some(listener) if listener.connected.load(Ordering::Acquire) => (true, "listener"),
            Some(_) => (false, "connecting"),
            None => (false, "idle"),
        }
    }

    /// 登録中の全 device について `device_connected` を**現在の hold 状態つきで**撃ち直す。
    ///
    /// lease が変わった瞬間に購読側（vp-app）を追随させるための再配信。event は port_name で
    /// 冪等に畳まれる（daemon-device bridge の snapshot と同じ性質）ので、重複しても害はない。
    async fn republish_hold_state(&self) {
        let entries: Vec<(String, bool, bool)> = {
            let devs = self.devices.read().await;
            devs.values()
                .map(|d| (d.port_name.clone(), d.has_input, d.has_output))
                .collect()
        };
        for (port_name, has_input, has_output) in entries {
            let (held, reason) = self.hold_state(&port_name).await;
            let event = CapabilityEvent::new("devices.device_connected", "devices").with_payload(
                &serde_json::json!({
                    "port_name": port_name,
                    "has_input": has_input,
                    "has_output": has_output,
                    "held": held,
                    "hold_reason": reason,
                }),
            );
            self.event_bus.emit(event).await;
        }
    }

    /// 握っている MIDI port を全部離す（daemon 終了時、lnx task を join した後に呼ぶ）。
    ///
    /// 先に許可表（`MidiAccess`）を空にする — 以降の ensure / 出力は lease 無しとして弾かれ、
    /// 開き直し中の listener も次の確認で取りやめる。
    pub(crate) async fn release_fleet(&mut self) {
        self.midi_access
            .write()
            .expect("MIDI access poisoned")
            .replace(vec![]);
        // ① input listener（device ごとに 1 本の CoreMIDI input 接続）
        let handles: Vec<_> = self
            .input_listeners
            .write()
            .await
            .drain()
            .map(|(_, h)| h)
            .collect();
        let aborted = handles.len();
        for handle in &handles {
            handle.abort();
        }
        for handle in handles {
            let _ = handle.task.await;
        }
        // ② feedback で開いた output 接続（drop = port を離す）
        let outputs = {
            let mut map = self.outputs.lock().await;
            let n = map.len();
            map.clear();
            n
        };
        // ③ Luau スクリプトの LED 投影キャッシュとボタン保持状態をリセット
        self.script_host
            .lock()
            .expect("script host poisoned")
            .reset_all();
        tracing::info!(
            "🧲 MIDI port を解放しました（input {} / output {}）",
            aborted,
            outputs
        );
    }

    /// devices registry の read handle
    pub fn devices(&self) -> &Arc<RwLock<HashMap<String, ConnectedDevice>>> {
        &self.devices
    }

    /// daemon の lane_registry を繋ぐ（assemble 時に 1 回）。ROTO surface の needs-you 照合に使う
    pub(crate) fn set_lane_registry(&mut self, handle: LaneRegistryHandle) {
        *self
            .lane_registry_shared
            .write()
            .expect("lane_registry lock poisoned") = Some(handle.clone());
        self.lane_registry = Some(handle);
    }

    /// lane_registry の購読 handle（未注入なら None）
    pub(crate) fn lane_registry(&self) -> Option<LaneRegistryHandle> {
        self.lane_registry.clone()
    }

    /// event bus の read handle
    pub fn event_bus(&self) -> &Arc<EventBus> {
        &self.event_bus
    }

    /// Revoke ports first, then join old listeners before acknowledging release.
    pub(crate) async fn apply_midi_snapshot(&mut self, snapshot: Option<lnx_client::Snapshot>) {
        use crate::midi_access::OwnedPorts;
        let owned = snapshot
            .as_ref()
            .map(|s| {
                s.gears
                    .iter()
                    .filter(|d| is_own_active_lease(&d.state, &s.session_id))
                    .map(|d| OwnedPorts {
                        device_id: d.state.gear_id.clone(),
                        profile_id: d.state.profile_id.clone(),
                        lease: d.state.lease.as_ref().unwrap().token.clone(),
                        inputs: d.native_ports.inputs.clone(),
                        outputs: d.native_ports.outputs.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        // 許可表の入れ替えから旧接続の解放まで、新しい ensure を待たせる。
        let mut listeners = self.input_listeners.write().await;
        let (revoked_ports, released_gears): (HashSet<String>, Vec<String>) = {
            let mut access = self.midi_access.write().expect("MIDI access poisoned");
            let previous = access.owned.clone();
            let released = access.replace(owned);
            let ports = previous
                .into_iter()
                .filter(|ports| released.contains(&ports.device_id))
                .flat_map(|ports| ports.inputs.into_iter().chain(ports.outputs))
                .collect();
            (ports, released)
        };
        let old: Vec<_> = listeners
            .keys()
            .filter(|name| {
                revoked_ports.contains(*name)
                    || !self
                        .midi_access
                        .read()
                        .expect("MIDI access poisoned")
                        .permits_input(name)
            })
            .cloned()
            .collect();
        let handles: Vec<_> = old
            .iter()
            .filter_map(|name| listeners.remove(name))
            .collect();
        for handle in &handles {
            handle.abort();
        }
        for handle in handles {
            let _ = handle.task.await;
        }
        drop(listeners);
        // 旧 listener の join 完了後に VM 状態と LED reconciler をリセットする
        // （終了直前の in-flight MIDI 入力がリセット済み VM の held 状態を汚すレースを防止）
        if !released_gears.is_empty() {
            let mut host = self.script_host.lock().expect("script host poisoned");
            for gear_id in &released_gears {
                host.reset_gear(gear_id);
            }
        }
        self.outputs.lock().await.retain(|name, _| {
            !revoked_ports.contains(name)
                && self
                    .midi_access
                    .read()
                    .expect("MIDI access poisoned")
                    .permits_output(name)
        });
        // Publish the interruption before reopening, even if a new lease reuses
        // the same port name. A held PTT must not survive the input stream reset.
        if !revoked_ports.is_empty() {
            self.republish_hold_state().await;
        }
        let changed =
            self.midi_snapshot.as_ref().map(|s| &s.gears) != snapshot.as_ref().map(|s| &s.gears);
        let previous_ports = snapshot_ports(self.midi_snapshot.as_ref());
        let next_ports = snapshot_ports(snapshot.as_ref());
        self.midi_snapshot = snapshot;
        if changed {
            *self.last_feedback.lock().await = Default::default();
            *self.lpd8_profile.lock().await = Default::default();
            // lnx の snapshot が registry の唯一の登録元。貸与の増減で listener を張る / 畳む。
            for name in previous_ports
                .keys()
                .filter(|name| !next_ports.contains_key(*name))
            {
                self.report_device_disconnected(name).await;
            }
            for (name, (input, output)) in &next_ports {
                self.report_device_connected(name, *input, *output).await;
            }
            let names: Vec<_> = self
                .devices
                .read()
                .await
                .values()
                .filter(|d| d.has_input)
                .map(|d| d.port_name.clone())
                .collect();
            for name in names {
                ensure_input_listener(&self.listener_deps, &name).await;
            }
            self.republish_hold_state().await;
            self.project_script_leds().await;
        }
        self.publish_gears().await;
    }

    /// lnx 上の機材要約（sidebar の台数 badge）。daemon-device 接続時の snapshot 用。
    pub fn gears(&self) -> &[GearSummary] {
        &self.gears
    }

    /// 機材要約が変わった時だけ `devices.gears` を配る（`present` / `held` の変化だけを見る）。
    async fn publish_gears(&mut self) {
        let next = gear_summaries(self.midi_snapshot.as_ref());
        if next == self.gears {
            return;
        }
        self.gears = next;
        let event = CapabilityEvent::new("devices.gears", "devices")
            .with_payload(&serde_json::json!({ "gears": self.gears }));
        self.event_bus.emit(event).await;
    }

    pub fn midi_service_status(&self) -> serde_json::Value {
        let known_gears: Vec<(String, String)> = self
            .midi_snapshot
            .as_ref()
            .map(|s| {
                s.gears
                    .iter()
                    .map(|g| (g.state.gear_id.clone(), g.state.profile_id.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let (supported_gears, scripts, scripts_dir) = {
            let mut host = self.script_host.lock().expect("script host poisoned");
            let supported = host.supported_gears(&known_gears);
            let summaries = host.status_summaries(&known_gears);
            let dir = host.scripts_dir().display().to_string();
            (supported, summaries, dir)
        };
        serde_json::json!({
            // 互換用の定数（全体スイッチは撤去済み）。旧 vp-app は boolean の `enabled` が無いと
            // この状態応答を RPC エラー扱いにするので、daemon だけ先に更新されても Devices が止まらないよう残す。
            // 新 vp-app は `false` の時だけ旧 daemon の版ズレとして読む。
            "enabled": true,
            "connected": self.midi_client.is_some(),
            "error": self.midi_error,
            "snapshot": self.midi_snapshot,
            "supported_gears": supported_gears,
            "scripts": scripts,
            "scripts_dir": scripts_dir,
        })
    }

    // ─── registry 更新（登録元は apply_midi_snapshot だけ）──────

    /// 貸与された port を registry に反映し、新規なら EventBus に emit する。
    ///
    /// 冪等: 同じ port の再登録は HashMap 上書きのみで重複 event を出さない（`is_new` gate）。
    async fn report_device_connected(&self, port_name: &str, has_input: bool, has_output: bool) {
        if port_name.starts_with("Lnx/") {
            return;
        }
        let is_new = {
            let mut devs = self.devices.write().await;
            let is_new = !devs.contains_key(port_name);
            devs.insert(
                port_name.to_string(),
                ConnectedDevice {
                    port_name: port_name.to_string(),
                    has_input,
                    has_output,
                    connected_at: Instant::now(),
                },
            );
            is_new
        };
        // input listener は is_new と独立に冪等 ensure（再報告 = 再接続の機会。
        // registry 更新だけで listener を張り忘れる取り残しの再発防止）
        //
        // ⚠️ **emit より先に張る**。逆順にすると `hold_state` が listener を見つけられず、
        // 初回配信の計器が必ず「掴んでいない」になる（次の hot-plug まで直らない）。
        if has_input {
            ensure_input_listener(&self.listener_deps, port_name).await;
        }
        if is_new {
            tracing::info!("🧲 device connected (lnx lease): {}", port_name);
            let (held, reason) = self.hold_state(port_name).await;
            let event = CapabilityEvent::new("devices.device_connected", "devices").with_payload(
                &serde_json::json!({
                    "port_name": port_name,
                    "has_input": has_input,
                    "has_output": has_output,
                    "held": held,
                    "hold_reason": reason,
                }),
            );
            self.event_bus.emit(event).await;
        }
    }

    /// 貸与が外れた port を registry から外し、存在した場合のみ EventBus に emit する。
    async fn report_device_disconnected(&self, port_name: &str) {
        // input listener は registry の有無と独立に畳む（経路の欠けに対する防御）
        stop_input_listener(&self.listener_deps, port_name).await;
        let existed = self.devices.write().await.remove(port_name).is_some();
        if existed {
            tracing::info!("🧲 device disconnected (lnx lease): {}", port_name);
            let event = CapabilityEvent::new("devices.device_disconnected", "devices")
                .with_payload(&serde_json::json!({ "port_name": port_name }));
            self.event_bus.emit(event).await;
        }
    }
}

// ─── LNX 経由出力 / nanoKONTROL2 SysEx トランスポート ─────────

/// LNX 仮想出力ポートへメッセージ列を送信する（物理ポートには絶対に接続しない）。
async fn send_to_owned_output(
    outputs: &Arc<tokio::sync::Mutex<HashMap<String, midir::MidiOutputConnection>>>,
    output_override: Option<&OutputSender>,
    native_name: &str,
    msgs: &[Vec<u8>],
) -> Result<(), String> {
    if let Some(sink) = output_override {
        for msg in msgs {
            sink(native_name, msg)?;
        }
        return Ok(());
    }
    let mut map = outputs.lock().await;
    if !map.contains_key(native_name) {
        match open_output(native_name) {
            Some(conn) => {
                map.insert(native_name.to_string(), conn);
                tracing::info!("🧲 feedback output opened: {}", native_name);
            }
            None => {
                return Err(format!("仮想 MIDI 出力ポートを開けません: {native_name}"));
            }
        }
    }
    if let Some(conn) = map.get_mut(native_name) {
        for msg in msgs {
            if let Err(e) = conn.send(msg) {
                tracing::warn!(
                    "🧲 feedback send 失敗 — 接続を捨てて次回再接続: {}",
                    native_name
                );
                map.remove(native_name);
                return Err(format!("MIDI 出力送信失敗 ({native_name}): {e}"));
            }
        }
    }
    Ok(())
}

struct RegistrySysexTransport {
    outputs: Arc<tokio::sync::Mutex<HashMap<String, midir::MidiOutputConnection>>>,
    output_override: Option<OutputSender>,
    midi_access: Arc<std::sync::RwLock<crate::midi_access::MidiAccess>>,
    input_native: String,
    output_native: String,
    rx: tokio::sync::broadcast::Receiver<(String, Vec<u8>)>,
}

#[async_trait::async_trait]
impl crate::nanokontrol_sysex::SysexTransport for RegistrySysexTransport {
    async fn send(&self, bytes: &[u8]) -> anyhow::Result<()> {
        let permitted = self
            .midi_access
            .read()
            .expect("MIDI access poisoned")
            .permits_output(&self.output_native);
        anyhow::ensure!(
            permitted,
            "nanoKONTROL2 の LNX lease が失われました（{}）",
            self.output_native
        );
        send_to_owned_output(
            &self.outputs,
            self.output_override.as_ref(),
            &self.output_native,
            &[bytes.to_vec()],
        )
        .await
        .map_err(|e| anyhow::anyhow!(e))
    }

    async fn recv(&mut self, timeout: Duration) -> Option<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.checked_duration_since(Instant::now())?;
            if rem.is_zero() {
                return None;
            }
            match tokio::time::timeout(rem, self.rx.recv()).await {
                Ok(Ok((port, bytes))) if port == self.input_native => return Some(bytes),
                Ok(Ok(_)) => continue,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => return None,
                Err(_) => return None,
            }
        }
    }
}

/// daemon-control `"devices/midi-nanokontrol"` の実体。
///
/// LNX が `vp-daemon` に貸与している `Lnx/vp/...` 仮想ポート経由のみで KORG SysEx を送受信する。
/// 物理 CoreMIDI ポートは一切開かない。ロック保持による snapshot 更新遅延を避けるため、
/// SysEx 往復中は `DeviceRegistry` の RwLock を解放する。
pub async fn run_nanokontrol_sysex(
    registry: &Arc<RwLock<DeviceRegistry>>,
    payload: &serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let op = payload
        .get("op")
        .and_then(|v| v.as_str())
        .unwrap_or("status");

    let (
        gear_id,
        input_native,
        output_native,
        connected,
        outputs,
        output_override,
        midi_access,
        sysex_tx,
        sysex_op_lock,
        state_dir,
    ) = {
        let reg = registry.read().await;
        let owned = {
            let access = reg.midi_access.read().expect("MIDI access poisoned");
            access
                .owned
                .iter()
                .find(|p| p.device_id == "nanokontrol" || p.profile_id == "nanokontrol")
                .cloned()
        }
        .ok_or_else(|| {
            anyhow::anyhow!(
                "nanoKONTROL2 のアクティブな LNX lease が見つかりません（接続と Devices UI の「使用 ON」を確認してください）"
            )
        })?;
        let input_native = owned.inputs.first().cloned().ok_or_else(|| {
            anyhow::anyhow!("nanoKONTROL2 の LNX 入力ポートが lease されていません")
        })?;
        let output_native = owned.outputs.first().cloned().ok_or_else(|| {
            anyhow::anyhow!("nanoKONTROL2 の LNX 出力ポートが lease されていません")
        })?;
        let connected = {
            let map = reg.input_listeners.read().await;
            map.get(&input_native)
                .filter(|h| !h.is_finished())
                .map(|h| Arc::clone(&h.connected))
        }
        .ok_or_else(|| {
            anyhow::anyhow!(
                "nanoKONTROL2 の入力リスナーが稼働していません（接続状態を確認してください）"
            )
        })?;
        (
            owned.device_id,
            input_native,
            output_native,
            connected,
            Arc::clone(&reg.outputs),
            reg.output_override.clone(),
            Arc::clone(&reg.midi_access),
            reg.sysex_tx.clone(),
            Arc::clone(&reg.sysex_op_lock),
            reg.state_dir.clone(),
        )
    };

    // DeviceRegistry の RwLock を解放した状態で、接続完了待ちと SysEx 往復を直列化する。
    // ⚠️ subscribe は必ず sysex_op_lock 取得と接続待ちの「後」に行う — 先に購読すると
    // 先行する並行呼び出しの SysEx 応答が受信キューに溜まり、後続呼び出しが古い応答を誤読する。
    let _op_guard = sysex_op_lock.lock().await;
    let wait_deadline = Instant::now() + Duration::from_secs(1);
    while !connected.load(Ordering::Acquire) && Instant::now() < wait_deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    anyhow::ensure!(
        connected.load(Ordering::Acquire),
        "nanoKONTROL2 の入力リスナーがまだ接続完了していません"
    );
    let rx = sysex_tx.subscribe();

    let mut transport = RegistrySysexTransport {
        outputs,
        output_override,
        midi_access,
        input_native,
        output_native,
        rx,
    };

    match op {
        "status" => {
            let status = crate::nanokontrol_sysex::read_scene_status(&mut transport).await?;
            Ok(serde_json::to_value(status)?)
        }
        "led_mode" => {
            let mode_str = payload
                .get("mode")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow::anyhow!("mode を指定してください（external | internal）"))?;
            let target = crate::nanokontrol_sysex::LedMode::parse_str(mode_str)?;
            let backup_dir = state_dir.join("backup");
            let res =
                crate::nanokontrol_sysex::set_led_mode(&mut transport, target, &backup_dir).await?;
            // LED Mode 変更直後に reconciler をリセットして即時 LED 投影し、選択中 Lane の S ボタンを即点灯させる
            {
                let reg = registry.read().await;
                reg.script_host
                    .lock()
                    .expect("script host poisoned")
                    .reset_leds(&gear_id);
                reg.project_script_leds().await;
            }
            Ok(serde_json::to_value(res)?)
        }
        other => anyhow::bail!("未知の op です: '{other}'（status | led_mode）"),
    }
}

// ─── Service impl ──────────────────────────────────────────

impl Service for DeviceRegistry {
    fn actor_name(&self) -> &str {
        "devices"
    }

    fn layer_scope(&self) -> LayerScope {
        LayerScope::Machine
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

// ─── tests ─────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn new_creates_empty_registry() {
        let bus = Arc::new(EventBus::new());
        let devices = DeviceRegistry::new(bus);
        assert_eq!(devices.device_count().await, 0);
    }

    #[test]
    fn service_impl_correct() {
        let bus = Arc::new(EventBus::new());
        let devices = DeviceRegistry::new(bus);
        assert_eq!(devices.actor_name(), "devices");
        assert_eq!(devices.layer_scope(), LayerScope::Machine);
    }

    // ─── registry 更新（lnx lease 由来）──────────────────

    #[tokio::test]
    async fn report_device_connected_updates_registry_idempotently() {
        let bus = Arc::new(EventBus::new());
        let devices = DeviceRegistry::new(bus);

        devices
            .report_device_connected("X-Touch Compact", true, true)
            .await;
        assert_eq!(devices.device_count().await, 1);

        // 同一 port の再登録（同じ snapshot の再適用）は重複しない
        devices
            .report_device_connected("X-Touch Compact", true, true)
            .await;
        assert_eq!(devices.device_count().await, 1);

        // 別 device を足すと増える
        devices
            .report_device_connected("LPD8 mk2", true, false)
            .await;
        assert_eq!(devices.device_count().await, 2);
    }

    #[tokio::test]
    async fn report_device_disconnected_removes_from_registry() {
        let bus = Arc::new(EventBus::new());
        let devices = DeviceRegistry::new(bus);

        devices.report_device_connected("ROTO", true, true).await;
        assert_eq!(devices.device_count().await, 1);

        devices.report_device_disconnected("ROTO").await;
        assert_eq!(devices.device_count().await, 0);

        // 未知 device の切断報告は no-op（panic しない）
        devices.report_device_disconnected("Unknown").await;
        assert_eq!(devices.device_count().await, 0);
    }

    #[test]
    fn service_supports_downcast() {
        let bus = Arc::new(EventBus::new());
        let devices = DeviceRegistry::new(bus);
        let service: &dyn Service = &devices;
        let downcast = service.as_any().downcast_ref::<DeviceRegistry>();
        assert!(downcast.is_some());
    }

    // ─── create_device_input factory ──────────────────

    #[test]
    fn factory_creates_fleet_parsers() {
        // レガシー Rust パーサーの 3 台（ROTO / X-Touch / LPD8）。nanoKONTROL2 は Luau スクリプト経路へ移行
        assert!(create_device_input("MIDI9 Roto Control").is_some());
        assert!(create_device_input("Roto").is_some());
        assert!(create_device_input("X-Touch Compact").is_some());
        assert!(create_device_input("LPD8 mk2").is_some());
        assert!(create_device_input("nanoKONTROL2 SLIDER/KNOB").is_none());
    }

    #[tokio::test]
    async fn nanokontrol_routes_through_luau_script_for_input_and_led_projection() {
        let scripts_dir = tempfile::tempdir().unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            state_dir.path().join("midi-pins.json"),
            serde_json::json!({
                "slots": [
                    {"path": "/repos/vp", "address": "vp/lane/lead"},
                    null,
                    {"path": "/repos/vp", "address": "vp/lane/sub"},
                    null, null, null, null, null
                ],
                "colors": [
                    "#44c2b5", "#639af5", "#b78aee", "#f0b45a",
                    "#c4d655", "#ef7b72", "#6fcf7e", "#e47ac9"
                ],
                "dimGain": 0.25
            })
            .to_string(),
        )
        .unwrap();

        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(32);
        let in_rx = Arc::new(std::sync::Mutex::new(Some(in_rx)));
        type CapturedOutputs = Vec<(String, Vec<u8>)>;
        let sent_outputs: Arc<std::sync::Mutex<CapturedOutputs>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink_log = Arc::clone(&sent_outputs);

        let mut registry = DeviceRegistry::with_dirs(
            Arc::new(EventBus::new()),
            scripts_dir.path().to_path_buf(),
            state_dir.path().to_path_buf(),
        );
        registry.listener_deps.opener = Arc::new(move |_| {
            let rx = in_rx.lock().unwrap().take().expect("single open");
            Ok(OpenedInput {
                _conn: Box::new(()),
                rx,
            })
        });
        registry.output_override = Some(Arc::new(move |port, bytes| {
            sink_log
                .lock()
                .unwrap()
                .push((port.to_string(), bytes.to_vec()));
            Ok(())
        }));

        let mut events = crate::capability::eventbus::FilteredSubscription::new(
            registry
                .event_bus
                .subscribe("nk-script-test", "devices.script_action")
                .await,
        );

        let snapshot: lnx_client::Snapshot = serde_json::from_value(serde_json::json!({
            "sequence": 1,
            "protocol_version": 1,
            "server_epoch": "test",
            "session_id": "session",
            "gears": [{
                "gear_id": "nanokontrol",
                "profile_id": "nanokontrol",
                "name": "nanoKONTROL2",
                "present": true,
                "assignment": {"client_id": "vp", "revision": 1, "expected": true},
                "phase": "active",
                "lease": {"session_id": "session", "token": "tok-1"},
                "controls": [],
                "native_ports": {
                    "inputs": ["Lnx/vp/1/1 | nanoKONTROL2 SLIDER/KNOB"],
                    "outputs": ["Lnx/vp/1/2 | nanoKONTROL2 CTRL"]
                }
            }]
        }))
        .unwrap();
        registry.apply_midi_snapshot(Some(snapshot)).await;

        // 1. 入力 CC32 (S1 press) → devices.script_action { type: "select_pin", slot: 1 }
        in_tx.send(vec![0xB0, 32, 127]).await.unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev.event_type, "devices.script_action");
        assert_eq!(ev.payload["port_name"], "nanoKONTROL2 SLIDER/KNOB");
        assert_eq!(
            ev.payload["action"],
            serde_json::json!({"type": "select_pin", "slot": 1})
        );

        // 2. 入力 CC0 (Fader 1 max) → set_pane_share (0-based pane_index=0)
        in_tx.send(vec![0xB0, 0, 127]).await.unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ev.payload["action"],
            serde_json::json!({"type": "set_pane_share", "pane_index": 0, "share": 1.0})
        );

        // 3. FleetFeedback で active_lane が pin #1 になったら S1 (CC 32) のみ 127 が LNX 出力ポートへ送られる
        sent_outputs.lock().unwrap().clear();
        let fb = crate::daemon::protocol::FleetFeedback {
            active_lane: Some("vp/lane/lead".into()),
            currents: vec![crate::daemon::protocol::ScriptLaneRef {
                path: "/repos/vp".into(),
                address: "vp/lane/lead".into(),
            }],
            ..Default::default()
        };
        registry.apply_feedback(&fb).await;
        let out = sent_outputs.lock().unwrap().clone();
        assert_eq!(
            out,
            vec![(
                "Lnx/vp/1/2 | nanoKONTROL2 CTRL".to_string(),
                vec![0xB0, 32, 127]
            )]
        );

        // 4. active_lane が pin #3 に移ったら S1 消灯 + S3 点灯の差分 2 件だけ送られる
        sent_outputs.lock().unwrap().clear();
        let fb2 = crate::daemon::protocol::FleetFeedback {
            active_lane: Some("vp/lane/sub".into()),
            currents: fb.currents,
            ..Default::default()
        };
        registry.apply_feedback(&fb2).await;
        let out2 = sent_outputs.lock().unwrap().clone();
        assert_eq!(
            out2,
            vec![
                (
                    "Lnx/vp/1/2 | nanoKONTROL2 CTRL".to_string(),
                    vec![0xB0, 32, 0]
                ),
                (
                    "Lnx/vp/1/2 | nanoKONTROL2 CTRL".to_string(),
                    vec![0xB0, 34, 127]
                ),
            ]
        );

        // 4b. editor だけが変わった feedback でも LED 投影が走る:
        //     Editor が開き 1/2 バンク → CYCLE (CC 46) と ▶▶ (CC 44) が点く（差分は key 順）
        sent_outputs.lock().unwrap().clear();
        let mut fb3 = fb2.clone();
        fb3.editor = vp_midi_script::EditorSnapshot {
            open: true,
            section: Some("THEME".into()),
            bank_index: 1,
            bank_count: 2,
            has_prev_bank: false,
            has_next_bank: true,
        };
        registry.apply_feedback(&fb3).await;
        let out3 = sent_outputs.lock().unwrap().clone();
        assert_eq!(
            out3,
            vec![
                (
                    "Lnx/vp/1/2 | nanoKONTROL2 CTRL".to_string(),
                    vec![0xB0, 44, 127]
                ),
                (
                    "Lnx/vp/1/2 | nanoKONTROL2 CTRL".to_string(),
                    vec![0xB0, 46, 127]
                ),
            ]
        );

        // 4c. Editor が開いている間はノブ 1 (CC 16) が set_editor_knob（slot は 1-based）
        in_tx.send(vec![0xB0, 16, 127]).await.unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ev.payload["action"],
            serde_json::json!({"type": "set_editor_knob", "slot": 1, "value": 1.0})
        );

        // 5. midi_service_status に supported_gears と scripts が含まれる
        let status = registry.midi_service_status();
        assert!(
            status["supported_gears"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "nanokontrol")
        );
        assert!(
            status["scripts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["gear_id"] == "nanokontrol" && s["source"] == "builtin")
        );

        registry.release_fleet().await;
    }

    #[tokio::test]
    async fn arbitrary_unknown_gear_with_user_luau_gets_listener_and_status() {
        let scripts_dir = tempfile::tempdir().unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            scripts_dir.path().join("zenith2.luau"),
            "function on_midi(msg, state, act)\n  if msg.kind == 'cc' and msg.cc == 7 then act:step_lane(1) end\nend\n",
        )
        .unwrap();

        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(16);
        let in_rx = Arc::new(std::sync::Mutex::new(Some(in_rx)));
        let mut registry = DeviceRegistry::with_dirs(
            Arc::new(EventBus::new()),
            scripts_dir.path().to_path_buf(),
            state_dir.path().to_path_buf(),
        );
        registry.listener_deps.opener = Arc::new(move |_| {
            let rx = in_rx.lock().unwrap().take().expect("single open");
            Ok(OpenedInput {
                _conn: Box::new(()),
                rx,
            })
        });
        let mut events = crate::capability::eventbus::FilteredSubscription::new(
            registry
                .event_bus
                .subscribe("zenith-test", "devices.script_action")
                .await,
        );

        let snapshot: lnx_client::Snapshot = serde_json::from_value(serde_json::json!({
            "sequence": 1,
            "protocol_version": 1,
            "server_epoch": "test",
            "session_id": "session",
            "gears": [{
                "gear_id": "zenith2",
                "profile_id": "zenith2",
                "name": "Zenith 2",
                "present": true,
                "assignment": {"client_id": "vp", "revision": 1, "expected": true},
                "phase": "active",
                "lease": {"session_id": "session", "token": "z1"},
                "controls": [],
                "native_ports": {
                    "inputs": ["Lnx/vp/z1/1 | Zenith 2 USB"],
                    "outputs": []
                }
            }]
        }))
        .unwrap();
        registry.apply_midi_snapshot(Some(snapshot)).await;

        assert_ne!(registry.hold_state("Zenith 2 USB").await.1, "unsupported");
        in_tx.send(vec![0xB0, 7, 100]).await.unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ev.payload["action"],
            serde_json::json!({"type": "step_lane", "delta": 1})
        );

        let status = registry.midi_service_status();
        assert!(
            status["supported_gears"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "zenith2")
        );
        registry.release_fleet().await;
    }

    #[tokio::test]
    async fn run_nanokontrol_sysex_uses_lnx_ports_only_and_reprojects_leds_after_write() {
        use crate::nanokontrol_sysex::{
            SCENE_DUMP_SYSEX_LEN, SCENE_UNPACKED_LEN, UNIVERSAL_DEVICE_INQUIRY, build_scene_dump,
            parse_scene_dump, scene_dump_request, scene_write_request,
        };

        let scripts_dir = tempfile::tempdir().unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            state_dir.path().join("midi-pins.json"),
            serde_json::json!({
                "slots": [{"path": "/repos/vp", "address": "vp/lane/lead"}, null, null, null, null, null, null, null],
                "colors": ["#44c2b5", "#639af5", "#b78aee", "#f0b45a", "#c4d655", "#ef7b72", "#6fcf7e", "#e47ac9"],
                "dimGain": 0.25
            })
            .to_string(),
        )
        .unwrap();

        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(32);
        let in_rx = Arc::new(std::sync::Mutex::new(Some(in_rx)));
        let mock_scene = Arc::new(std::sync::Mutex::new([0u8; SCENE_UNPACKED_LEN]));
        let led_messages: Arc<std::sync::Mutex<Vec<Vec<u8>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));

        let mut registry = DeviceRegistry::with_dirs(
            Arc::new(EventBus::new()),
            scripts_dir.path().to_path_buf(),
            state_dir.path().to_path_buf(),
        );
        registry.listener_deps.opener = Arc::new(move |_| {
            let rx = in_rx.lock().unwrap().take().expect("single open");
            Ok(OpenedInput {
                _conn: Box::new(()),
                rx,
            })
        });

        let responder_tx = in_tx.clone();
        let responder_scene = Arc::clone(&mock_scene);
        let led_log = Arc::clone(&led_messages);
        registry.output_override = Some(Arc::new(move |port, bytes| {
            assert!(
                port.starts_with("Lnx/vp/"),
                "must use LNX virtual port only: {port}"
            );
            if bytes == UNIVERSAL_DEVICE_INQUIRY {
                let _ = responder_tx.try_send(vec![
                    0xF0, 0x7E, 0x00, 0x06, 0x02, 0x42, 0x13, 0x01, 0x00, 0x00, 1, 0, 1, 0, 0xF7,
                ]);
            } else if bytes == scene_dump_request(0).as_slice() {
                let sc = *responder_scene.lock().unwrap();
                let _ = responder_tx.try_send(build_scene_dump(0, &sc));
            } else if bytes.len() == SCENE_DUMP_SYSEX_LEN {
                let parsed = parse_scene_dump(0, bytes).unwrap();
                *responder_scene.lock().unwrap() = parsed;
                let _ = responder_tx.try_send(vec![
                    0xF0, 0x42, 0x40, 0x00, 0x01, 0x13, 0x00, 0x5F, 0x23, 0x00, 0xF7,
                ]);
            } else if bytes == scene_write_request(0).as_slice() {
                let _ = responder_tx.try_send(vec![
                    0xF0, 0x42, 0x40, 0x00, 0x01, 0x13, 0x00, 0x5F, 0x21, 0x00, 0xF7,
                ]);
            } else {
                led_log.lock().unwrap().push(bytes.to_vec());
            }
            Ok(())
        }));

        let snapshot: lnx_client::Snapshot = serde_json::from_value(serde_json::json!({
            "sequence": 1, "protocol_version": 1, "server_epoch": "test", "session_id": "session",
            "gears": [{
                "gear_id": "nanokontrol", "profile_id": "nanokontrol", "name": "nanoKONTROL2",
                "present": true, "assignment": {"client_id": "vp", "revision": 1, "expected": true},
                "phase": "active", "lease": {"session_id": "session", "token": "t1"},
                "controls": [],
                "native_ports": {
                    "inputs": ["Lnx/vp/t1/1 | nanoKONTROL2 SLIDER/KNOB"],
                    "outputs": ["Lnx/vp/t1/2 | nanoKONTROL2 CTRL"]
                }
            }]
        }))
        .unwrap();
        registry.apply_midi_snapshot(Some(snapshot)).await;
        registry
            .apply_feedback(&crate::daemon::protocol::FleetFeedback {
                active_lane: Some("vp/lane/lead".into()),
                ..Default::default()
            })
            .await;

        let shared = Arc::new(RwLock::new(registry));
        led_messages.lock().unwrap().clear();

        let resp = run_nanokontrol_sysex(
            &shared,
            &serde_json::json!({"op": "led_mode", "mode": "external"}),
        )
        .await
        .expect("led_mode external succeeds via LNX");
        assert_eq!(resp["changed"], true);
        assert_eq!(resp["current"], "external");
        assert_eq!(mock_scene.lock().unwrap()[2], 1);

        // 変更直後に reconciler リセット + 宣言した全 LED（S1〜S8 の 8 本 + CYCLE / ◀◀ / ▶▶）が即座に再投影される
        let leds = led_messages.lock().unwrap().clone();
        assert_eq!(leds.len(), 11);
        assert_eq!(leds[0], vec![0xB0, 32, 127]);

        // 並行した 2 回の SysEx 呼び出し（internal へ変更 + status 読み出し）が
        // 古い broadcast 応答を誤読せず直列に完了すること（Santa Round 2 回帰）
        let p1 = serde_json::json!({"op": "led_mode", "mode": "internal"});
        let p2 = serde_json::json!({"op": "status"});
        let (r1, r2) = tokio::join!(
            run_nanokontrol_sysex(&shared, &p1),
            run_nanokontrol_sysex(&shared, &p2)
        );
        let r1 = r1.expect("concurrent led_mode internal succeeds");
        let r2 = r2.expect("concurrent status succeeds");
        assert_eq!(r1["current"], "internal");
        assert_eq!(mock_scene.lock().unwrap()[2], 0);
        // どちらが先に lock を取っても、もう一方はフレッシュな応答を受け取る
        assert!(
            r2["led_mode"] == "internal" || r2["led_mode"] == "external",
            "status must decode a valid fresh scene dump: {r2}"
        );
        let final_status = run_nanokontrol_sysex(&shared, &serde_json::json!({"op": "status"}))
            .await
            .expect("final status succeeds");
        assert_eq!(final_status["led_mode"], "internal");

        shared.write().await.release_fleet().await;
    }

    #[tokio::test]
    async fn script_led_projection_retries_after_transient_output_port_failure() {
        let scripts_dir = tempfile::tempdir().unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            state_dir.path().join("midi-pins.json"),
            serde_json::json!({
                "slots": [{"path": "/repos/vp", "address": "vp/lane/lead"}, null, null, null, null, null, null, null],
                "colors": ["#44c2b5", "#639af5", "#b78aee", "#f0b45a", "#c4d655", "#ef7b72", "#6fcf7e", "#e47ac9"],
                "dimGain": 0.25
            })
            .to_string(),
        )
        .unwrap();

        let allow_output = Arc::new(AtomicBool::new(false));
        let allow_ref = Arc::clone(&allow_output);
        let delivered: Arc<std::sync::Mutex<Vec<Vec<u8>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let delivered_ref = Arc::clone(&delivered);

        let mut registry = DeviceRegistry::with_dirs(
            Arc::new(EventBus::new()),
            scripts_dir.path().to_path_buf(),
            state_dir.path().to_path_buf(),
        );
        registry.listener_deps.opener = appearing_opener(1).0;
        registry.output_override = Some(Arc::new(move |_port, bytes| {
            if !allow_ref.load(Ordering::SeqCst) {
                return Err("CoreMIDI 仮想出力ポート未出現".into());
            }
            delivered_ref.lock().unwrap().push(bytes.to_vec());
            Ok(())
        }));

        let snapshot: lnx_client::Snapshot = serde_json::from_value(serde_json::json!({
            "sequence": 1, "protocol_version": 1, "server_epoch": "test", "session_id": "session",
            "gears": [{
                "gear_id": "nanokontrol", "profile_id": "nanokontrol", "name": "nanoKONTROL2",
                "present": true, "assignment": {"client_id": "vp", "revision": 1, "expected": true},
                "phase": "active", "lease": {"session_id": "session", "token": "t1"},
                "controls": [],
                "native_ports": {
                    "inputs": ["Lnx/vp/t1/1 | nanoKONTROL2 SLIDER/KNOB"],
                    "outputs": ["Lnx/vp/t1/2 | nanoKONTROL2 CTRL"]
                }
            }]
        }))
        .unwrap();
        // 初回 projection は出力ポート未出現で失敗する
        registry.apply_midi_snapshot(Some(snapshot)).await;
        registry
            .apply_feedback(&crate::daemon::protocol::FleetFeedback {
                active_lane: Some("vp/lane/lead".into()),
                ..Default::default()
            })
            .await;
        assert!(delivered.lock().unwrap().is_empty());

        // 仮想出力ポート出現後の次回 tick で全 11 本（S1〜S8 + CYCLE / ◀◀ / ▶▶）が確実に投影される（取りこぼさない）
        allow_output.store(true, Ordering::SeqCst);
        registry.project_script_leds().await;
        let out = delivered.lock().unwrap().clone();
        assert_eq!(out.len(), 11);
        assert_eq!(out[0], vec![0xB0, 32, 127]);

        registry.release_fleet().await;
    }

    #[tokio::test]
    async fn live_listener_switches_between_legacy_and_script_on_file_add_and_remove() {
        let scripts_dir = tempfile::tempdir().unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(16);
        let in_rx = Arc::new(std::sync::Mutex::new(Some(in_rx)));

        let mut registry = DeviceRegistry::with_dirs(
            Arc::new(EventBus::new()),
            scripts_dir.path().to_path_buf(),
            state_dir.path().to_path_buf(),
        );
        registry.listener_deps.opener = Arc::new(move |_| {
            let rx = in_rx.lock().unwrap().take().expect("single open");
            Ok(OpenedInput {
                _conn: Box::new(()),
                rx,
            })
        });

        let mut control_events = crate::capability::eventbus::FilteredSubscription::new(
            registry
                .event_bus
                .subscribe("lpd8-legacy", "devices.control_event")
                .await,
        );
        let mut script_events = crate::capability::eventbus::FilteredSubscription::new(
            registry
                .event_bus
                .subscribe("lpd8-script", "devices.script_action")
                .await,
        );

        let snapshot: lnx_client::Snapshot = serde_json::from_value(serde_json::json!({
            "sequence": 1, "protocol_version": 1, "server_epoch": "test", "session_id": "session",
            "gears": [{
                "gear_id": "lpd8", "profile_id": "lpd8", "name": "LPD8 mk2",
                "present": true, "assignment": {"client_id": "vp", "revision": 1, "expected": true},
                "phase": "active", "lease": {"session_id": "session", "token": "l1"},
                "controls": [],
                "native_ports": {
                    "inputs": ["Lnx/vp/l1/1 | LPD8 mk2"],
                    "outputs": []
                }
            }]
        }))
        .unwrap();
        registry.apply_midi_snapshot(Some(snapshot)).await;

        // 1. .luau 未配置 → レガシー Lpd8Input が control_event を出す
        in_tx.send(vec![0x90, 36, 100]).await.unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(1), control_events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev.event_type, "devices.control_event");

        // 2. lease 中に lpd8.luau を配置 → 再接続なしで script_action へ切り替わる
        let script_path = scripts_dir.path().join("lpd8.luau");
        std::fs::write(
            &script_path,
            "function on_midi(msg, state, act)\n  if msg.kind == 'note_on' then act:select_pin(5) end\nend\n",
        )
        .unwrap();
        in_tx.send(vec![0x90, 36, 100]).await.unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(1), script_events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ev.payload["action"],
            serde_json::json!({"type": "select_pin", "slot": 5})
        );

        // 3. lpd8.luau を削除 → 再接続なしでレガシー control_event へ戻る
        std::fs::remove_file(&script_path).unwrap();
        in_tx.send(vec![0x90, 36, 100]).await.unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(1), control_events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev.event_type, "devices.control_event");

        registry.release_fleet().await;
    }

    #[test]
    fn factory_returns_none_for_unknown() {
        assert!(create_device_input("Unknown Device").is_none());
        assert!(create_device_input("KeyStage 61").is_none());
    }

    // ─── ensure_input_listener（3 経路共有の spawn 判定）──────

    /// test 用の持ち物一式。`opener` は「何回目で port が現れるか」を差し替える。
    fn test_deps(opener: PortOpener, native: &str) -> ListenerDeps {
        let mut access = crate::midi_access::MidiAccess::default();
        access.replace(vec![crate::midi_access::OwnedPorts {
            device_id: "lpd8".into(),
            profile_id: "lpd8".into(),
            lease: "a".into(),
            inputs: vec![native.into()],
            outputs: vec![],
        }]);
        let (sysex_tx, _) = tokio::sync::broadcast::channel(16);
        ListenerDeps {
            listeners: Arc::new(RwLock::new(HashMap::new())),
            devices: Arc::new(RwLock::new(HashMap::new())),
            event_bus: Arc::new(EventBus::new()),
            access: Arc::new(std::sync::RwLock::new(access)),
            script_host: Arc::new(std::sync::Mutex::new(vp_midi_script::MidiScriptHost::new(
                std::env::temp_dir().join("vp-midi-script-test-empty"),
            ))),
            script_ui_state: Arc::new(std::sync::RwLock::new(ScriptUiState::default())),
            pins_cache: Arc::new(std::sync::Mutex::new(MidiPinsCache::new(
                &std::env::temp_dir().join("vp-midi-script-test-empty"),
            ))),
            lane_registry: Arc::new(std::sync::RwLock::new(None)),
            sysex_tx,
            opener,
            // 実時間で回すので短く（形は本番と同じ: 倍々 → 上限 → 断念）
            retry: RetryPolicy {
                first: Duration::from_millis(5),
                max: Duration::from_millis(20),
                give_up_after: Duration::from_millis(400),
            },
        }
    }

    /// `appear_at` 回目の呼び出しで port が現れる opener。呼ばれた回数を数える。
    fn appearing_opener(appear_at: usize) -> (PortOpener, Arc<std::sync::atomic::AtomicUsize>) {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let opener: PortOpener = Arc::new(move |_name: &str| {
            let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
            if n >= appear_at {
                let (tx, rx) = mpsc::channel(8);
                // tx を接続代わりに保持（drop されないので listener は生き続ける）
                Ok(OpenedInput {
                    _conn: Box::new(tx),
                    rx,
                })
            } else {
                Err(OpenError::NotFound {
                    listed: 0,
                    candidates: vec![],
                })
            }
        });
        (opener, calls)
    }

    const NATIVE: &str = "Lnx/vp/a:1/42 | LPD8 mk2";

    // mem_1CfzdHyAdTrQu89kb7BAtm: 抜線と接続待ちを実機なしで再現する。
    fn listener_registry(opener: PortOpener) -> DeviceRegistry {
        let mut registry = DeviceRegistry::new(Arc::new(EventBus::new()));
        let deps = test_deps(opener, NATIVE);
        registry.input_listeners = deps.listeners.clone();
        registry.devices = deps.devices.clone();
        registry.midi_access = deps.access.clone();
        registry.event_bus = deps.event_bus.clone();
        registry.listener_deps = deps;
        registry
    }

    fn tracked_opener() -> (PortOpener, Arc<std::sync::atomic::AtomicUsize>) {
        struct Connection(Arc<std::sync::atomic::AtomicUsize>);
        impl Drop for Connection {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let live = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = live.clone();
        let opener: PortOpener = Arc::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = mpsc::channel(8);
            Ok(OpenedInput {
                _conn: Box::new((tx, Connection(count.clone()))),
                rx,
            })
        });
        (opener, live)
    }

    #[tokio::test]
    async fn snapshot_hotplug_registers_ports_and_reconnects_without_agent_reports() {
        // mem_1CgGt6gxJkCAeRMGg9LKRH: daemon starts empty, then lnx-server grants a device.
        let (opener, live) = tracked_opener();
        let mut registry = listener_registry(opener);
        registry.midi_access.write().unwrap().replace(vec![]);
        let snapshot = |present: bool, generation: u8| -> lnx_client::Snapshot {
            serde_json::from_value(serde_json::json!({
                "sequence":generation,"protocol_version":1,"server_epoch":"test","session_id":"session",
                "gears":[{"gear_id":"nanokontrol","profile_id":"nanokontrol","name":"nanoKONTROL2",
                    "present":present,"assignment":{"client_id":"vp","revision":1,"expected":true},
                    "phase":if present { "active" } else { "off" },
                    "lease":if present { serde_json::json!({"session_id":"session","token":generation.to_string()}) } else { serde_json::Value::Null },
                    "controls":[],"native_ports":{
                        "inputs":if present { vec![format!("Lnx/vp/{generation}/1 | nanoKONTROL2 SLIDER/KNOB")] } else { vec![] },
                        "outputs":if present { vec![format!("Lnx/vp/{generation}/2 | nanoKONTROL2 CTRL")] } else { vec![] }
                    }}]
            })).unwrap()
        };
        registry.apply_midi_snapshot(Some(snapshot(false, 0))).await;
        assert_eq!(registry.device_count().await, 0);
        for generation in [1, 2] {
            let connected = snapshot(true, generation);
            registry.apply_midi_snapshot(Some(connected.clone())).await;
            assert_eq!(
                registry.device_count().await,
                2,
                "snapshot alone registers IN and OUT"
            );
            tokio::time::timeout(Duration::from_secs(1), async {
                while live.load(Ordering::SeqCst) != 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(registry.hold_state("nanoKONTROL2 SLIDER/KNOB").await.0);
            registry.apply_midi_snapshot(Some(connected)).await;
            assert_eq!(
                registry.input_listeners.read().await.len(),
                1,
                "repeated snapshot is idempotent"
            );
            registry
                .apply_midi_snapshot(Some(snapshot(false, generation)))
                .await;
            assert_eq!(
                live.load(Ordering::SeqCst),
                0,
                "disconnect joins the old listener"
            );
            assert_eq!(
                registry.device_count().await,
                0,
                "disconnected ports leave the registry"
            );
        }
        let mut foreign = snapshot(true, 3);
        foreign.gears[0].state.lease.as_mut().unwrap().session_id = "other-client".into();
        registry.apply_midi_snapshot(Some(foreign)).await;
        assert_eq!(
            registry.device_count().await,
            0,
            "foreign leases do not register owned ports"
        );
        assert!(registry.input_listeners.read().await.is_empty());
        registry.apply_midi_snapshot(Some(snapshot(true, 4))).await;
        assert_eq!(registry.device_count().await, 2);
        registry.apply_midi_snapshot(None).await;
        assert_eq!(
            registry.device_count().await,
            0,
            "service loss clears its ports"
        );
        assert!(registry.input_listeners.read().await.is_empty());
    }

    #[tokio::test]
    async fn physical_disconnect_joins_virtual_listener_before_reconnect() {
        let (opener, live) = tracked_opener();
        let registry = listener_registry(opener);
        registry
            .report_device_connected("LPD8 mk2", true, false)
            .await;
        tokio::time::timeout(Duration::from_secs(1), async {
            while live.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        registry.report_device_disconnected("LPD8 mk2").await;
        assert!(
            registry.input_listeners.read().await.is_empty(),
            "物理名で仮想 listener を止める"
        );
        assert_eq!(
            live.load(Ordering::SeqCst),
            0,
            "切断報告が戻る前に接続を drop する"
        );
        registry
            .report_device_connected("LPD8 mk2", true, false)
            .await;
        tokio::time::timeout(Duration::from_secs(1), async {
            while live.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(registry.input_listeners.read().await.len(), 1);
        assert_eq!(live.load(Ordering::SeqCst), 1);
        registry.report_device_disconnected("LPD8 mk2").await;
        assert_eq!(live.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn ensure_resolves_lease_after_waiting_for_listener_map() {
        let (opener, _) = appearing_opener(1);
        let deps = test_deps(opener, NATIVE);
        let map = deps.listeners.write().await;
        let mut ensure = Box::pin(ensure_input_listener(&deps, "LPD8 mk2"));
        assert!(futures::poll!(ensure.as_mut()).is_pending());
        let next = "Lnx/vp/b:2/43 | LPD8 mk2";
        deps.access.write().unwrap().owned[0].inputs = vec![next.into()];
        drop(map);
        ensure.await;
        let map = deps.listeners.read().await;
        assert!(
            !map.contains_key(NATIVE),
            "待機中に失効した lease を map に戻さない"
        );
        assert!(map.contains_key(next));
        assert_eq!(map.len(), 1);
    }

    #[tokio::test]
    async fn lease_replacement_joins_old_listener_before_allowing_new_ensure() {
        let (opener, calls) = appearing_opener(1);
        let mut registry = listener_registry(opener);
        registry
            .report_device_connected("LPD8 mk2", true, false)
            .await;
        tokio::time::timeout(Duration::from_secs(1), async {
            while calls.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let deps = registry.listener_deps.clone();
        let next = "Lnx/vp/b:2/43 | LPD8 mk2";
        let snapshot = serde_json::from_value(serde_json::json!({
            "sequence":2,"protocol_version":1,"server_epoch":"test","session_id":"session",
            "gears":[{"gear_id":"lpd8","profile_id":"lpd8","name":"LPD8 mk2","present":true,
                "assignment":{"client_id":"vp","revision":1,"expected":true},"phase":"active",
                "lease":{"session_id":"session","token":"b"},"controls":[],
                "native_ports":{"inputs":[next],"outputs":[]}}]
        }))
        .unwrap();
        let mut apply = Box::pin(registry.apply_midi_snapshot(Some(snapshot)));
        assert!(futures::poll!(apply.as_mut()).is_pending());
        let mut ensure = Box::pin(ensure_input_listener(&deps, "LPD8 mk2"));
        assert!(
            futures::poll!(ensure.as_mut()).is_pending(),
            "旧接続の join が済むまで新接続を登録しない"
        );
        // ensure の lock 待ちも駆動し、snapshot 自身の ensure と合流させる。
        tokio::join!(apply, ensure);
        let map = deps.listeners.read().await;
        assert_eq!(map.len(), 1);
        assert!(map.contains_key(next));
        drop(map);
        registry.report_device_disconnected("LPD8 mk2").await;
    }

    #[tokio::test]
    async fn hold_state_distinguishes_retry_from_open_connection() {
        let (opener, calls) = appearing_opener(2);
        let registry = listener_registry(opener);
        let mut events = registry.event_bus.subscribe("hold-test", "devices.*").await;
        registry
            .report_device_connected("LPD8 mk2", true, false)
            .await;
        assert_eq!(registry.hold_state("LPD8 mk2").await, (false, "connecting"));
        tokio::time::timeout(Duration::from_secs(1), async {
            while calls.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(registry.hold_state("LPD8 mk2").await, (true, "listener"));
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let event = events.recv().await.unwrap();
                if event.payload["hold_reason"] == "listener" {
                    assert_eq!(event.payload["held"], true);
                    assert_eq!(event.payload["has_output"], false);
                    break;
                }
            }
        })
        .await
        .unwrap();
        registry.report_device_disconnected("LPD8 mk2").await;
        assert_eq!(registry.hold_state("LPD8 mk2").await, (false, "idle"));
    }

    #[tokio::test]
    async fn ensure_skips_unsupported_and_unowned_ports() {
        let (opener, calls) = appearing_opener(1);
        let deps = test_deps(opener, NATIVE);
        // parser 対象外 device と lease の無い ROTO は map に入らない
        ensure_input_listener(&deps, "Unknown Device").await;
        ensure_input_listener(&deps, "Roto-Control").await;
        assert!(deps.listeners.read().await.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    /// lease の直後は、仮想 port が通知で列挙に載るまで数百 ms の隙間がある
    /// （通知自体は `coremidi_notify` の run loop が受ける）。1 回で諦めず、現れるまで
    /// 開き直して listener を立てる。
    #[tokio::test]
    async fn listener_opens_once_port_appears_after_retries() {
        let (opener, calls) = appearing_opener(4);
        let deps = test_deps(opener, NATIVE);
        ensure_input_listener(&deps, "LPD8 mk2").await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 4, "3 回不在 → 4 回目で開く");
        let map = deps.listeners.read().await;
        let handle = map.get(NATIVE).expect("listener が map に居る");
        assert!(!handle.is_finished(), "開けた listener は生きている");
    }

    #[tokio::test]
    async fn retry_gives_up_after_deadline() {
        let (opener, calls) = appearing_opener(usize::MAX);
        let deps = test_deps(opener, NATIVE);
        ensure_input_listener(&deps, "LPD8 mk2").await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        let n = calls.load(Ordering::SeqCst);
        assert!(n > 1, "諦める前に開き直している（{n} 回）");
        assert!(
            deps.listeners.read().await[NATIVE].is_finished(),
            "期限を過ぎたら task は終わる（次の ensure で再挑戦できる）"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(calls.load(Ordering::SeqCst), n, "断念後は叩かない");
    }

    /// lease が変わったら古い名前の開き直しは止まる（新しい名前を別に張るのは ensure の仕事）。
    #[tokio::test]
    async fn retry_stops_when_lease_changes() {
        let (opener, calls) = appearing_opener(usize::MAX);
        let deps = test_deps(opener, NATIVE);
        ensure_input_listener(&deps, "LPD8 mk2").await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        deps.access
            .write()
            .unwrap()
            .replace(vec![crate::midi_access::OwnedPorts {
                device_id: "lpd8".into(),
                profile_id: "lpd8".into(),
                lease: "b".into(),
                inputs: vec!["Lnx/vp/b:2/43 | LPD8 mk2".into()],
                outputs: vec![],
            }]);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            deps.listeners.read().await[NATIVE].is_finished(),
            "古い lease の名前は追わない"
        );
        let n = calls.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(calls.load(Ordering::SeqCst), n);
    }

    /// 開き直し中に ensure が重なっても（snapshot の連続適用等）2 本目は立たない。
    #[tokio::test]
    async fn concurrent_ensure_does_not_double_spawn() {
        let (opener, calls) = appearing_opener(3);
        let deps = test_deps(opener, NATIVE);
        for _ in 0..5 {
            ensure_input_listener(&deps, "LPD8 mk2").await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        // 1 本の task だけが叩いている = 3 回目で開いて止まる（5 本なら 3 回を超える）
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(deps.listeners.read().await.len(), 1);
        // 開けた後の ensure も no-op
        ensure_input_listener(&deps, "LPD8 mk2").await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn registry_paths_do_not_panic_without_ports() {
        // 登録経路が listener ensure / abort を通っても実機不在で安全に流れる
        let bus = Arc::new(EventBus::new());
        let devices = DeviceRegistry::new(bus);
        devices
            .report_device_connected("X-Touch INT", true, true)
            .await;
        assert_eq!(devices.device_count().await, 1);
        devices.report_device_disconnected("X-Touch INT").await;
        assert_eq!(devices.device_count().await, 0);
    }

    // ─── gear 要約（sidebar の Devices badge）──────────────

    fn gear(id: &str, present: bool, phase: &str, session: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "gear_id": id, "profile_id": id, "name": id.to_uppercase(), "present": present,
            "assignment": {"client_id": "vp", "revision": 1, "expected": true},
            "phase": phase,
            "lease": session.map(|s| serde_json::json!({"session_id": s, "token": "t"})),
            "controls": [], "native_ports": {"inputs": [], "outputs": []}
        })
    }

    fn gears_snapshot(gears: Vec<serde_json::Value>) -> lnx_client::Snapshot {
        serde_json::from_value(serde_json::json!({
            "sequence": 1, "protocol_version": 1, "server_epoch": "test",
            "session_id": "mine", "gears": gears
        }))
        .unwrap()
    }

    /// held = 自分の session の active lease だけ。他アプリの lease / 解放中 / 未接続は held でない。
    #[test]
    fn gear_summaries_count_only_own_active_leases() {
        assert!(
            gear_summaries(None).is_empty(),
            "lnx 未接続は空（badge 非表示）"
        );
        let snapshot = gears_snapshot(vec![
            gear("roto", true, "active", Some("mine")),
            gear("lpd8", true, "active", Some("ladyland")),
            gear("nk2", true, "releasing", Some("mine")),
            gear("xtouch", false, "off", None),
        ]);
        let summary: Vec<(String, bool, bool)> = gear_summaries(Some(&snapshot))
            .into_iter()
            .map(|g| (g.gear_id, g.present, g.held))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("roto".into(), true, true),
                ("lpd8".into(), true, false),
                ("nk2".into(), true, false),
                ("xtouch".into(), false, false),
            ]
        );
    }

    /// 旧 vp-app（全体スイッチ撤去前）は `devices/midi-use` の状態応答に boolean の `enabled` を
    /// 要求し、無いと正常応答を RPC エラーとして捨てる。daemon だけ先に更新された時に Devices が
    /// 止まらないよう、互換のため常に `true` を返す（新 vp-app は `false` 以外を読まない）。
    #[test]
    fn midi_service_status_keeps_enabled_true_for_old_apps() {
        let registry = DeviceRegistry::new(Arc::new(EventBus::new()));
        let status = registry.midi_service_status();
        assert_eq!(status["enabled"], true);
        assert!(status["connected"].is_boolean());
        assert!(status["snapshot"].is_null());
    }

    /// `devices.gears` は要約が変わった時だけ配る。lnx を失ったら空で配り直す（badge を消す）。
    #[tokio::test]
    async fn gears_event_is_published_on_change_only() {
        let bus = Arc::new(EventBus::new());
        let mut registry = DeviceRegistry::new(Arc::clone(&bus));
        let mut sub = crate::capability::eventbus::FilteredSubscription::new(
            bus.subscribe("test-gears", "devices.gears").await,
        );
        async fn next(
            sub: &mut crate::capability::eventbus::FilteredSubscription,
        ) -> Option<serde_json::Value> {
            tokio::time::timeout(Duration::from_millis(50), sub.recv())
                .await
                .ok()
                .flatten()
                .map(|e| e.payload["gears"].clone())
        }
        let snapshot = gears_snapshot(vec![gear("xtouch", true, "off", None)]);
        registry.apply_midi_snapshot(Some(snapshot.clone())).await;
        assert_eq!(
            next(&mut sub).await,
            Some(
                serde_json::json!([{"gear_id":"xtouch","name":"XTOUCH","present":true,"held":false}])
            )
        );
        assert_eq!(registry.gears().len(), 1);
        registry.apply_midi_snapshot(Some(snapshot)).await;
        assert_eq!(next(&mut sub).await, None, "同じ要約は配り直さない");
        registry.apply_midi_snapshot(None).await;
        assert_eq!(
            next(&mut sub).await,
            Some(serde_json::json!([])),
            "lnx 喪失 = 空"
        );
        assert!(registry.gears().is_empty());
    }
}

#[cfg(test)]
impl DeviceRegistry {
    /// 登録中の port 数（test 用）
    async fn device_count(&self) -> usize {
        self.devices.read().await.len()
    }
}

#[cfg(test)]
mod midi_handoff_tests {
    use super::*;
    use crate::midi_access::OwnedPorts;
    #[tokio::test]
    async fn release_joins_only_revoked_device_tasks_before_acknowledgement() {
        let mut registry = DeviceRegistry::new(Arc::new(EventBus::new()));
        let port = |id: &str| format!("Lnx/vp/{id}/1 | {id}");
        registry.midi_access.write().unwrap().replace(
            ["roto", "lpd8"]
                .into_iter()
                .map(|id| OwnedPorts {
                    device_id: id.into(),
                    profile_id: id.into(),
                    lease: id.into(),
                    inputs: vec![port(id)],
                    outputs: vec![],
                })
                .collect(),
        );
        struct Released(Arc<AtomicBool>);
        impl Drop for Released {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let finished = Arc::new(AtomicBool::new(false));
        let signal = Released(finished.clone());
        registry.input_listeners.write().await.insert(
            port("roto"),
            InputListener {
                task: tokio::spawn(async move {
                    let _held = signal;
                    std::future::pending::<()>().await;
                }),
                connected: Arc::new(AtomicBool::new(true)),
            },
        );
        let keep = tokio::spawn(std::future::pending::<()>());
        registry.input_listeners.write().await.insert(
            port("lpd8"),
            InputListener {
                task: keep,
                connected: Arc::new(AtomicBool::new(true)),
            },
        );
        let snapshot: lnx_client::Snapshot = serde_json::from_value(serde_json::json!({
            "sequence":2,"protocol_version":1,"server_epoch":"test","session_id":"session",
            "gears":[{"gear_id":"lpd8","profile_id":"lpd8","name":"LPD8","present":true,
                "assignment":{"client_id":"vp","revision":1,"expected":true},"phase":"active",
                "lease":{"session_id":"session","token":"lpd8"},"controls":[],
                "native_ports":{"inputs":[port("lpd8")],"outputs":[]}}]
        }))
        .unwrap();
        registry.apply_midi_snapshot(Some(snapshot)).await;
        assert!(
            finished.load(Ordering::SeqCst),
            "ROTO connection dropped before acknowledgement"
        );
        assert!(
            !registry
                .input_listeners
                .read()
                .await
                .contains_key(&port("roto"))
        );
        assert!(!registry.input_listeners.read().await[&port("lpd8")].is_finished());
        registry.apply_midi_snapshot(None).await;
        assert!(registry.input_listeners.read().await.is_empty());
    }
}

#[cfg(test)]
mod roto_midi_tests {
    use super::*;
    use crate::gear_input::ControlEvent;

    #[test]
    fn roto_factory_accepts_only_vp_setup_buttons() {
        let mut input = create_device_input("Roto-Control").unwrap();
        for index in 0..8 {
            assert_eq!(
                input.parse(&[0xbf, 20 + index, 127]),
                Some(ControlEvent::Button {
                    index,
                    pressed: true
                })
            );
            assert_eq!(
                input.parse(&[0xbf, 20 + index, 0]),
                Some(ControlEvent::Button {
                    index,
                    pressed: false
                })
            );
        }
        for msg in [
            vec![0xb0, 20, 127],
            vec![0xb1, 20, 127],
            vec![0xbf, 28, 127],
            vec![0xbf, 52, 127],
            vec![0xbf, 44, 127],
            vec![0xbf, 20, 64],
            vec![0xbf, 20, 255],
            vec![0xbf, 20],
            vec![0xbf, 20, 127, 0],
            vec![0xf0, 0x00, 0x21, 0x37, 0xf7],
        ] {
            assert_eq!(input.parse(&msg), None, "not a VP setup button: {msg:?}");
        }
    }

    #[tokio::test]
    async fn roto_uses_owned_input_only_listener() {
        let native = "Lnx/vp/test/1 | Roto-Control";
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = calls.clone();
        let opened = Arc::new(tokio::sync::Notify::new());
        let opened_signal = opened.clone();
        let registry = DeviceRegistry::new(Arc::new(EventBus::new()));
        let mut deps = registry.listener_deps.clone();
        deps.access
            .write()
            .unwrap()
            .replace(vec![crate::midi_access::OwnedPorts {
                device_id: "roto".into(),
                profile_id: "roto".into(),
                lease: "test".into(),
                inputs: vec![native.into()],
                outputs: vec![],
            }]);
        deps.opener = Arc::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            opened_signal.notify_one();
            let (tx, rx) = mpsc::channel(8);
            Ok(OpenedInput {
                _conn: Box::new(tx),
                rx,
            })
        });
        ensure_input_listener(&deps, "Roto-Control").await;
        tokio::time::timeout(Duration::from_secs(1), opened.notified())
            .await
            .expect("input opened");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let mut handles = deps.listeners.write().await;
        let handle = handles
            .remove(native)
            .expect("ROTO uses the input-only listener");
        handle.abort();
        let _ = handle.task.await;
    }
}

#[cfg(test)]
mod roto_lifetime_tests {
    use super::*;
    use crate::midi_access::OwnedPorts;

    #[tokio::test]
    async fn lease_generation_change_closes_roto_even_when_port_name_is_reused() {
        let mut registry = DeviceRegistry::new(Arc::new(EventBus::new()));
        let name = "Lnx/vp/reused/1 | Roto-Control";
        let mut events = registry
            .event_bus
            .subscribe("roto-reset", "devices.device_connected")
            .await;
        registry.devices.write().await.insert(
            "Roto-Control".into(),
            ConnectedDevice {
                port_name: "Roto-Control".into(),
                has_input: true,
                has_output: false,
                connected_at: Instant::now(),
            },
        );
        registry
            .midi_access
            .write()
            .unwrap()
            .replace(vec![OwnedPorts {
                device_id: "roto".into(),
                profile_id: "roto".into(),
                lease: "old".into(),
                inputs: vec![name.into()],
                outputs: vec![],
            }]);
        let task = tokio::spawn(std::future::pending::<()>());
        let aborted = task.abort_handle();
        let old_at_open = aborted.clone();
        let order_events = Arc::new(std::sync::Mutex::new(
            registry
                .event_bus
                .subscribe("roto-open-order", "devices.device_connected")
                .await,
        ));
        registry.listener_deps.opener = Arc::new(move |_| {
            use futures::FutureExt;
            assert!(
                old_at_open.is_finished(),
                "old listener joined before opening its replacement"
            );
            let published = order_events
                .lock()
                .unwrap()
                .recv()
                .now_or_never()
                .flatten()
                .expect("stop notification was published before the port is opened");
            assert_eq!(published.payload["held"], false);
            let (tx, rx) = mpsc::channel(8);
            Ok(OpenedInput {
                _conn: Box::new(tx),
                rx,
            })
        });
        registry.input_listeners.write().await.insert(
            name.into(),
            InputListener {
                task,
                connected: Arc::new(AtomicBool::new(true)),
            },
        );
        let snapshot = serde_json::from_value(serde_json::json!({
            "sequence":2,"protocol_version":1,"server_epoch":"test","session_id":"session",
            "gears":[{"gear_id":"roto","profile_id":"roto","name":"Roto-Control","present":true,
                "assignment":{"client_id":"vp","revision":1,"expected":true},"phase":"active",
                "lease":{"session_id":"session","token":"new"},"controls":[],
                "native_ports":{"inputs":[name],"outputs":[]}}]
        }))
        .unwrap();
        let deps = registry.listener_deps.clone();
        let mut apply = Box::pin(registry.apply_midi_snapshot(Some(snapshot)));
        assert!(futures::poll!(apply.as_mut()).is_pending());
        let mut ensure = Box::pin(ensure_input_listener(&deps, "Roto-Control"));
        assert!(
            futures::poll!(ensure.as_mut()).is_pending(),
            "concurrent ensure waits for old task join"
        );
        tokio::join!(apply, ensure);
        assert!(
            aborted.is_finished(),
            "same port name does not extend a revoked lease"
        );
        let unavailable = events.recv().await.unwrap();
        assert_eq!(
            unavailable.payload["held"], false,
            "PTT stops before the replacement stream is acquired"
        );
        // #1219 publishes connecting=false before the opened listener=true event.
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let event = events.recv().await.unwrap();
                if event.payload["held"] == true {
                    assert_eq!(event.payload["hold_reason"], "listener");
                    break;
                }
            }
        })
        .await
        .expect("replacement listener acquired after the stop notification");
        registry.release_fleet().await;
    }

    /// 終了時の release は許可表ごと空にする — 遅れて届いた登録で ROTO を開き直さない。
    #[tokio::test]
    async fn shutdown_release_closes_the_acquisition_gate() {
        let mut registry = DeviceRegistry::new(Arc::new(EventBus::new()));
        registry
            .midi_access
            .write()
            .unwrap()
            .replace(vec![OwnedPorts {
                device_id: "roto".into(),
                profile_id: "roto".into(),
                lease: "1".into(),
                inputs: vec!["Lnx/vp/roto/1 | Roto-Control".into()],
                outputs: vec![],
            }]);
        registry.release_fleet().await;
        assert!(registry.midi_access.read().unwrap().owned.is_empty());
        registry
            .report_device_connected("Roto-Control", true, false)
            .await;
        assert!(
            registry.input_listeners.read().await.is_empty(),
            "shutdown cannot reopen ROTO from a late device report"
        );
    }
}
