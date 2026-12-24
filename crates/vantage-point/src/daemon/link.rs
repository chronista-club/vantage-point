//! creo-ui は値の clamp をしないので、範囲に収めるのはこの hub の責務。
//! `std::sync::Mutex` なのは lock を持ったまま await する箇所が無いため（`get` の待ちは lock の外）。
//! Controller peer（creo-inspector）へは「状態が変わった」を `state_seq`（watch）で、面の個々の
//! 出来事を controller ごとの mpsc で渡す。どちらも lock の外で受けるので、DaemonState の async
//! `RwLock` と lock が交差しない（hub_state の組み立ては `daemon::link_controller`）。

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

pub(crate) const LINK_VERSION: u64 = 1;

pub(crate) const VP_APP_ORIGIN: &str = "vp-asset://app";

/// MCP 側の outer timeout（5s）より短くする。server が client より長く待つと channel reset → 空振りリトライになる。
pub(crate) const GET_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    On,
    Off,
}

/// 面 → hub（creo-ui `LinkOutbound`）。Serialize は Controller への `surface_event.event` に使う。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "t", rename_all = "snake_case")]
pub(crate) enum Inbound {
    Hello {
        v: u64,
        app: String,
        surface: String,
    },
    Mode {
        mode: Mode,
    },
    Picking {
        active: bool,
    },
    Fields {
        fields: Vec<Value>,
    },
    Selection {
        selection: Option<Value>,
    },
    Values {
        values: serde_json::Map<String, Value>,
    },
    Set {
        id: String,
        value: Value,
    },
    Tree {
        nodes: Vec<Value>,
    },
}

/// hub → 面（creo-ui `LinkInbound`）。Deserialize は Controller の `surface_cmd.cmd` を読むため。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "t", rename_all = "snake_case")]
pub(crate) enum Outbound {
    Set {
        id: String,
        value: Value,
    },
    Mode {
        mode: Mode,
    },
    Get,
    Pick {
        active: bool,
    },
    /// `id` 無し = 全 field を initial へ（面の `parseInbound` は `id` の欠落と非空文字列だけを受ける）
    /// 存在して `null` / 空文字なら断る（面の `parseInbound` は捨てる形だが、`id` 無しと取り違えると全件 reset になる）
    Reset {
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_non_empty_string"
        )]
        id: Option<String>,
    },
    SelectNode {
        id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Rejection {
    /// listener が dual-stack で LAN からも届くため、loopback 以外はここで切る
    NotLoopback(SocketAddr),
    OriginNotAllowed(String),
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Rejection::NotLoopback(peer) => write!(f, "Editor Link is loopback-only (peer {peer})"),
            Rejection::OriginNotAllowed(origin) => {
                write!(f, "Editor Link does not accept Origin {origin}")
            }
        }
    }
}

/// Origin が無ければ通す（非ブラウザは付けないので loopback 判定だけで `vp` CLI と同じ信頼）。
pub(crate) fn admit(peer: SocketAddr, origin: Option<&str>) -> Result<(), Rejection> {
    if !is_loopback(peer.ip()) {
        return Err(Rejection::NotLoopback(peer));
    }
    match origin {
        None => Ok(()),
        Some(o) if origin_allowed(o) => Ok(()),
        Some(o) => Err(Rejection::OriginNotAllowed(o.to_string())),
    }
}

/// dual-stack listener は IPv4 client を v4-mapped `::ffff:127.x.x.x` で見せる。これを忘れると Chrome からの接続が全部落ちる。
pub(crate) fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// `null`（opaque origin）は sandbox iframe 等から誰でも名乗れるので通さない。
fn origin_allowed(origin: &str) -> bool {
    if origin == VP_APP_ORIGIN {
        return true;
    }
    let Some(host_port) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    if host_port.contains('/') {
        return false;
    }
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        match rest.find(']') {
            Some(end) => &rest[..end],
            None => return false,
        }
    } else {
        host_port.rsplit_once(':').map_or(host_port, |(h, _)| h)
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// `conn_id` は同じ `surface` id の再接続（reload）が古い接続の後始末に巻き込まれないための鍵。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Registration {
    pub(crate) conn_id: u64,
    pub(crate) surface: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LinkError {
    UnsupportedVersion(u64),
    NoSurface,
    UnknownSurface {
        target: String,
        available: Vec<String>,
    },
    /// host は知らない id を黙って捨てるので、ここで言う
    UnknownField {
        surface: String,
        id: String,
    },
    Timeout {
        surface: String,
    },
    SurfaceGone(String),
    /// Controller の `hello` に名札（`controller`）が無い
    MissingController,
    /// 面が `parseInbound` で黙って捨てる形（空の `id`）を hub で先に断る
    InvalidCommand(String),
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LinkError::UnsupportedVersion(v) => {
                write!(
                    f,
                    "unsupported Editor Link version {v} (hub speaks {LINK_VERSION})"
                )
            }
            LinkError::NoSurface => write!(
                f,
                "no editor surface is linked (open vp-app, or a creo-ui site with link enabled)"
            ),
            LinkError::UnknownSurface { target, available } => write!(
                f,
                "editor surface '{target}' is not linked (available: {})",
                if available.is_empty() {
                    "none".to_string()
                } else {
                    available.join(", ")
                }
            ),
            LinkError::UnknownField { surface, id } => {
                write!(f, "field '{id}' is not bound on surface {surface}")
            }
            LinkError::Timeout { surface } => write!(
                f,
                "surface {surface} did not answer `get` within {}s",
                GET_TIMEOUT.as_secs()
            ),
            LinkError::SurfaceGone(surface) => write!(f, "surface {surface} disconnected"),
            LinkError::MissingController => {
                write!(f, "controller hello needs a non-empty `controller` name")
            }
            LinkError::InvalidCommand(why) => write!(f, "invalid surface command: {why}"),
        }
    }
}

struct Surface {
    conn_id: u64,
    app: String,
    mode: Mode,
    /// v1 の面（picking bridge 無し）は送ってこないので false のまま
    picking: bool,
    fields: Vec<Value>,
    selection: Option<Value>,
    values: serde_json::Map<String, Value>,
    /// tree bridge 無しの面は送ってこないので空のまま。配列以外の `tree` は受信境界で捨てる（Controller 側の型を壊さない）
    tree: Vec<Value>,
    connected_at: Instant,
    editor_on_at: Option<Instant>,
    outbound: mpsc::UnboundedSender<Outbound>,
    snapshot_seq: watch::Sender<u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct SurfaceInfo {
    pub(crate) surface: String,
    pub(crate) app: String,
    pub(crate) mode: Mode,
    pub(crate) fields: usize,
    pub(crate) active: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Snapshot {
    pub(crate) surface: String,
    pub(crate) app: String,
    pub(crate) mode: Mode,
    pub(crate) fields: Vec<Value>,
    pub(crate) selection: Option<Value>,
    pub(crate) values: serde_json::Map<String, Value>,
}

/// creo-ui `LinkSurfaceSnapshot`。Controller の `hub_state.surfaces[]` の 1 要素。
#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct SurfaceSnapshot {
    pub(crate) surface: String,
    pub(crate) app: String,
    pub(crate) mode: Mode,
    pub(crate) picking: bool,
    pub(crate) fields: Vec<Value>,
    pub(crate) selection: Option<Value>,
    pub(crate) values: serde_json::Map<String, Value>,
    pub(crate) tree: Vec<Value>,
}

/// hub の写し（lock の外で lane と合わせて `hub_state` にする）。`surfaces` は surface id 昇順。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HubView {
    pub(crate) active: Option<String>,
    pub(crate) surfaces: Vec<SurfaceSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ControllerRegistration {
    pub(crate) conn_id: u64,
    pub(crate) controller: String,
}

struct Controller {
    events: mpsc::UnboundedSender<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SetOutcome {
    pub(crate) surface: String,
    pub(crate) id: String,
    pub(crate) value: Value,
    pub(crate) clamped: bool,
}

#[derive(Default)]
struct Inner {
    surfaces: HashMap<String, Surface>,
    controllers: HashMap<u64, Controller>,
    /// Controller の `focus`。その後どこかの面で人が Editor ON にすれば自然な調停へ戻る（`active_of`）
    controller_focus: Option<(String, Instant)>,
}

impl Inner {
    /// 送れない controller（WS が閉じた）はここで外す。
    fn emit(&mut self, surface: &str, event: Option<Value>) {
        let Some(event) = event else { return };
        let msg = json!({ "t": "surface_event", "surface": surface, "event": event });
        self.controllers
            .retain(|_, c| c.events.send(msg.clone()).is_ok());
    }

