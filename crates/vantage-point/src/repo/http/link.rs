use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::extract::connect_info::ConnectInfo;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::daemon::link::{self, Inbound, LinkHub};
use crate::daemon::link_controller::{self, Reply};
use crate::daemon::server::DaemonState;

const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// 最初の text frame（`hello`）の読み。`role` が無い（または `"surface"`）なら面、`"controller"` なら Controller peer。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Hello {
    Surface {
        v: u64,
        app: String,
        surface: String,
    },
    Controller {
        v: u64,
        app: String,
        controller: String,
    },
    /// hello だが受けられない形（1002 で閉じる）
    Rejected(String),
}

/// 面の hello の形が合わなければ `None`（従来どおり捨てて次の frame を待つ）。
fn read_hello(text: &str) -> Option<Hello> {
    let raw: Value = serde_json::from_str(text).ok()?;
    if raw.get("t").and_then(Value::as_str) != Some("hello") {
        return None;
    }
    let role = match raw.get("role") {
        None | Some(Value::Null) => None,
        Some(Value::String(role)) => Some(role.clone()),
        Some(other) => {
            return Some(Hello::Rejected(format!(
                "Editor Link role must be a string (got {other})"
            )));
        }
    };
    match role.as_deref() {
        None | Some("surface") => match serde_json::from_value::<Inbound>(raw).ok()? {
            Inbound::Hello { v, app, surface } => Some(Hello::Surface { v, app, surface }),
            _ => None,
        },
        Some("controller") => {
            let Some(v) = raw.get("v").and_then(Value::as_u64) else {
                return Some(Hello::Rejected(
                    "controller hello needs a numeric `v`".into(),
                ));
            };
            let text = |key: &str| {
                raw.get(key)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            Some(Hello::Controller {
                v,
                app: text("app"),
                controller: text("controller"),
            })
        }
        Some(other) => Some(Hello::Rejected(format!(
            "unknown Editor Link role `{other}`"
        ))),
    }
}

/// `WebSocketUpgrade` を `Result` で受けるのは守りを先に置くため。素の extractor だと upgrade header の
/// 無い GET が 403 でなく 400 で返り、弾いた記録が残らない。
pub async fn link_handler(
    State(state): State<Arc<DaemonState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    if let Err(rejection) = link::admit(peer, origin.as_deref()) {
        tracing::warn!("Editor Link を拒否: {rejection}");
        return (StatusCode::FORBIDDEN, rejection.to_string()).into_response();
    }
    let ws = match ws {
        Ok(ws) => ws,
        Err(rejection) => return rejection.into_response(),
    };
    ws.on_upgrade(move |socket| serve_link(state, socket, peer))
}

async fn close_protocol(socket: &mut WebSocket, reason: String) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code: close_code::PROTOCOL,
            reason: reason.into(),
        })))
        .await;
}

async fn serve_link(state: Arc<DaemonState>, mut socket: WebSocket, peer: SocketAddr) {
    let hello = match tokio::time::timeout(HELLO_TIMEOUT, wait_for_hello(&mut socket)).await {
        Ok(Some(hello)) => hello,
        Ok(None) => return,
        Err(_) => {
            tracing::debug!(
                "Editor Link: hello が {}s 内に来ないので閉じる peer={peer}",
                HELLO_TIMEOUT.as_secs()
            );
            let _ = socket
                .send(Message::Close(Some(CloseFrame {
                    code: close_code::POLICY,
                    reason: "hello expected".into(),
                })))
                .await;
            return;
        }
    };
    match hello {
        Hello::Surface { v, app, surface } => {
            serve_surface(Arc::clone(&state.link), socket, peer, v, app, surface).await
        }
        Hello::Controller { v, app, controller } => {
            serve_controller(state, socket, peer, v, app, controller).await
        }
        Hello::Rejected(reason) => {
            tracing::warn!("Editor Link を閉じる: {reason} (peer={peer})");
            close_protocol(&mut socket, reason).await;
        }
    }
}