    /// controller が居ないときは serialize もしない。
    fn event_of(&self, msg: &Inbound) -> Option<Value> {
        if self.controllers.is_empty() {
            return None;
        }
        serde_json::to_value(msg).ok()
    }
}

pub(crate) struct LinkHub {
    inner: Mutex<Inner>,
    next_conn: AtomicU64,
    /// 面の接続 / 切断 / mode / 名札 / focus が変わるたびに進む。Controller はこれで `hub_state` を送り直す
    state_seq: watch::Sender<u64>,
}

impl Default for LinkHub {
    fn default() -> Self {
        Self::new()
    }
}

impl LinkHub {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            next_conn: AtomicU64::new(1),
            state_seq: watch::channel(0u64).0,
        }
    }

    /// lock を手放してから呼ぶ（watch の内部 lock は葉なので順序の問題は無いが、持ったまま通知しない）。
    fn bump_state(&self) {
        self.state_seq.send_modify(|seq| *seq = seq.wrapping_add(1));
    }

    /// poison は中身を取り出して続行（map は短い操作しかしないので壊れない）。
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn connect(
        &self,
        v: u64,
        app: String,
        surface: String,
        outbound: mpsc::UnboundedSender<Outbound>,
    ) -> Result<Registration, LinkError> {
        if v != LINK_VERSION {
            return Err(LinkError::UnsupportedVersion(v));
        }
        let conn_id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let (snapshot_seq, _) = watch::channel(0u64);
        let entry = Surface {
            conn_id,
            app,
            mode: Mode::Off,
            picking: false,
            fields: Vec::new(),
            selection: None,
            values: serde_json::Map::new(),
            tree: Vec::new(),
            connected_at: Instant::now(),
            editor_on_at: None,
            outbound,
            snapshot_seq,
        };
        self.lock().surfaces.insert(surface.clone(), entry);
        self.bump_state();
        Ok(Registration { conn_id, surface })
    }

    pub(crate) fn apply(&self, reg: &Registration, msg: Inbound) {
        let mut inner = self.lock();
        let event = match msg {
            Inbound::Hello { .. } => None,
            _ => inner.event_of(&msg),
        };
        let Some(s) = inner.surfaces.get_mut(&reg.surface) else {
            return;
        };
        if s.conn_id != reg.conn_id {
            return;
        }
        let mut state_changed = false;
        match msg {
            Inbound::Hello { app, .. } => {
                state_changed = s.app != app;
                s.app = app;
            }
            Inbound::Mode { mode } => {
                // 既に ON の面が `get` への応答で `mode: on` を送り直しても、「ON にした」とは数えない
                if mode == Mode::On && s.mode != Mode::On {
                    s.editor_on_at = Some(Instant::now());
                }
                s.mode = mode;
                state_changed = true;
            }
            Inbound::Picking { active } => s.picking = active,
            Inbound::Fields { fields } => s.fields = fields,
            Inbound::Selection { selection } => s.selection = selection,
            Inbound::Values { values } => {
                s.values = values;
                s.snapshot_seq.send_modify(|seq| *seq += 1);
            }
            Inbound::Set { id, value } => {
                s.values.insert(id, value);
            }
            Inbound::Tree { nodes } => s.tree = nodes,
        }
        inner.emit(&reg.surface, event);
        drop(inner);
        if state_changed {
            self.bump_state();
        }
    }

    pub(crate) fn disconnect(&self, reg: &Registration) {
        let mut inner = self.lock();
        if inner
            .surfaces
            .get(&reg.surface)
            .is_some_and(|s| s.conn_id == reg.conn_id)
        {
            inner.surfaces.remove(&reg.surface);
            if inner
                .controller_focus
                .as_ref()
                .is_some_and(|(id, _)| id == &reg.surface)
            {
                inner.controller_focus = None;
            }
            drop(inner);
            self.bump_state();
        }
    }

    /// 受信側は登録の直後に初回 `hub_state` を送る。`subscribe` 時点の版は既読なので、その後の変化だけが届く。
    pub(crate) fn connect_controller(
        &self,
        v: u64,
        controller: String,
        events: mpsc::UnboundedSender<Value>,
    ) -> Result<(ControllerRegistration, watch::Receiver<u64>), LinkError> {
        if v != LINK_VERSION {
            return Err(LinkError::UnsupportedVersion(v));
        }
        let controller = controller.trim().to_string();
        if controller.is_empty() {
            return Err(LinkError::MissingController);
        }
        let conn_id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let rx = self.state_seq.subscribe();
        self.lock()
            .controllers
            .insert(conn_id, Controller { events });
        Ok((
            ControllerRegistration {
                conn_id,
                controller,
            },
            rx,
        ))
    }

    pub(crate) fn disconnect_controller(&self, reg: &ControllerRegistration) {
        self.lock().controllers.remove(&reg.conn_id);
    }

    /// hub の外の状態（記録 active lane など `hub_state` に載るもの）が変わったとき、Controller に送り直させる。
    pub(crate) fn notify_external_change(&self) {
        self.bump_state();
    }

    #[cfg(test)]
    pub(crate) fn controller_count(&self) -> usize {
        self.lock().controllers.len()
    }

    pub(crate) fn hub_view(&self) -> HubView {
        view_of(&self.lock())
    }

    /// Controller への未送 event の回収と hub の写しを **同じ lock の中**で取る。`emit` もこの lock の中で積むので、
    /// 回収した event は写しに載り、回収していない event は写しより新しい（multi-thread runtime でも逆行しない）。
    pub(crate) fn drain_events_and_view(
        &self,
        events: &mut mpsc::UnboundedReceiver<Value>,
    ) -> (Vec<Value>, HubView) {
        let inner = self.lock();
        let mut pending = Vec::new();
        while let Ok(msg) = events.try_recv() {
            pending.push(msg);
        }
        (pending, view_of(&inner))
    }

    /// 空文字は Controller の指名を解いて自然な調停へ戻す。解決できない名前は focus を変えない。
    pub(crate) fn focus(&self, target: &str) -> Result<Option<String>, LinkError> {
        let mut inner = self.lock();
        let target = target.trim();
        let focused = if target.is_empty() {
            inner.controller_focus = None;
            None
        } else {
            let id = resolve_in(&inner, Some(target))?;
            inner.controller_focus = Some((id.clone(), Instant::now()));
            Some(id)
        };
        drop(inner);
        self.bump_state();
        Ok(focused)
    }

    /// Controller の `surface_cmd`。`set` / `mode` は hub が cache と Controller への写しを持つ（面は echo しない）。
    pub(crate) fn surface_cmd(
        &self,
        target: Option<&str>,
        cmd: Outbound,
    ) -> Result<String, LinkError> {
        match cmd {
            Outbound::Set { id, value } => self.set(target, &id, value).map(|out| out.surface),
            Outbound::Mode { mode } => self.set_mode(target, mode),
            Outbound::Reset { id: Some(id) } if id.is_empty() => Err(LinkError::InvalidCommand(
                "reset.id must be non-empty when present".into(),
            )),
            Outbound::SelectNode { id } if id.is_empty() => Err(LinkError::InvalidCommand(
                "select_node.id must be non-empty".into(),
            )),
            other => self.send_to(target, other),
        }
    }

    /// 面は hub からの `mode` を echo しない契約なので、cache・Controller への写し・調停の更新を hub が持つ。
    pub(crate) fn set_mode(&self, target: Option<&str>, mode: Mode) -> Result<String, LinkError> {
        let mut inner = self.lock();
        let surface = resolve_in(&inner, target)?;
        let event = inner.event_of(&Inbound::Mode { mode });
        let s = inner
            .surfaces
            .get_mut(&surface)
            .ok_or_else(|| LinkError::SurfaceGone(surface.clone()))?;
        s.outbound
            .send(Outbound::Mode { mode })
            .map_err(|_| LinkError::SurfaceGone(surface.clone()))?;
        if mode == Mode::On && s.mode != Mode::On {
            s.editor_on_at = Some(Instant::now());
        }
        s.mode = mode;
        inner.emit(&surface, event);
        drop(inner);
        self.bump_state();
        Ok(surface)
    }

    /// cache に写らない命令（`get` / `pick` / `reset` / `select_node`）。結果は面が自分で送ってくる。
    fn send_to(&self, target: Option<&str>, cmd: Outbound) -> Result<String, LinkError> {
        let inner = self.lock();
        let surface = resolve_in(&inner, target)?;
        let s = inner
            .surfaces
            .get(&surface)
            .ok_or_else(|| LinkError::SurfaceGone(surface.clone()))?;
        s.outbound
            .send(cmd)
            .map_err(|_| LinkError::SurfaceGone(surface.clone()))?;
        Ok(surface)
    }

    pub(crate) fn active_surface(&self) -> Option<String> {
        active_of(&self.lock())
    }

    #[cfg(test)]
    pub(crate) fn resolve(&self, target: Option<&str>) -> Result<String, LinkError> {
        resolve_in(&self.lock(), target)
    }

    pub(crate) fn surfaces(&self) -> Vec<SurfaceInfo> {
        let inner = self.lock();
        let active = active_of(&inner);
        let mut out: Vec<SurfaceInfo> = inner
            .surfaces
            .iter()
            .map(|(id, s)| SurfaceInfo {
                surface: id.clone(),
                app: s.app.clone(),
                mode: s.mode,
                fields: s.fields.len(),
                active: active.as_deref() == Some(id.as_str()),
            })
            .collect();
        out.sort_by(|a, b| a.surface.cmp(&b.surface));
        out
    }

    pub(crate) fn health(&self) -> (&'static str, Value) {
        let surfaces = self.surfaces();
        let active = surfaces.iter().find(|s| s.active).map(|s| s.app.clone());
        let status = if surfaces.is_empty() {
            "idle"
        } else {
            "connected"
        };
        (status, json!({ "surfaces": surfaces, "active": active }))
    }

    /// 面は hub からの `set` を echo しない契約なので、cache は自分で書く。
    pub(crate) fn set(
        &self,
        target: Option<&str>,
        id: &str,
        value: Value,
    ) -> Result<SetOutcome, LinkError> {
        let mut inner = self.lock();
        let surface = resolve_in(&inner, target)?;
        let s = inner
            .surfaces
            .get_mut(&surface)
            .ok_or_else(|| LinkError::SurfaceGone(surface.clone()))?;
        let field = s
            .fields
            .iter()
            .find(|f| f.get("id").and_then(Value::as_str) == Some(id))
            .ok_or_else(|| LinkError::UnknownField {
                surface: surface.clone(),
                id: id.to_string(),
            })?;
        let (value, clamped) = clamp_to_constraints(field, value);
        s.outbound
            .send(Outbound::Set {
                id: id.to_string(),
                value: value.clone(),
            })
            .map_err(|_| LinkError::SurfaceGone(surface.clone()))?;
        s.values.insert(id.to_string(), value.clone());
        let event = inner.event_of(&Inbound::Set {
            id: id.to_string(),
            value: value.clone(),
        });
        inner.emit(&surface, event);
        Ok(SetOutcome {
            surface,
            id: id.to_string(),
            value,
            clamped,
        })
    }

    pub(crate) async fn snapshot(
        &self,
        target: Option<&str>,
        timeout: Duration,
    ) -> Result<Snapshot, LinkError> {
        // await は lock の外
        let (surface, mut seq_rx) = {
            let inner = self.lock();
            let surface = resolve_in(&inner, target)?;
            let s = inner
                .surfaces
                .get(&surface)
                .ok_or_else(|| LinkError::SurfaceGone(surface.clone()))?;
            let rx = s.snapshot_seq.subscribe();
            s.outbound
                .send(Outbound::Get)
                .map_err(|_| LinkError::SurfaceGone(surface.clone()))?;
            (surface, rx)
        };
        // `subscribe()` 時点の版は既読。次の `values` で +1 されるのを待つ
        match tokio::time::timeout(timeout, seq_rx.changed()).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(LinkError::SurfaceGone(surface)),
            Err(_) => return Err(LinkError::Timeout { surface }),
        }
        let inner = self.lock();
        let s = inner
            .surfaces
            .get(&surface)
            .ok_or_else(|| LinkError::SurfaceGone(surface.clone()))?;
        Ok(Snapshot {
            surface,
            app: s.app.clone(),
            mode: s.mode,
            fields: s.fields.clone(),
            selection: s.selection.clone(),
            values: s.values.clone(),
        })
    }
}

/// `Outbound::Reset.id` 用。欠落は `#[serde(default)]` で `None`、存在するなら非空の文字列でなければ断る。
fn present_non_empty_string<'de, D>(de: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(de)?;
    if s.is_empty() {
        return Err(serde::de::Error::custom("id must be a non-empty string"));
    }
    Ok(Some(s))
}

fn view_of(inner: &Inner) -> HubView {
    let mut surfaces: Vec<SurfaceSnapshot> = inner
        .surfaces
        .iter()
        .map(|(id, s)| SurfaceSnapshot {
            surface: id.clone(),
            app: s.app.clone(),
            mode: s.mode,
            picking: s.picking,
            fields: s.fields.clone(),
            selection: s.selection.clone(),
            values: s.values.clone(),
            tree: s.tree.clone(),
        })
        .collect();
    surfaces.sort_by(|a, b| a.surface.cmp(&b.surface));
    HubView {
        active: active_of(inner),
        surfaces,
    }
}

/// Controller の指名は「指名した面**以外**で focus 後に Off → On が起きた」「指名した面が離れた」「空の focus」でだけ
/// 解ける。指名した面を操作のために ON / OFF しても、背景の ON の面へ active が飛ばない。
fn active_of(inner: &Inner) -> Option<String> {
    if let Some((id, at)) = &inner.controller_focus
        && inner.surfaces.contains_key(id)
        && !inner
            .surfaces
            .iter()
            .any(|(k, s)| k != id && s.editor_on_at.is_some_and(|on| on > *at))
    {
        return Some(id.clone());
    }
    inner
        .surfaces
        .iter()
        .max_by_key(|(_, s)| (s.mode == Mode::On, s.editor_on_at, s.connected_at))
        .map(|(id, _)| id.clone())
}