async fn serve_surface(
    hub: Arc<LinkHub>,
    mut socket: WebSocket,
    peer: SocketAddr,
    v: u64,
    app: String,
    surface: String,
) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let reg = match hub.connect(v, app.clone(), surface.clone(), tx) {
        Ok(reg) => reg,
        Err(e) => {
            tracing::warn!("Editor Link を閉じる: {e} (app={app} surface={surface} peer={peer})");
            close_protocol(&mut socket, e.to_string()).await;
            return;
        }
    };
    tracing::info!("Editor Link: 面を登録 app={app} surface={surface} peer={peer}");

    loop {
        tokio::select! {
            inbound = socket.recv() => match inbound {
                Some(Ok(Message::Text(text))) => match serde_json::from_str::<Inbound>(text.as_str()) {
                    Ok(msg) => hub.apply(&reg, msg),
                    Err(_) => tracing::debug!(
                        "Editor Link: 形の合わない message を捨てた surface={}",
                        reg.surface
                    ),
                },
                Some(Ok(Message::Close(_))) | None => break,
                Some(Err(e)) => {
                    tracing::debug!("Editor Link: 受信エラー surface={} {e}", reg.surface);
                    break;
                }
                Some(Ok(_)) => {}
            },
            outbound = rx.recv() => match outbound {
                Some(msg) => {
                    let Ok(text) = serde_json::to_string(&msg) else { continue };
                    if socket.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                // hub 側が送り口を落とした = 同じ surface id の新しい接続に置き換えられた
                None => break,
            },
        }
    }
    hub.disconnect(&reg);
    tracing::info!("Editor Link: 面が離れた surface={}", reg.surface);
}

/// 自動の送り直し（状態変化・lane 変化）は前回と同じなら送らない。`get` への返事は必ず送る。
/// lane（async lock）を先に読み、未送の `surface_event` の回収と hub の写しは `LinkHub` の同じ lock の中で取る
/// （`drain_events_and_view`）。hub は cache の更新と同じ lock の中で event を積むので、回収した分は写しに載り、
/// 回収していない分は写しより新しい — multi-thread runtime でも古い event が新しい hub_state の後に届かない。
async fn push_hub_state(
    state: &DaemonState,
    socket: &mut WebSocket,
    events: &mut mpsc::UnboundedReceiver<Value>,
    last: &mut Option<Value>,
    force: bool,
) -> Result<(), axum::Error> {
    let lanes = link_controller::LaneView::collect(state).await;
    let (pending, view) = state.link.drain_events_and_view(events);
    let next = link_controller::hub_state_value(view, &lanes);
    let flushed = !pending.is_empty();
    for msg in pending {
        socket.send(Message::Text(msg.to_string().into())).await?;
    }
    if !force && !flushed && last.as_ref() == Some(&next) {
        return Ok(());
    }
    let text = next.to_string();
    *last = Some(next);
    socket.send(Message::Text(text.into())).await
}

async fn serve_controller(
    state: Arc<DaemonState>,
    mut socket: WebSocket,
    peer: SocketAddr,
    v: u64,
    app: String,
    controller: String,
) {
    let hub = Arc::clone(&state.link);
    let (tx, mut events) = mpsc::unbounded_channel::<Value>();
    let (reg, mut seq) = match hub.connect_controller(v, controller.clone(), tx) {
        Ok(pair) => pair,
        Err(e) => {
            tracing::warn!(
                "Editor Link を閉じる: {e} (app={app} controller={controller} peer={peer})"
            );
            close_protocol(&mut socket, e.to_string()).await;
            return;
        }
    };
    // 初回 hub_state の前に張り、その間の lane 変化を取りこぼさない
    let mut lane_rx = state.lane_change_tx.subscribe();
    let mut lanes_open = true;
    let mut last: Option<Value> = None;
    tracing::info!(
        "Editor Link: controller を登録 app={app} controller={} peer={peer}",
        reg.controller
    );

    if push_hub_state(&state, &mut socket, &mut events, &mut last, true)
        .await
        .is_ok()
    {
        loop {
            // 状態の送り直しを先に。push_hub_state が未送の surface_event を先に流すので、順は崩れない
            let sent = tokio::select! {
                biased;
                changed = seq.changed() => match changed {
                    Ok(()) => push_hub_state(&state, &mut socket, &mut events, &mut last, false).await,
                    Err(_) => break,
                },
                lane = lane_rx.recv(), if lanes_open => match lane {
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        push_hub_state(&state, &mut socket, &mut events, &mut last, false).await
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        lanes_open = false;
                        Ok(())
                    }
                },
                event = events.recv() => match event {
                    Some(msg) => {
                        // controller の見え方は「最後の hub_state + その後の event」なので、次の hub_state は必ず送る
                        last = None;
                        socket.send(Message::Text(msg.to_string().into())).await
                    }
                    // hub が送り口を落とした（登録が外れた）
                    None => break,
                },
                inbound = socket.recv() => match inbound {
                    Some(Ok(Message::Text(text))) => {
                        match link_controller::handle_command(&state, &reg.controller, text.as_str())
                            .await
                        {
                            Some(Reply::HubState) => {
                                push_hub_state(&state, &mut socket, &mut events, &mut last, true).await
                            }
                            Some(Reply::Send(msg)) => {
                                socket.send(Message::Text(msg.to_string().into())).await
                            }
                            None => Ok(()),
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(e)) => {
                        tracing::debug!(
                            "Editor Link: 受信エラー controller={} {e}",
                            reg.controller
                        );
                        break;
                    }
                    Some(Ok(_)) => Ok(()),
                },
            };
            if sent.is_err() {
                break;
            }
        }
    }
    hub.disconnect_controller(&reg);
    tracing::info!(
        "Editor Link: controller が離れた controller={}",
        reg.controller
    );
}