fn resolve_in(inner: &Inner, target: Option<&str>) -> Result<String, LinkError> {
    let Some(target) = target.map(str::trim).filter(|t| !t.is_empty()) else {
        return active_of(inner).ok_or(LinkError::NoSurface);
    };
    if inner.surfaces.contains_key(target) {
        return Ok(target.to_string());
    }
    let by_app = inner
        .surfaces
        .iter()
        .filter(|(_, s)| s.app.eq_ignore_ascii_case(target))
        .max_by_key(|(_, s)| (s.mode == Mode::On, s.editor_on_at, s.connected_at))
        .map(|(id, _)| id.clone());
    by_app.ok_or_else(|| {
        let mut available: Vec<String> = inner
            .surfaces
            .iter()
            .map(|(id, s)| format!("{id} ({})", s.app))
            .collect();
        available.sort();
        LinkError::UnknownSurface {
            target: target.to_string(),
            available,
        }
    })
}

fn clamp_to_constraints(field: &Value, value: Value) -> (Value, bool) {
    if field.get("type").and_then(Value::as_str) != Some("number") {
        return (value, false);
    }
    // MCP client は union 型の引数を文字列で送ってくることがあり、そのまま流すと面の source に文字列が焼き付く。
    // 数値文字列は数に直し、数でも文字列でもなければ触らない。
    let Some(n) = value.as_f64().or_else(|| {
        value
            .as_str()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|n| n.is_finite())
    }) else {
        return (value, false);
    };
    let constraints = field.get("constraints");
    let min = constraints
        .and_then(|c| c.get("min"))
        .and_then(Value::as_f64);
    let max = constraints
        .and_then(|c| c.get("max"))
        .and_then(Value::as_f64);
    let mut out = n;
    if let Some(min) = min {
        out = out.max(min);
    }
    if let Some(max) = max {
        out = out.min(max);
    }
    if out == n {
        (if value.is_number() { value } else { json!(n) }, false)
    } else {
        (json!(out), true)
    }
}