async fn wait_for_hello(socket: &mut WebSocket) -> Option<Hello> {
    loop {
        match socket.recv().await? {
            Ok(Message::Text(text)) => {
                if let Some(hello) = read_hello(text.as_str()) {
                    return Some(hello);
                }
            }
            Ok(Message::Close(_)) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::link::LINK_VERSION;
    use axum::Router;
    use axum::routing::get;
    use futures::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio::net::TcpStream;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use tokio_tungstenite::tungstenite::{self, Message as WsMessage};
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

    type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

    async fn spawn_link_server() -> (Arc<DaemonState>, SocketAddr) {
        spawn_link_server_with(None).await
    }

    async fn spawn_link_server_with(
        store: Option<crate::capability::WiremsgStore>,
    ) -> (Arc<DaemonState>, SocketAddr) {
        let state = crate::daemon::server::build_test_daemon_state_with_wire_store(store).await;
        let app = Router::new()
            .route("/link", get(link_handler))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("serve");
        });
        (state, addr)
    }

    async fn connect(addr: SocketAddr, origin: Option<&str>) -> Result<Client, tungstenite::Error> {
        let mut req = format!("ws://{addr}/link")
            .into_client_request()
            .expect("request");
        if let Some(origin) = origin {
            req.headers_mut()
                .insert("Origin", origin.parse().expect("origin header"));
        }
        tokio_tungstenite::connect_async(req)
            .await
            .map(|(ws, _)| ws)
    }

    async fn send_json(ws: &mut Client, v: Value) {
        ws.send(WsMessage::Text(v.to_string().into()))
            .await
            .expect("send");
    }

    async fn recv_json(ws: &mut Client) -> Value {
        loop {
            match tokio::time::timeout(Duration::from_secs(3), ws.next())
                .await
                .expect("frame within 3s")
                .expect("stream open")
                .expect("frame ok")
            {
                WsMessage::Text(t) => return serde_json::from_str(t.as_str()).expect("json"),
                WsMessage::Close(frame) => panic!("closed: {frame:?}"),
                _ => {}
            }
        }
    }

    async fn wait_until(mut cond: impl FnMut() -> bool) {
        for _ in 0..200 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition not met within 2s");
    }

    #[tokio::test]
    async fn rejects_foreign_origin_before_upgrade() {
        let (_state, addr) = spawn_link_server().await;
        match connect(addr, Some("https://evil.example")).await {
            Err(tungstenite::Error::Http(resp)) => {
                assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            }
            other => panic!("expected 403, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn registers_surface_and_pumps_both_directions() {
        let (state, addr) = spawn_link_server().await;
        let mut ws = connect(addr, Some("http://localhost:5173"))
            .await
            .expect("loopback + localhost origin は通る");
        send_json(
            &mut ws,
            json!({"t": "hello", "v": LINK_VERSION, "app": "creo-ui", "surface": "tab-1"}),
        )
        .await;
        send_json(&mut ws, json!({"t": "mode", "mode": "on"})).await;
        send_json(
            &mut ws,
            json!({"t": "fields", "fields": [
                {"id": "sb.text.base", "label": "Text", "type": "number", "semantic": "size",
                 "constraints": {"min": 0.5, "max": 2.0}, "initial": 1.0}
            ]}),
        )
        .await;
        send_json(&mut ws, json!({"t": "selection", "selection": null})).await;
        send_json(
            &mut ws,
            json!({"t": "values", "values": {"sb.text.base": 1.0}}),
        )
        .await;

        let hub = state.link.clone();
        wait_until(|| hub.surfaces().iter().any(|s| s.fields == 1)).await;
        let (status, detail) = hub.health();
        assert_eq!(status, "connected");
        assert_eq!(detail["active"], json!("creo-ui"));

        let out = hub.set(None, "sb.text.base", json!(5)).expect("set");
        assert!(out.clamped);
        assert_eq!(
            recv_json(&mut ws).await,
            json!({"t": "set", "id": "sb.text.base", "value": 2.0})
        );

        let hub2 = hub.clone();
        let reader = tokio::spawn(async move { hub2.snapshot(None, Duration::from_secs(3)).await });
        assert_eq!(recv_json(&mut ws).await, json!({"t": "get"}));
        send_json(
            &mut ws,
            json!({"t": "values", "values": {"sb.text.base": 2.0}}),
        )
        .await;
        let snap = reader.await.expect("join").expect("snapshot");
        assert_eq!(snap.app, "creo-ui");
        assert_eq!(snap.values.get("sb.text.base"), Some(&json!(2.0)));

        send_json(
            &mut ws,
            json!({"t": "set", "id": "sb.text.base", "value": 0.75}),
        )
        .await;
        wait_until(|| hub.surfaces().len() == 1 && futures::executor::block_on(async { true }))
            .await;

        ws.close(None).await.expect("close");
        wait_until(|| hub.surfaces().is_empty()).await;
        assert_eq!(hub.health().0, "idle");
    }

    #[tokio::test]
    async fn closes_on_unsupported_version() {
        let (state, addr) = spawn_link_server().await;
        let mut ws = connect(addr, None)
            .await
            .expect("非ブラウザ（Origin 無し）は通る");
        send_json(
            &mut ws,
            json!({"t": "hello", "v": 99, "app": "x", "surface": "s"}),
        )
        .await;
        let frame = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await
            .expect("frame")
            .expect("open")
            .expect("ok");
        match frame {
            WsMessage::Close(Some(close)) => {
                assert_eq!(close.code, CloseCode::Protocol);
                assert!(
                    close.reason.contains("unsupported Editor Link version 99"),
                    "{}",
                    close.reason
                );
            }
            other => panic!("expected close, got {other:?}"),
        }
        assert!(state.link.surfaces().is_empty());
    }

    #[tokio::test]
    async fn reconnect_replaces_and_closes_the_old_socket() {
        let (state, addr) = spawn_link_server().await;
        let mut old = connect(addr, Some(link::VP_APP_ORIGIN))
            .await
            .expect("vp-app origin");
        send_json(
            &mut old,
            json!({"t": "hello", "v": 1, "app": "Vantage Point", "surface": "vp-app#0"}),
        )
        .await;
        wait_until(|| state.link.surfaces().len() == 1).await;
        let mut new = connect(addr, Some(link::VP_APP_ORIGIN))
            .await
            .expect("second");
        send_json(
            &mut new,
            json!({"t": "hello", "v": 1, "app": "Vantage Point", "surface": "vp-app#0"}),
        )
        .await;
        send_json(&mut new, json!({"t": "mode", "mode": "on"})).await;
        wait_until(|| {
            state
                .link
                .surfaces()
                .first()
                .is_some_and(|s| s.mode == link::Mode::On)
        })
        .await;
        let ended = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match old.next().await {
                    None | Some(Err(_)) | Some(Ok(WsMessage::Close(_))) => break true,
                    Some(Ok(_)) => continue,
                }
            }
        })
        .await
        .expect("old socket ends");
        assert!(ended);
        assert_eq!(state.link.surfaces().len(), 1, "置き換えで 1 面のまま");
    }

    async fn mem_store() -> crate::capability::WiremsgStore {
        let db = crate::db::VpDb::connect_mem().await.expect("connect_mem");
        db.define_schema().await.expect("define_schema");
        crate::capability::WiremsgStore::new(Arc::new(db.inner().clone()))
            .await
            .expect("WiremsgStore::new")
    }

    async fn add_lane(state: &DaemonState, repo: &str, name: &str, created_at: &str) {
        let info: crate::repo::lane::LaneInfo = serde_json::from_value(json!({
            "address": {"repo": repo, "name": name},
            "state": crate::repo::lane::LaneState::Running,
            "agent": "claude",
            "created_at": created_at,
            "cwd": format!("/repos/{repo}"),
        }))
        .expect("lane info");
        state
            .lane_registry
            .as_ref()
            .expect("lane registry")
            .write()
            .await
            .entry(format!("/repos/{repo}"))
            .or_default()
            .push(info);
    }

    /// 面を 1 つ繋ぎ、hello から snapshot まで送る（creo-ui `sendHello` + `sendSnapshot` の順）。
    async fn surface(addr: SocketAddr, app: &str, id: &str, mode: &str) -> Client {
        let mut ws = connect(addr, Some("http://localhost:5173"))
            .await
            .expect("surface");
        send_json(
            &mut ws,
            json!({"t": "hello", "v": 1, "app": app, "surface": id}),
        )
        .await;
        send_json(&mut ws, json!({"t": "mode", "mode": mode})).await;
        send_json(
            &mut ws,
            json!({"t": "fields", "fields": [
                {"id": "comp.card.pad", "label": "pad", "type": "number", "semantic": "space",
                 "constraints": {"min": 0, "max": 32}, "initial": 16, "cssVar": "--_card__pad"}
            ]}),
        )
        .await;
        send_json(&mut ws, json!({"t": "selection", "selection": null})).await;
        send_json(
            &mut ws,
            json!({"t": "values", "values": {"comp.card.pad": 16}}),
        )
        .await;
        ws
    }

    async fn controller(addr: SocketAddr) -> Client {
        let mut ws = connect(addr, None).await.expect("controller");
        send_json(
            &mut ws,
            json!({"t": "hello", "v": 1, "role": "controller", "app": "Creo Inspector",
                   "controller": "creo-inspector#12345"}),
        )
        .await;
        ws
    }

    /// 条件に合う frame まで読み飛ばす（hub_state と surface_event は別の通り道で届くので順は問わない）。
    async fn recv_until(ws: &mut Client, mut pred: impl FnMut(&Value) -> bool) -> Value {
        for _ in 0..50 {
            let v = recv_json(ws).await;
            if pred(&v) {
                return v;
            }
        }
        panic!("no matching frame within 50 frames");
    }

    fn is_t(v: &Value, t: &str) -> bool {
        v["t"] == json!(t)
    }

    async fn expect_close(ws: &mut Client, needle: &str) {
        let frame = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await
            .expect("frame")
            .expect("open")
            .expect("ok");
        match frame {
            WsMessage::Close(Some(close)) => {
                assert_eq!(close.code, CloseCode::Protocol);
                assert!(close.reason.contains(needle), "{}", close.reason);
            }
            other => panic!("expected close, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn controller_hello_is_validated_with_protocol_close() {
        let (state, addr) = spawn_link_server().await;
        for (hello, needle) in [
            (
                json!({"t": "hello", "v": 2, "role": "controller", "app": "x", "controller": "c"}),
                "unsupported Editor Link version 2",
            ),
            (
                json!({"t": "hello", "v": 1, "role": "controller", "app": "x", "controller": ""}),
                "non-empty `controller`",
            ),
            (
                json!({"t": "hello", "role": "controller", "app": "x", "controller": "c"}),
                "numeric `v`",
            ),
            (
                json!({"t": "hello", "v": 1, "role": "spectator", "app": "x"}),
                "unknown Editor Link role",
            ),
            (
                json!({"t": "hello", "v": 1, "role": 123, "app": "x", "surface": "s"}),
                "role must be a string",
            ),
        ] {
            let mut ws = connect(addr, None).await.expect("connect");
            send_json(&mut ws, hello).await;
            expect_close(&mut ws, needle).await;
        }
        assert_eq!(state.link.controller_count(), 0);
        assert!(state.link.surfaces().is_empty());
    }

    #[tokio::test]
    async fn controller_gets_hub_state_with_surfaces_lanes_and_active_lane() {
        let (state, addr) = spawn_link_server().await;
        add_lane(&state, "vantage-point", "lead", "2026-12-01T00:00:00Z").await;
        let _vp = surface(addr, "Vantage Point", "vp-app#0", "on").await;
        let hub = state.link.clone();
        wait_until(|| hub.surfaces().iter().any(|s| s.fields == 1)).await;

        let mut c = controller(addr).await;
        let first = recv_json(&mut c).await;
        assert_eq!(first["t"], json!("hub_state"));
        assert_eq!(first["hub"], json!("vp-daemon"));
        assert_eq!(first["activeSurface"], json!("vp-app#0"));
        assert_eq!(first["lanes"], json!(["agent@vantage-point"]));
        assert_eq!(first["activeLane"], json!("agent@vantage-point"));
        let s = &first["surfaces"][0];
        assert_eq!(s["surface"], json!("vp-app#0"));
        assert_eq!(s["app"], json!("Vantage Point"));
        assert_eq!(s["mode"], json!("on"));
        assert_eq!(s["picking"], json!(false));
        assert_eq!(s["selection"], Value::Null);
        assert_eq!(s["values"], json!({"comp.card.pad": 16}));
        assert_eq!(s["tree"], json!([]));
        assert_eq!(s["fields"][0]["id"], json!("comp.card.pad"));
        assert_eq!(hub.controller_count(), 1);

        add_lane(&state, "creo-ui", "lead", "2026-12-02T00:00:00Z").await;
        state
            .lane_change_tx
            .send("/repos/creo-ui".into())
            .expect("lane change");
        let next = recv_until(&mut c, |v| is_t(v, "hub_state")).await;
        assert_eq!(
            next["lanes"],
            json!(["agent@creo-ui", "agent@vantage-point"]),
            "lane の変化で送り直す"
        );
        assert_eq!(
            next["activeLane"],
            json!("agent@vantage-point"),
            "active な面の repo"
        );

        send_json(&mut c, json!({"t": "get"})).await;
        assert_eq!(
            recv_until(&mut c, |v| is_t(v, "hub_state")).await,
            next,
            "get は変化が無くても返す"
        );

        c.close(None).await.expect("close");
        wait_until(|| hub.controller_count() == 0).await;
    }

    #[tokio::test]
    async fn recorded_active_lane_change_is_pushed_to_controllers() {
        let (state, addr) = spawn_link_server().await;
        add_lane(&state, "vantage-point", "lead", "2026-12-01T00:00:00Z").await;
        add_lane(&state, "vantage-point", "side", "2026-12-02T00:00:00Z").await;
        let _vp = surface(addr, "Vantage Point", "vp-app#0", "on").await;
        wait_until(|| state.link.surfaces().iter().any(|s| s.fields == 1)).await;
        let mut c = controller(addr).await;
        assert_eq!(
            recv_until(&mut c, |v| is_t(v, "hub_state")).await["activeLane"],
            json!("agent@vantage-point")
        );
        // daemon-control `lanes/set_active` が成功後に呼ぶのと同じ口
        state
            .daemon_cap
            .as_ref()
            .expect("daemon cap")
            .read()
            .await
            .set_active_lane("/repos/vantage-point", "vantage-point/lane/side")
            .await
            .expect("set active lane");
        state.link.notify_external_change();
        assert_eq!(
            recv_until(&mut c, |v| is_t(v, "hub_state")).await["activeLane"],
            json!("agent@vantage-point/side"),
            "vp-app で lane を切り替えると Inspector の activeLane も追う"
        );
    }

    #[tokio::test]
    async fn controller_drives_surface_and_sees_its_events() {
        let (state, addr) = spawn_link_server().await;
        let mut face = surface(addr, "creo-ui", "creo-ui-site", "off").await;
        let hub = state.link.clone();
        wait_until(|| hub.surfaces().iter().any(|s| s.fields == 1)).await;
        let mut c = controller(addr).await;
        assert!(is_t(&recv_json(&mut c).await, "hub_state"));

        let cmd = |cmd: Value| json!({"t": "surface_cmd", "surface": "creo-ui-site", "cmd": cmd});
        send_json(
            &mut c,
            cmd(json!({"t": "set", "id": "comp.card.pad", "value": 99})),
        )
        .await;
        assert_eq!(
            recv_json(&mut face).await,
            json!({"t": "set", "id": "comp.card.pad", "value": 32.0}),
            "Controller の set も clamp を通る"
        );
        assert_eq!(
            recv_until(&mut c, |v| is_t(v, "surface_event")).await,
            json!({"t": "surface_event", "surface": "creo-ui-site",
                   "event": {"t": "set", "id": "comp.card.pad", "value": 32.0}})
        );

        for (sent, expect) in [
            (
                json!({"t": "pick", "active": true}),
                json!({"t": "pick", "active": true}),
            ),
            (json!({"t": "reset"}), json!({"t": "reset"})),
            (
                json!({"t": "reset", "id": "comp.card.pad"}),
                json!({"t": "reset", "id": "comp.card.pad"}),
            ),
            (
                json!({"t": "select_node", "id": "card-0"}),
                json!({"t": "select_node", "id": "card-0"}),
            ),
            (json!({"t": "get"}), json!({"t": "get"})),
        ] {
            send_json(&mut c, cmd(sent)).await;
            assert_eq!(recv_json(&mut face).await, expect);
        }

        send_json(&mut c, cmd(json!({"t": "mode", "mode": "on"}))).await;
        assert_eq!(
            recv_json(&mut face).await,
            json!({"t": "mode", "mode": "on"})
        );
        // surface_event と hub_state は別の通り道（mpsc / watch）なので順は問わない
        let (mut mode_event, mut on_state) = (None, None);
        while mode_event.is_none() || on_state.is_none() {
            let v = recv_json(&mut c).await;
            if is_t(&v, "surface_event") {
                mode_event = Some(v["event"].clone());
            } else if is_t(&v, "hub_state") && v["surfaces"][0]["mode"] == json!("on") {
                on_state = Some(v);
            }
        }
        assert_eq!(
            mode_event,
            Some(json!({"t": "mode", "mode": "on"})),
            "面は hub の mode を echo しないので hub が写す"
        );
        assert_eq!(
            on_state.expect("hub_state")["activeSurface"],
            json!("creo-ui-site")
        );

        // 面起点の出来事（creo-ui が pick への反応として送るもの）
        send_json(&mut face, json!({"t": "picking", "active": true})).await;
        send_json(
            &mut face,
            json!({"t": "tree", "nodes": [{"id": "card-0", "componentId": "card", "label": "Card",
                                         "count": 1, "knobCount": 1, "children": []}]}),
        )
        .await;
        assert_eq!(
            recv_until(&mut c, |v| is_t(v, "surface_event")).await["event"],
            json!({"t": "picking", "active": true})
        );
        assert_eq!(
            recv_until(&mut c, |v| is_t(v, "surface_event")).await["event"]["t"],
            json!("tree")
        );

        // 切れている面・知らない field でも Controller は切れず、hub_state で同期し直す
        send_json(
            &mut c,
            json!({"t": "surface_cmd", "surface": "figma", "cmd": {"t": "get"}}),
        )
        .await;
        let resync = recv_until(&mut c, |v| is_t(v, "hub_state")).await;
        assert_eq!(resync["surfaces"][0]["picking"], json!(true));
        assert_eq!(resync["surfaces"][0]["tree"][0]["id"], json!("card-0"));
        send_json(&mut c, cmd(json!({"t": "set", "id": "nope", "value": 1}))).await;
        assert!(is_t(
            &recv_until(&mut c, |v| is_t(v, "hub_state")).await,
            "hub_state"
        ));
        send_json(&mut c, json!({"t": "get"})).await;
        assert!(is_t(
            &recv_until(&mut c, |v| is_t(v, "hub_state")).await,
            "hub_state"
        ));
        assert_eq!(hub.controller_count(), 1);
    }

    #[tokio::test]
    async fn controller_focus_switches_active_surface_and_rebroadcasts() {
        let (state, addr) = spawn_link_server().await;
        let _a = surface(addr, "creo-ui", "creo-ui-site", "off").await;
        let _b = surface(addr, "Vantage Point", "vp-app#0", "on").await;
        let hub = state.link.clone();
        wait_until(|| hub.surfaces().iter().filter(|s| s.fields == 1).count() == 2).await;
        wait_until(|| hub.active_surface().as_deref() == Some("vp-app#0")).await;

        let mut c = controller(addr).await;
        let mut watcher = controller(addr).await;
        assert_eq!(recv_json(&mut c).await["activeSurface"], json!("vp-app#0"));
        assert_eq!(
            recv_json(&mut watcher).await["activeSurface"],
            json!("vp-app#0")
        );

        send_json(&mut c, json!({"t": "focus", "surface": "creo-ui"})).await;
        for ws in [&mut c, &mut watcher] {
            let st = recv_until(ws, |v| {
                is_t(v, "hub_state") && v["activeSurface"] == json!("creo-ui-site")
            })
            .await;
            assert_eq!(
                st["activeSurface"],
                json!("creo-ui-site"),
                "全 controller に配られる"
            );
        }
        assert_eq!(hub.active_surface().as_deref(), Some("creo-ui-site"));

        send_json(&mut c, json!({"t": "focus", "surface": "figma"})).await;
        let st = recv_until(&mut c, |v| is_t(v, "hub_state")).await;
        assert_eq!(
            st["activeSurface"],
            json!("creo-ui-site"),
            "対象が無い focus は切断せず最新の hub_state を返す"
        );
    }

    fn review(target: Option<&str>) -> Value {
        let mut v = json!({
            "t": "review",
            "surface": "creo-ui-site",
            "app": "creo-ui",
            "note": "Card の余白と角丸をこの値に合わせて token / CSS に反映してほしい",
            "selection": {"targetId": "Card", "componentId": "card", "fieldIds": ["comp.card.pad"]},
            "changes": [
                {"id": "comp.card.pad", "label": "pad", "cssVar": "--_card__pad", "initial": 16, "value": 20}
            ]
        });
        if let Some(t) = target {
            v["targetLane"] = json!(t);
        }
        v
    }

    #[tokio::test]
    async fn review_is_relayed_to_the_target_lane_as_a_command_request() {
        let store = mem_store().await;
        let (state, addr) = spawn_link_server_with(Some(store.clone())).await;
        add_lane(&state, "creo-ui", "lead", "2026-12-01T00:00:00Z").await;
        let mut c = controller(addr).await;
        assert!(is_t(&recv_json(&mut c).await, "hub_state"));

        send_json(&mut c, review(Some("creo-ui"))).await;
        let ack = recv_until(&mut c, |v| is_t(v, "review_ack")).await;
        assert_eq!(ack["ok"], json!(true), "{ack}");
        assert_eq!(ack["deliveredTo"], json!("agent@creo-ui"));
        let id = ack["messageId"].as_str().expect("messageId").to_string();

        let inbox = store.recv("agent@creo-ui").await.expect("recv");
        assert_eq!(inbox.len(), 1);
        let msg = &inbox[0];
        assert_eq!(msg.id, id);
        assert_eq!(msg.from, "creo-inspector@link");
        assert_eq!(msg.body["category"], json!("command"));
        assert_eq!(msg.body["kind"], json!("request"));
        assert_eq!(msg.body["topic"], json!("editor-link-review"));
        let md = msg.body["message"].as_str().expect("markdown");
        assert!(
            md.contains("| `comp.card.pad` | pad | `--_card__pad` | 16 → 20 |"),
            "{md}"
        );
        assert!(md.contains("> Card の余白"), "{md}");
        assert_eq!(msg.body["review"]["changes"][0]["value"], json!(20));
        assert_eq!(
            msg.body["review"]["selection"]["componentId"],
            json!("card")
        );
        assert_eq!(msg.body["review"]["surface"], json!("creo-ui-site"));
        assert!(
            msg.body["review"].get("targetLane").is_none(),
            "宛先は wire の to が持つ"
        );
    }

    #[tokio::test]
    async fn review_falls_back_to_active_lane_and_reports_missing_targets() {
        let store = mem_store().await;
        let (state, addr) = spawn_link_server_with(Some(store.clone())).await;
        let mut c = controller(addr).await;
        assert!(is_t(&recv_json(&mut c).await, "hub_state"));

        send_json(&mut c, review(None)).await;
        assert_eq!(
            recv_until(&mut c, |v| is_t(v, "review_ack")).await,
            json!({"t": "review_ack", "ok": false, "error": "no target lane available"})
        );

        add_lane(&state, "vantage-point", "lead", "2026-12-01T00:00:00Z").await;
        add_lane(&state, "creo-ui", "lead", "2026-12-02T00:00:00Z").await;
        add_lane(&state, "creo-ui", "tokens", "2026-12-03T00:00:00Z").await;
        state
            .daemon_cap
            .as_ref()
            .expect("daemon cap")
            .read()
            .await
            .set_active_lane("/repos/creo-ui", "creo-ui/lane/tokens")
            .await
            .expect("set active lane");
        let _face = surface(addr, "creo-ui", "creo-ui-site", "on").await;
        wait_until(|| state.link.surfaces().iter().any(|s| s.fields == 1)).await;

        send_json(&mut c, review(Some("  "))).await;
        let ack = recv_until(&mut c, |v| is_t(v, "review_ack")).await;
        assert_eq!(ack["ok"], json!(true), "{ack}");
        assert_eq!(
            ack["deliveredTo"],
            json!("agent@creo-ui/tokens"),
            "空の targetLane は activeLane（active な面の repo の記録 active lane）"
        );
        assert_eq!(
            store
                .recv("agent@creo-ui/tokens")
                .await
                .expect("recv")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn review_without_wire_store_is_refused() {
        let (_state, addr) = spawn_link_server().await;
        let mut c = controller(addr).await;
        assert!(is_t(&recv_json(&mut c).await, "hub_state"));
        send_json(&mut c, review(Some("agent@creo-ui"))).await;
        assert_eq!(
            recv_until(&mut c, |v| is_t(v, "review_ack")).await,
            json!({"t": "review_ack", "ok": false, "error": "wire store unavailable"})
        );
    }
}