pub(crate) async fn handle_link_channel(
    hub: &LinkHub,
    method: &str,
    payload: Value,
) -> Result<Value, String> {
    let target = payload
        .get("surface")
        .and_then(Value::as_str)
        .map(str::to_owned);
    match method {
        "surfaces" => Ok(json!({
            "surfaces": hub.surfaces(),
            "active": hub.active_surface(),
        })),
        "editor_fields" => {
            let s = hub
                .snapshot(target.as_deref(), GET_TIMEOUT)
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!({
                "surface": s.surface,
                "app": s.app,
                "mode": s.mode,
                "fields": s.fields,
            }))
        }
        "editor_values" => {
            let s = hub
                .snapshot(target.as_deref(), GET_TIMEOUT)
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!({
                "surface": s.surface,
                "app": s.app,
                "mode": s.mode,
                "selection": s.selection,
                "values": s.values,
            }))
        }
        "editor_set" => {
            let id = payload
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "editor_set: id 必須".to_string())?;
            let value = payload
                .get("value")
                .cloned()
                .ok_or_else(|| "editor_set: value 必須".to_string())?;
            let out = hub
                .set(target.as_deref(), id, value)
                .map_err(|e| e.to_string())?;
            Ok(json!({
                "ok": true,
                "surface": out.surface,
                "id": out.id,
                "value": out.value,
                "clamped": out.clamped,
            }))
        }
        other => Err(format!("unknown link method: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(ip: &str) -> SocketAddr {
        format!("{ip}:54321")
            .parse()
            .unwrap_or_else(|_| format!("[{ip}]:54321").parse().expect("addr"))
    }

    #[test]
    fn admit_requires_loopback_peer_in_all_three_shapes() {
        for ip in ["127.0.0.1", "127.0.0.2", "::1", "::ffff:127.0.0.1"] {
            assert_eq!(admit(peer(ip), None), Ok(()), "ip={ip}");
        }
        for ip in ["192.168.1.20", "10.0.0.5", "fe80::1", "::ffff:192.168.1.20"] {
            assert!(
                matches!(admit(peer(ip), None), Err(Rejection::NotLoopback(_))),
                "ip={ip}"
            );
            assert!(
                matches!(
                    admit(peer(ip), Some(VP_APP_ORIGIN)),
                    Err(Rejection::NotLoopback(_))
                ),
                "LAN は Origin が allowlist でも断る ip={ip}"
            );
        }
    }

    #[test]
    fn admit_allows_only_vp_app_and_loopback_origins() {
        let lo = peer("127.0.0.1");
        assert_eq!(admit(lo, None), Ok(()));
        for ok in [
            VP_APP_ORIGIN,
            "http://localhost:5173",
            "http://localhost",
            "https://localhost:4443",
            "http://127.0.0.1:3000",
            "http://[::1]:5173",
        ] {
            assert_eq!(admit(lo, Some(ok)), Ok(()), "origin={ok}");
        }
        for bad in [
            "null",
            "https://evil.example",
            "http://localhost.evil.example:5173",
            "http://127.0.0.1.nip.io",
            "vp-asset://evil",
            "http://localhost/path",
            "ws://localhost:5173",
            "",
        ] {
            assert!(
                matches!(admit(lo, Some(bad)), Err(Rejection::OriginNotAllowed(_))),
                "origin={bad:?} は断る"
            );
        }
    }

    #[test]
    fn inbound_parses_every_wire_message_and_rejects_strangers() {
        let hello: Inbound =
            serde_json::from_str(r#"{"t":"hello","v":1,"app":"creo-ui","surface":"abc"}"#)
                .expect("hello");
        assert_eq!(
            hello,
            Inbound::Hello {
                v: 1,
                app: "creo-ui".into(),
                surface: "abc".into()
            }
        );
        assert_eq!(
            serde_json::from_str::<Inbound>(r#"{"t":"mode","mode":"on"}"#).expect("mode"),
            Inbound::Mode { mode: Mode::On }
        );
        assert_eq!(
            serde_json::from_str::<Inbound>(r#"{"t":"selection","selection":null}"#)
                .expect("selection null"),
            Inbound::Selection { selection: None }
        );
        assert_eq!(
            serde_json::from_str::<Inbound>(r#"{"t":"set","id":"sb.text.base","value":1.75}"#)
                .expect("set"),
            Inbound::Set {
                id: "sb.text.base".into(),
                value: json!(1.75)
            }
        );
        assert!(
            serde_json::from_str::<Inbound>(r#"{"t":"get"}"#).is_err(),
            "get は hub → 面 だけ"
        );
        assert!(serde_json::from_str::<Inbound>(r#"{"t":"mode","mode":"maybe"}"#).is_err());
        assert!(serde_json::from_str::<Inbound>(r#"{"hello":1}"#).is_err());
    }

    #[test]
    fn outbound_serializes_in_the_shape_parse_inbound_accepts() {
        assert_eq!(
            serde_json::to_value(Outbound::Set {
                id: "sb.text.base".into(),
                value: json!(1.75)
            })
            .expect("set"),
            json!({"t":"set","id":"sb.text.base","value":1.75})
        );
        assert_eq!(
            serde_json::to_value(Outbound::Mode { mode: Mode::Off }).expect("mode"),
            json!({"t":"mode","mode":"off"})
        );
        assert_eq!(
            serde_json::to_value(Outbound::Get).expect("get"),
            json!({"t":"get"})
        );
    }

    fn hello(
        hub: &LinkHub,
        app: &str,
        surface: &str,
    ) -> (Registration, mpsc::UnboundedReceiver<Outbound>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let reg = hub
            .connect(LINK_VERSION, app.into(), surface.into(), tx)
            .expect("connect");
        (reg, rx)
    }

    fn number_field(id: &str, min: f64, max: f64) -> Value {
        json!({"id": id, "label": id, "type": "number", "semantic": "size",
               "constraints": {"min": min, "max": max, "step": 0.25, "unit": "rem"}, "initial": 1.0})
    }

    #[test]
    fn connect_rejects_other_wire_versions() {
        let hub = LinkHub::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        assert_eq!(
            hub.connect(2, "x".into(), "s".into(), tx).err(),
            Some(LinkError::UnsupportedVersion(2))
        );
        assert!(hub.surfaces().is_empty());
    }

    #[test]
    fn active_prefers_the_last_surface_that_turned_editor_on() {
        let hub = LinkHub::new();
        let (a, _ra) = hello(&hub, "creo-ui", "tab-a");
        std::thread::sleep(Duration::from_millis(2));
        let (b, _rb) = hello(&hub, "Vantage Point", "vp-app#0");
        assert_eq!(hub.active_surface().as_deref(), Some("vp-app#0"));
        hub.apply(&a, Inbound::Mode { mode: Mode::On });
        assert_eq!(
            hub.active_surface().as_deref(),
            Some("tab-a"),
            "ON した面が勝つ"
        );
        std::thread::sleep(Duration::from_millis(2));
        hub.apply(&b, Inbound::Mode { mode: Mode::On });
        assert_eq!(
            hub.active_surface().as_deref(),
            Some("vp-app#0"),
            "最後に ON した面"
        );
        hub.apply(&b, Inbound::Mode { mode: Mode::Off });
        assert_eq!(
            hub.active_surface().as_deref(),
            Some("tab-a"),
            "OFF になれば今 ON の面へ戻る"
        );
        hub.disconnect(&a);
        assert_eq!(
            hub.active_surface().as_deref(),
            Some("vp-app#0"),
            "切断で次へ"
        );
        hub.disconnect(&b);
        assert_eq!(hub.active_surface(), None);
        assert_eq!(hub.resolve(None), Err(LinkError::NoSurface));
    }

    #[test]
    fn reconnect_with_same_surface_id_replaces_and_old_connection_is_inert() {
        let hub = LinkHub::new();
        let (old, _r1) = hello(&hub, "creo-ui", "tab-a");
        hub.apply(
            &old,
            Inbound::Fields {
                fields: vec![number_field("x", 0.0, 1.0)],
            },
        );
        let (new, _r2) = hello(&hub, "creo-ui", "tab-a");
        assert_ne!(old.conn_id, new.conn_id);
        hub.apply(&old, Inbound::Mode { mode: Mode::On });
        hub.disconnect(&old);
        let infos = hub.surfaces();
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].mode, Mode::Off);
        assert_eq!(infos[0].fields, 0, "fields は新しい接続の分（まだ空）");
        hub.disconnect(&new);
        assert!(hub.surfaces().is_empty());
    }

    #[test]
    fn resolve_accepts_surface_id_or_app_label_case_insensitively() {
        let hub = LinkHub::new();
        let (_a, _ra) = hello(&hub, "creo-ui", "tab-a");
        let (_b, _rb) = hello(&hub, "Vantage Point", "vp-app#0");
        assert_eq!(hub.resolve(Some("tab-a")).as_deref(), Ok("tab-a"));
        assert_eq!(
            hub.resolve(Some("vantage point")).as_deref(),
            Ok("vp-app#0")
        );
        assert_eq!(hub.resolve(Some(" creo-ui ")).as_deref(), Ok("tab-a"));
        match hub.resolve(Some("figma")) {
            Err(LinkError::UnknownSurface { target, available }) => {
                assert_eq!(target, "figma");
                assert_eq!(
                    available,
                    vec!["tab-a (creo-ui)", "vp-app#0 (Vantage Point)"]
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn set_clamps_numbers_to_constraints_and_updates_cache() {
        let hub = LinkHub::new();
        let (a, mut rx) = hello(&hub, "creo-ui", "tab-a");
        hub.apply(
            &a,
            Inbound::Fields {
                fields: vec![
                    number_field("sb.text.base", 0.5, 2.0),
                    json!({"id": "theme.brand", "label": "Brand", "type": "color", "semantic": "color", "initial": "#000000"}),
                ],
            },
        );
        let out = hub.set(None, "sb.text.base", json!(9)).expect("set");
        assert_eq!(out.value, json!(2.0));
        assert!(out.clamped);
        assert_eq!(
            rx.try_recv().expect("sent"),
            Outbound::Set {
                id: "sb.text.base".into(),
                value: json!(2.0)
            }
        );
        let out = hub
            .set(None, "sb.text.base", json!(1.25))
            .expect("set in range");
        assert_eq!(out.value, json!(1.25));
        assert!(!out.clamped);
        let out = hub
            .set(None, "theme.brand", json!("#FF4A2D"))
            .expect("color passes through");
        assert_eq!(out.value, json!("#FF4A2D"));
        assert!(!out.clamped);
        assert_eq!(
            hub.set(None, "nope", json!(1)).err(),
            Some(LinkError::UnknownField {
                surface: "tab-a".into(),
                id: "nope".into()
            })
        );
        assert_eq!(
            rx.try_recv().ok(),
            Some(Outbound::Set {
                id: "sb.text.base".into(),
                value: json!(1.25)
            })
        );
        assert_eq!(
            rx.try_recv().ok(),
            Some(Outbound::Set {
                id: "theme.brand".into(),
                value: json!("#FF4A2D")
            })
        );
        assert!(rx.try_recv().is_err(), "知らない id は面に送らない");
    }

    #[test]
    fn clamp_touches_only_numbers_with_bounds() {
        let f = number_field("x", 0.0, 10.0);
        assert_eq!(clamp_to_constraints(&f, json!(-1)), (json!(0.0), true));
        assert_eq!(clamp_to_constraints(&f, json!(5)), (json!(5), false));
        assert_eq!(
            clamp_to_constraints(&f, json!("5")),
            (json!(5.0), false),
            "数値文字列は数に直す（MCP client が union を文字列で送る実例）"
        );
        assert_eq!(
            clamp_to_constraints(&f, json!("99")),
            (json!(10.0), true),
            "数値文字列も clamp の対象"
        );
        assert_eq!(
            clamp_to_constraints(&f, json!("#fff")),
            (json!("#fff"), false),
            "数に読めない文字列は触らない"
        );
        let unbounded = json!({"id": "y", "type": "number"});
        assert_eq!(
            clamp_to_constraints(&unbounded, json!(1e9)),
            (json!(1e9), false)
        );
        let only_min = json!({"id": "z", "type": "number", "constraints": {"min": 1}});
        assert_eq!(
            clamp_to_constraints(&only_min, json!(0.5)),
            (json!(1.0), true)
        );
    }

    #[tokio::test]
    async fn snapshot_sends_get_and_returns_after_values_arrive() {
        let hub = std::sync::Arc::new(LinkHub::new());
        let (a, mut rx) = hello(&hub, "creo-ui", "tab-a");
        hub.apply(&a, Inbound::Mode { mode: Mode::On });
        let hub2 = hub.clone();
        let reg = a.clone();
        let face = tokio::spawn(async move {
            let msg = rx.recv().await.expect("get");
            assert_eq!(msg, Outbound::Get);
            hub2.apply(
                &reg,
                Inbound::Fields {
                    fields: vec![number_field("sb.text.base", 0.5, 2.0)],
                },
            );
            hub2.apply(
                &reg,
                Inbound::Selection {
                    selection: Some(json!({"targetId": "sb", "fieldIds": ["sb.text.base"]})),
                },
            );
            hub2.apply(
                &reg,
                Inbound::Values {
                    values: serde_json::from_value(json!({"sb.text.base": 1.0})).expect("map"),
                },
            );
        });
        let snap = hub
            .snapshot(None, Duration::from_secs(2))
            .await
            .expect("snapshot");
        face.await.expect("face");
        assert_eq!(snap.surface, "tab-a");
        assert_eq!(snap.app, "creo-ui");
        assert_eq!(snap.mode, Mode::On);
        assert_eq!(snap.fields.len(), 1);
        assert_eq!(snap.values.get("sb.text.base"), Some(&json!(1.0)));
        assert!(snap.selection.is_some());
    }

    #[tokio::test]
    async fn snapshot_times_out_when_the_surface_stays_silent() {
        let hub = LinkHub::new();
        let (_a, _rx) = hello(&hub, "creo-ui", "tab-a");
        let err = hub.snapshot(None, Duration::from_millis(30)).await.err();
        assert_eq!(
            err,
            Some(LinkError::Timeout {
                surface: "tab-a".into()
            })
        );
        assert_eq!(hub.surfaces().len(), 1, "timeout しても面は残る");
    }

    #[tokio::test]
    async fn snapshot_reports_a_surface_that_vanished_mid_wait() {
        let hub = std::sync::Arc::new(LinkHub::new());
        let (a, _rx) = hello(&hub, "creo-ui", "tab-a");
        let hub2 = hub.clone();
        let gone = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            hub2.disconnect(&a);
        });
        let err = hub.snapshot(None, Duration::from_secs(2)).await.err();
        gone.await.expect("gone");
        assert_eq!(err, Some(LinkError::SurfaceGone("tab-a".into())));
    }

    #[tokio::test]
    async fn link_channel_dispatches_methods_and_names_missing_arguments() {
        let hub = LinkHub::new();
        assert_eq!(
            handle_link_channel(&hub, "surfaces", json!({})).await,
            Ok(json!({"surfaces": [], "active": null}))
        );
        assert_eq!(
            handle_link_channel(&hub, "editor_set", json!({"value": 1})).await,
            Err("editor_set: id 必須".to_string())
        );
        assert_eq!(
            handle_link_channel(&hub, "editor_set", json!({"id": "x"})).await,
            Err("editor_set: value 必須".to_string())
        );
        let err = handle_link_channel(&hub, "editor_set", json!({"id": "x", "value": 1}))
            .await
            .expect_err("no surface");
        assert!(err.contains("no editor surface is linked"), "{err}");
        assert_eq!(
            handle_link_channel(&hub, "editor_mode", json!({})).await,
            Err("unknown link method: editor_mode".to_string())
        );
        let (a, mut rx) = hello(&hub, "creo-ui", "tab-a");
        hub.apply(
            &a,
            Inbound::Fields {
                fields: vec![number_field("x", 0.0, 1.0)],
            },
        );
        let ok = handle_link_channel(
            &hub,
            "editor_set",
            json!({"surface": "creo-ui", "id": "x", "value": 3}),
        )
        .await
        .expect("set");
        assert_eq!(
            ok,
            json!({"ok": true, "surface": "tab-a", "id": "x", "value": 1.0, "clamped": true})
        );
        assert_eq!(
            rx.try_recv().ok(),
            Some(Outbound::Set {
                id: "x".into(),
                value: json!(1.0)
            })
        );
        let listed = handle_link_channel(&hub, "surfaces", json!({}))
            .await
            .expect("surfaces");
        assert_eq!(listed["active"], json!("tab-a"));
        assert_eq!(listed["surfaces"][0]["fields"], json!(1));
    }

    #[test]
    fn health_distinguishes_idle_from_connected() {
        let hub = LinkHub::new();
        let (status, detail) = hub.health();
        assert_eq!(status, "idle");
        assert_eq!(detail, json!({"surfaces": [], "active": null}));
        let (a, _rx) = hello(&hub, "Vantage Point", "vp-app#0");
        hub.apply(&a, Inbound::Mode { mode: Mode::On });
        let (status, detail) = hub.health();
        assert_eq!(status, "connected");
        assert_eq!(detail["active"], json!("Vantage Point"));
        assert_eq!(detail["surfaces"][0]["surface"], json!("vp-app#0"));
        assert_eq!(detail["surfaces"][0]["mode"], json!("on"));
    }

    #[test]
    fn inbound_additive_variants_roundtrip_and_v1_shapes_still_parse() {
        for wire in [
            json!({"t": "picking", "active": true}),
            json!({"t": "tree", "nodes": [{"id": "card-0", "componentId": "card", "label": "Card",
                                           "count": 1, "knobCount": 3, "children": []}]}),
            json!({"t": "selection", "selection": null}),
            json!({"t": "mode", "mode": "off"}),
            json!({"t": "values", "values": {"x": 1}}),
            json!({"t": "set", "id": "x", "value": 2}),
            json!({"t": "fields", "fields": []}),
            json!({"t": "hello", "v": 1, "app": "a", "surface": "s"}),
        ] {
            let parsed: Inbound = serde_json::from_value(wire.clone()).expect("parse");
            assert_eq!(serde_json::to_value(&parsed).expect("ser"), wire, "{wire}");
        }
        assert_eq!(
            serde_json::from_value::<Inbound>(json!({"t": "picking", "active": false})).ok(),
            Some(Inbound::Picking { active: false })
        );
        assert!(
            serde_json::from_value::<Inbound>(json!({"t": "pick", "active": true})).is_err(),
            "pick は hub → 面 だけ"
        );
    }

    #[test]
    fn outbound_additive_variants_match_link_ts_parse_inbound() {
        let cases = [
            (
                Outbound::Pick { active: true },
                json!({"t": "pick", "active": true}),
            ),
            (Outbound::Reset { id: None }, json!({"t": "reset"})),
            (
                Outbound::Reset {
                    id: Some("comp.card.pad".into()),
                },
                json!({"t": "reset", "id": "comp.card.pad"}),
            ),
            (
                Outbound::SelectNode {
                    id: "card-0".into(),
                },
                json!({"t": "select_node", "id": "card-0"}),
            ),
            (
                Outbound::Mode { mode: Mode::On },
                json!({"t": "mode", "mode": "on"}),
            ),
            (Outbound::Get, json!({"t": "get"})),
        ];
        for (out, wire) in cases {
            assert_eq!(serde_json::to_value(&out).expect("ser"), wire);
            assert_eq!(
                serde_json::from_value::<Outbound>(wire.clone()).expect("de"),
                out,
                "{wire}"
            );
        }
    }

    #[test]
    fn picking_and_tree_are_cached_and_v1_surfaces_keep_defaults() {
        let hub = LinkHub::new();
        let (a, _ra) = hello(&hub, "creo-ui", "tab-a");
        let (_b, _rb) = hello(&hub, "Vantage Point", "vp-app#0");
        hub.apply(&a, Inbound::Picking { active: true });
        hub.apply(
            &a,
            Inbound::Tree {
                nodes: vec![json!({"id": "card-0", "children": []})],
            },
        );
        let view = hub.hub_view();
        assert_eq!(
            view.surfaces
                .iter()
                .map(|s| s.surface.as_str())
                .collect::<Vec<_>>(),
            vec!["tab-a", "vp-app#0"],
            "surface id 昇順"
        );
        assert!(view.surfaces[0].picking);
        assert_eq!(
            view.surfaces[0].tree,
            vec![json!({"id": "card-0", "children": []})]
        );
        assert!(
            !view.surfaces[1].picking,
            "picking を送らない v1 の面は false"
        );
        assert!(
            view.surfaces[1].tree.is_empty(),
            "tree を送らない v1 の面は []"
        );
        assert_eq!(
            serde_json::to_value(&view.surfaces[1]).expect("ser"),
            json!({"surface": "vp-app#0", "app": "Vantage Point", "mode": "off", "picking": false,
                   "fields": [], "selection": null, "values": {}, "tree": []}),
            "LinkSurfaceSnapshot の形"
        );
    }

    #[test]
    fn controller_focus_pins_active_until_someone_turns_editor_on_later() {
        let hub = LinkHub::new();
        let (a, _ra) = hello(&hub, "creo-ui", "tab-a");
        std::thread::sleep(Duration::from_millis(2));
        let (b, _rb) = hello(&hub, "Vantage Point", "vp-app#0");
        hub.apply(&b, Inbound::Mode { mode: Mode::On });
        assert_eq!(hub.active_surface().as_deref(), Some("vp-app#0"));
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(
            hub.focus("creo-ui"),
            Ok(Some("tab-a".into())),
            "名札でも指せる"
        );
        assert_eq!(
            hub.active_surface().as_deref(),
            Some("tab-a"),
            "ON の面より Controller の focus"
        );
        assert_eq!(hub.hub_view().active.as_deref(), Some("tab-a"));
        assert!(matches!(
            hub.focus("figma"),
            Err(LinkError::UnknownSurface { .. })
        ));
        assert_eq!(
            hub.active_surface().as_deref(),
            Some("tab-a"),
            "解決できない focus は今の focus を変えない"
        );
        hub.apply(&b, Inbound::Mode { mode: Mode::Off });
        std::thread::sleep(Duration::from_millis(2));
        hub.apply(&b, Inbound::Mode { mode: Mode::On });
        assert_eq!(
            hub.active_surface().as_deref(),
            Some("vp-app#0"),
            "focus の後に人が Editor ON した面へ自然に戻る"
        );
        std::thread::sleep(Duration::from_millis(2));
        hub.focus("tab-a").expect("focus again");
        assert_eq!(hub.active_surface().as_deref(), Some("tab-a"));
        assert_eq!(hub.focus(" "), Ok(None), "空は focus を解く");
        assert_eq!(hub.active_surface().as_deref(), Some("vp-app#0"));
        hub.focus("tab-a").expect("focus");
        hub.disconnect(&a);
        assert_eq!(
            hub.active_surface().as_deref(),
            Some("vp-app#0"),
            "focus した面が離れれば自然な調停"
        );
    }

    #[test]
    fn re_sent_mode_on_does_not_count_as_turning_editor_on() {
        let hub = LinkHub::new();
        let (_a, _ra) = hello(&hub, "creo-ui", "tab-a");
        let (b, _rb) = hello(&hub, "Vantage Point", "vp-app#0");
        hub.apply(&b, Inbound::Mode { mode: Mode::On });
        std::thread::sleep(Duration::from_millis(2));
        hub.focus("tab-a").expect("focus");
        std::thread::sleep(Duration::from_millis(2));
        hub.apply(&b, Inbound::Mode { mode: Mode::On });
        assert_eq!(
            hub.active_surface().as_deref(),
            Some("tab-a"),
            "既に ON の面が `get` の応答で mode:on を送り直しても focus は外れない"
        );
        hub.set_mode(Some("vp-app#0"), Mode::On).expect("set_mode");
        assert_eq!(
            hub.active_surface().as_deref(),
            Some("tab-a"),
            "hub 起点でも既に ON なら数えない"
        );
        hub.apply(&b, Inbound::Mode { mode: Mode::Off });
        std::thread::sleep(Duration::from_millis(2));
        hub.apply(&b, Inbound::Mode { mode: Mode::On });
        assert_eq!(
            hub.active_surface().as_deref(),
            Some("vp-app#0"),
            "Off → On は人が ON にしたと数える"
        );
    }

    #[test]
    fn focused_surface_toggling_its_own_editor_mode_keeps_the_focus() {
        let hub = LinkHub::new();
        let (a, _ra) = hello(&hub, "creo-ui", "creo-ui-site");
        let (b, _rb) = hello(&hub, "Vantage Point", "vp-app#0");
        hub.apply(&b, Inbound::Mode { mode: Mode::On });
        std::thread::sleep(Duration::from_millis(2));
        hub.focus("creo-ui-site").expect("focus A");
        std::thread::sleep(Duration::from_millis(2));
        hub.apply(&a, Inbound::Mode { mode: Mode::On });
        assert_eq!(
            hub.active_surface().as_deref(),
            Some("creo-ui-site"),
            "指名した面自身が ON になっても focus は生きている"
        );
        hub.set_mode(Some("creo-ui-site"), Mode::Off)
            .expect("A off");
        assert_eq!(
            hub.active_surface().as_deref(),
            Some("creo-ui-site"),
            "指名した面を OFF に戻しても、背景で ON の B へ飛ばない"
        );
        hub.set_mode(Some("creo-ui-site"), Mode::On).expect("A on");
        hub.apply(&a, Inbound::Mode { mode: Mode::Off });
        assert_eq!(hub.active_surface().as_deref(), Some("creo-ui-site"));

        std::thread::sleep(Duration::from_millis(2));
        let (c, _rc) = hello(&hub, "Docs", "docs#0");
        assert_eq!(
            hub.active_surface().as_deref(),
            Some("creo-ui-site"),
            "別の面が繋いだだけでは解けない"
        );
        hub.apply(&c, Inbound::Mode { mode: Mode::On });
        assert_eq!(
            hub.active_surface().as_deref(),
            Some("docs#0"),
            "指名した面以外で Off → On が起きたら自然な調停へ"
        );

        hub.focus("creo-ui-site").expect("focus A again");
        std::thread::sleep(Duration::from_millis(2));
        hub.apply(&b, Inbound::Mode { mode: Mode::Off });
        assert_eq!(hub.active_surface().as_deref(), Some("creo-ui-site"));
        std::thread::sleep(Duration::from_millis(2));
        hub.apply(&b, Inbound::Mode { mode: Mode::On });
        assert_eq!(
            hub.active_surface().as_deref(),
            Some("vp-app#0"),
            "背景の B が新たに Off → On になったときも自然な調停へ"
        );
    }

    #[test]
    fn tree_must_be_an_array_at_the_boundary() {
        for bad in [
            json!({"t": "tree", "nodes": null}),
            json!({"t": "tree", "nodes": {}}),
            json!({"t": "tree"}),
        ] {
            assert!(
                serde_json::from_value::<Inbound>(bad.clone()).is_err(),
                "{bad} は Controller の LinkTreeNode[] を壊すので受けない"
            );
        }
    }

    #[test]
    fn clamp_leaves_non_finite_number_strings_alone() {
        let f = number_field("x", 0.0, 10.0);
        for s in ["NaN", "inf", "-inf", "infinity"] {
            assert_eq!(
                clamp_to_constraints(&f, json!(s)),
                (json!(s), false),
                "{s} を数に直すと JSON で null に化けるので触らない"
            );
        }
    }

    #[test]
    fn drain_events_and_view_takes_queued_events_with_the_matching_snapshot() {
        let hub = LinkHub::new();
        let (a, _face) = hello(&hub, "creo-ui", "tab-a");
        hub.apply(
            &a,
            Inbound::Fields {
                fields: vec![number_field("x", 0.0, 10.0)],
            },
        );
        let (_c, mut events, _seq) = controller(&hub);
        hub.set(None, "x", json!(1)).expect("x=1");
        hub.set(None, "x", json!(2)).expect("x=2");
        let (pending, view) = hub.drain_events_and_view(&mut events);
        assert_eq!(
            pending
                .iter()
                .map(|e| e["event"]["value"].clone())
                .collect::<Vec<_>>(),
            vec![json!(1), json!(2)]
        );
        assert_eq!(view.surfaces[0].values.get("x"), Some(&json!(2)));
        assert!(events.try_recv().is_err(), "回収した分は残らない");
        hub.set(None, "x", json!(3)).expect("x=3");
        let (pending, view) = hub.drain_events_and_view(&mut events);
        assert_eq!(pending.len(), 1);
        assert_eq!(view.surfaces[0].values.get("x"), Some(&json!(3)));
    }

    #[test]
    fn reset_with_null_or_empty_id_is_not_read_as_reset_all() {
        for bad in [
            json!({"t": "reset", "id": null}),
            json!({"t": "reset", "id": ""}),
            json!({"t": "reset", "id": 3}),
        ] {
            assert!(
                serde_json::from_value::<Outbound>(bad.clone()).is_err(),
                "{bad} を id 無し（全件 reset）と取り違えない"
            );
        }
        assert_eq!(
            serde_json::from_value::<Outbound>(json!({"t": "reset"})).ok(),
            Some(Outbound::Reset { id: None })
        );
    }

    fn controller(
        hub: &LinkHub,
    ) -> (
        ControllerRegistration,
        mpsc::UnboundedReceiver<Value>,
        watch::Receiver<u64>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (reg, seq) = hub
            .connect_controller(LINK_VERSION, "creo-inspector#1".into(), tx)
            .expect("controller");
        (reg, rx, seq)
    }

    #[test]
    fn connect_controller_checks_version_and_name() {
        let hub = LinkHub::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        assert_eq!(
            hub.connect_controller(2, "c".into(), tx.clone()).err(),
            Some(LinkError::UnsupportedVersion(2))
        );
        assert_eq!(
            hub.connect_controller(LINK_VERSION, "  ".into(), tx).err(),
            Some(LinkError::MissingController)
        );
        assert_eq!(hub.controller_count(), 0);
        let (reg, _rx, _seq) = controller(&hub);
        assert_eq!(reg.controller, "creo-inspector#1");
        assert_eq!(hub.controller_count(), 1);
        hub.disconnect_controller(&reg);
        assert_eq!(hub.controller_count(), 0);
    }

    #[test]
    fn controllers_receive_surface_events_and_hub_side_set_and_mode() {
        let hub = LinkHub::new();
        let (a, mut face) = hello(&hub, "creo-ui", "tab-a");
        hub.apply(
            &a,
            Inbound::Fields {
                fields: vec![number_field("x", 0.0, 1.0)],
            },
        );
        let (_c, mut events, mut seq) = controller(&hub);
        assert!(!seq.has_changed().expect("seq"), "subscribe 時点の版は既読");

        hub.apply(
            &a,
            Inbound::Set {
                id: "x".into(),
                value: json!(0.5),
            },
        );
        assert_eq!(
            events.try_recv().ok(),
            Some(json!({"t": "surface_event", "surface": "tab-a",
                        "event": {"t": "set", "id": "x", "value": 0.5}}))
        );
        hub.apply(&a, Inbound::Picking { active: true });
        assert_eq!(
            events.try_recv().ok().map(|e| e["event"].clone()),
            Some(json!({"t": "picking", "active": true}))
        );
        assert!(
            !seq.has_changed().expect("seq"),
            "picking は state_seq を進めない"
        );

        let out = hub.set(Some("tab-a"), "x", json!(7)).expect("set");
        assert!(out.clamped);
        assert_eq!(
            events.try_recv().ok().map(|e| e["event"].clone()),
            Some(json!({"t": "set", "id": "x", "value": 1.0})),
            "hub 起点の set は clamp 後の値で写す（面は echo しない）"
        );
        face.try_recv().expect("set sent to surface");

        assert_eq!(hub.set_mode(None, Mode::On), Ok("tab-a".into()));
        assert_eq!(
            face.try_recv().ok(),
            Some(Outbound::Mode { mode: Mode::On })
        );
        assert_eq!(
            events.try_recv().ok().map(|e| e["event"].clone()),
            Some(json!({"t": "mode", "mode": "on"}))
        );
        assert!(
            seq.has_changed().expect("seq"),
            "hub 起点の mode も state_seq を進める"
        );
        seq.mark_unchanged();
        assert_eq!(
            hub.hub_view().surfaces[0].mode,
            Mode::On,
            "cache も hub が書く"
        );

        hub.apply(&a, Inbound::Mode { mode: Mode::Off });
        assert_eq!(
            events.try_recv().ok().map(|e| e["event"].clone()),
            Some(json!({"t": "mode", "mode": "off"}))
        );
        assert!(seq.has_changed().expect("seq"));
        seq.mark_unchanged();

        hub.apply(
            &a,
            Inbound::Hello {
                v: 1,
                app: "creo-ui".into(),
                surface: "tab-a".into(),
            },
        );
        assert!(
            events.try_recv().is_err(),
            "hello は surface_event にしない"
        );
        assert!(
            !seq.has_changed().expect("seq"),
            "名札が同じなら state は変わらない"
        );
        hub.apply(
            &a,
            Inbound::Hello {
                v: 1,
                app: "Docs".into(),
                surface: "tab-a".into(),
            },
        );
        assert!(seq.has_changed().expect("seq"), "名札の変化");
        seq.mark_unchanged();

        let (_b, _rb) = hello(&hub, "Vantage Point", "vp-app#0");
        assert!(seq.has_changed().expect("seq"), "面の接続");
        seq.mark_unchanged();
        hub.disconnect(&a);
        assert!(seq.has_changed().expect("seq"), "面の切断");
    }

    #[test]
    fn closed_controllers_are_dropped_on_the_next_event() {
        let hub = LinkHub::new();
        let (a, _face) = hello(&hub, "creo-ui", "tab-a");
        let (_c, events, _seq) = controller(&hub);
        drop(events);
        hub.apply(&a, Inbound::Picking { active: true });
        assert_eq!(hub.controller_count(), 0);
    }

    #[test]
    fn surface_cmd_routes_commands_and_rejects_shapes_the_surface_would_drop() {
        let hub = LinkHub::new();
        let (a, mut face) = hello(&hub, "creo-ui", "tab-a");
        hub.apply(
            &a,
            Inbound::Fields {
                fields: vec![number_field("x", 0.0, 1.0)],
            },
        );
        for cmd in [
            Outbound::Pick { active: true },
            Outbound::Reset { id: None },
            Outbound::Reset {
                id: Some("x".into()),
            },
            Outbound::SelectNode {
                id: "card-0".into(),
            },
            Outbound::Get,
        ] {
            assert_eq!(hub.surface_cmd(Some(""), cmd.clone()), Ok("tab-a".into()));
            assert_eq!(face.try_recv().ok(), Some(cmd));
        }
        assert_eq!(
            hub.surface_cmd(
                Some("tab-a"),
                Outbound::Set {
                    id: "x".into(),
                    value: json!(-3)
                }
            ),
            Ok("tab-a".into())
        );
        assert_eq!(
            face.try_recv().ok(),
            Some(Outbound::Set {
                id: "x".into(),
                value: json!(0.0)
            }),
            "Controller の set も clamp を通る"
        );
        assert!(matches!(
            hub.surface_cmd(None, Outbound::SelectNode { id: String::new() }),
            Err(LinkError::InvalidCommand(_))
        ));
        assert!(matches!(
            hub.surface_cmd(
                None,
                Outbound::Reset {
                    id: Some(String::new())
                }
            ),
            Err(LinkError::InvalidCommand(_))
        ));
        assert!(matches!(
            hub.surface_cmd(
                None,
                Outbound::Set {
                    id: "nope".into(),
                    value: json!(1)
                }
            ),
            Err(LinkError::UnknownField { .. })
        ));
        assert!(matches!(
            hub.surface_cmd(Some("figma"), Outbound::Get),
            Err(LinkError::UnknownSurface { .. })
        ));
        assert!(face.try_recv().is_err(), "断った命令は面に送らない");
    }
}
