//! daemon 中央 wire store のハンドラ群 (R2-a、 設計 mem_1CbvcJj4ppU3QKH9d7xMpT)
//!
//! wiremsg R2-a で wire store は daemon (`db/machine/`) に中央化された。
//! 本 module は store 直結のロジック層 (`*_store` 関数) と [`dispatch_wire`] を提供する。呼び手は
//! daemon の "wire" channel（`handle_wire_channel`）と、federation relay の inbound（`run_daemon`、
//! `repo/server.rs`）の 2 つ（旧 axum wrapper は doc 45 段 4 で撤去済）。
//! repo 側 (`wire_relay::handle_wire_*`) はアドレス正規化のみ行い、 QUIC でここへ relay
//! する薄い proxy ([`crate::repo::daemon_wire`])。7b（doc 61）で `repo/routes/wire.rs` から移設。
//!
//! ## アドレス規約 (N1: canonical = qualified 一本)
//!
//! 正規化 (bare `"agent"` → `"agent@<repo>"`) は repo 文脈を持つ repo の入口で
//! 行う。 daemon は文脈を持たないため正規化せず、 曖昧な bare `"agent"` を
//! **reject** する ([`validate_addr`])。
//!
//! ## local_seq のマシン大域単調性
//!
//! daemon が唯一の writer になったことで、 [`WiremsgStore`] の AtomicU64 採番が
//! そのまま「マシン大域で厳密単調」を満たす (設計決定 C1 の帰結、 追加コード不要)。

use crate::capability::{WireNotifier, WiremsgStore};

/// 空文字・空白のみ、および bare `"agent"` を reject する (daemon は repo 文脈が無く正規化できない)
fn validate_addr(addr: &str) -> Result<(), String> {
    let trimmed = addr.trim();
    if trimmed.is_empty() {
        return Err("wire: 空の agent address は指定できません".to_string());
    }
    if trimmed == "agent" {
        return Err(
            "wire: bare \"agent\" は中央 store では曖昧です。 repo (port 33000 台) 経由で送るか、 \
             qualified 形 (agent@<repo>) を指定してください"
                .to_string(),
        );
    }
    Ok(())
}

/// wire message の `body` を JSON object に正規化する (unison_server から R2-a で移設)。
///
/// - `None` (省略時) → 空 object `{}`
/// - `String(s)` → MCP client が JSON object を文字列化して送ってきた場合は parse して救済し、
///   文字列化 JSON 配列 (`"[1, 2]"`) は Err で弾き、平文メッセージ文字列は `{"message": s}` に自動ラップする。
/// - それ以外の非 object 値 (配列・数値・真偽値・null) → Err (`wire_messages.body` は SurrealDB 上 `TYPE object`)。
pub(crate) fn coerce_wire_body(
    raw: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let body = match raw {
        // 省略時は空 object。
        None => return Ok(serde_json::json!({})),
        // string で来たら JSON object なら救済し、JSON 配列は弾き、平文文字列は { "message": s } に包む。
        Some(serde_json::Value::String(s)) => match serde_json::from_str::<serde_json::Value>(&s) {
            Ok(v @ serde_json::Value::Object(_)) => v,
            Ok(serde_json::Value::Array(_)) => {
                return Err(format!(
                    "wire_send: body は JSON object またはメッセージ文字列であるべきですが配列を受信しました ({s})"
                ));
            }
            _ => serde_json::json!({ "message": s }),
        },
        Some(v) => v,
    };
    if !body.is_object() {
        return Err(format!(
            "wire_send: body は JSON object であるべきですが object でない値を受信しました ({body})"
        ));
    }
    Ok(body)
}

/// wiremsg を送信する (= 新規 thread の root、 または `reply_to` 指定で reply)
///
/// payload: `{ from, to: [..], body, reply_to? }` — アドレスは qualified 前提
/// (bare は [`validate_addr`] で reject)。
///
/// Operations:
/// - `reply_to` なし → `WiremsgStore::send_root` (root message を INSERT、 `prev = None`)
/// - `reply_to` あり → `WiremsgStore::send_reply` (reply message を INSERT、 reply-all 展開)
/// - 送信後、 notify 対象の待機中 long-poll ([`wire_recv_store`]) を `WireNotifier` で起こす
pub(crate) async fn wire_send_store(
    store: &WiremsgStore,
    notifier: &WireNotifier,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let from = payload
        .get("from")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_send: 'from' required".to_string())?
        .to_string();
    validate_addr(&from)?;
    let to: Vec<String> = payload
        .get("to")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    for addr in &to {
        validate_addr(addr)?;
    }
    let body = coerce_wire_body(payload.get("body").cloned())?;
    let reply_to = payload
        .get("reply_to")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    match reply_to {
        // ---- reply ----
        Some(prev_id) => {
            let msg = store
                .send_reply(&from, &to, body, &prev_id)
                .await
                .map_err(|e| format!("wire_send (reply) failed: {e}"))?;
            // notify 対象 = reply の to。 send_reply の carry-forward で確定済の参加者集合で、
            // 送信者と left は既に除外済。 thread 全走査は不要 (prev carry-forward の帰結)。
            for agent in &msg.to {
                notifier.notify(agent).await;
            }
            Ok(serde_json::json!({
                "status": "ok",
                "id": msg.id,
                "prev": msg.prev,
                "local_seq": msg.local_seq,
                "notified": msg.to.len(),
            }))
        }
        // ---- new thread (root) ----
        None => {
            let msg = store
                .send_root(&from, &to, body)
                .await
                .map_err(|e| format!("wire_send (root) failed: {e}"))?;
            // 受信者 (= msg.to、new_root で送信者の全エイリアスと重複は除外済) を notify
            let from_canon =
                crate::capability::wiremsg_store::WireMessage::canonicalize_query_agent(&from);
            let recipients: Vec<&String> = msg
                .to
                .iter()
                .filter(|a| {
                    crate::capability::wiremsg_store::WireMessage::canonicalize_query_agent(a)
                        != from_canon
                })
                .collect();
            for agent in &recipients {
                notifier.notify(agent).await;
            }
            Ok(serde_json::json!({
                "status": "ok",
                "id": msg.id,
                "prev": serde_json::Value::Null,
                "local_seq": msg.local_seq,
                "notified": recipients.len(),
            }))
        }
    }
}

/// wiremsg を受信する (= 呼び出し agent の参加 thread の未読 message を long-poll で取得)
///
/// payload: `{ agent, timeout? }` (timeout default 5s / max 30s)
///
/// Operations:
/// 1. `agent` 宛 (`to_addrs ∋ agent`) で `local_seq > read_cursor` の未読 message を取得
/// 2. 未読があれば返却 → 取得した最新 message の `local_seq` まで cursor を前進
/// 3. 未読が無ければ `WireNotifier` で待機 (timeout あり)、 notify で起床して再 poll
///
/// 取りこぼし防止のため、 `notified()` future を **store poll の前に** 生成する
/// (= `WireNotifier` の struct doc 参照)。
pub(crate) async fn wire_recv_store(
    store: &WiremsgStore,
    notifier: &WireNotifier,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let agent = payload
        .get("agent")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_recv: 'agent' required".to_string())?
        .to_string();
    validate_addr(&agent)?;
    // timeout は msg_recv と同じ default 5s / max 30s
    let timeout_secs = payload
        .get("timeout")
        .and_then(|v| v.as_u64())
        .unwrap_or(5)
        .min(30);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);

    loop {
        // 取りこぼし防止: poll の前に待機 future を準備しておく
        // (poll と await の隙間に来た wire_send notify も拾えるようにする)。
        let notify = notifier.handle(&agent).await;
        let notified = notify.notified();
        tokio::pin!(notified);

        // 未読 message を取得 + read_cursor 前進 (store.recv が両方まとめて実施)。
        let unread = store
            .recv(&agent)
            .await
            .map_err(|e| format!("wire_recv failed: {e}"))?;

        if !unread.is_empty() {
            let value = serde_json::to_value(&unread)
                .map_err(|e| format!("wire_recv serialize failed: {e}"))?;
            return Ok(serde_json::json!({
                "messages": value,
                "count": unread.len(),
            }));
        }

        // 未読なし: deadline まで notify を待つ
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Ok(serde_json::json!({
                "messages": [],
                "count": 0,
                "reason": "timeout",
            }));
        }
        // notify が来たら再 poll、 timeout したら次ループで deadline 判定 → timeout 返却。
        let _ = tokio::time::timeout(remaining, notified).await;
    }
}

/// wiremsg の ancestor-chain (系譜) を取得する (read-only、 cursor 不触り)
///
/// payload: `{ message_id }`。 指定 message から `prev` を root まで辿った系譜
/// (root-first・chronological) を返す。
pub(crate) async fn wire_thread_store(
    store: &WiremsgStore,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let message_id = payload
        .get("message_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_thread: 'message_id' required".to_string())?
        .to_string();

    let chain = store
        .ancestor_chain(&message_id)
        .await
        .map_err(|e| format!("wire_thread failed: {e}"))?;
    let value =
        serde_json::to_value(&chain).map_err(|e| format!("wire_thread serialize failed: {e}"))?;
    Ok(serde_json::json!({
        "status": "ok",
        "messages": value,
        "count": chain.len(),
    }))
}

/// wire history handler (read-only、 GUI inbox 表示用 — doc 34 §4 V1)
///
/// payload: `{agent, limit?}`。 agent が関与する直近 message(送受信両方)を新しい順で返す。
/// 各 message に GUI 描画用の derive flag を添える:
/// - `inbound`: `to` に当該 lane のエイリアスが含まれるか(受信) / 送信か
/// - `acked`: この agent が ack 済みか(command の「要 ack」badge 用)
///
/// **cursor は一切動かさない** — wire_recv と違い、 GUI が覗いても lane の claude の未読は
/// 減らない(per-agent 単一 cursor の横取り禁止)。
pub(crate) async fn wire_history_store(
    store: &WiremsgStore,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let agent = payload
        .get("agent")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_history: 'agent' required".to_string())?
        .to_string();
    validate_addr(&agent)?;
    // limit は 1..=100 に clamp(default 30 = GUI inbox 1 画面分)
    let limit = payload
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(30)
        .clamp(1, 100);

    let msgs = store
        .history_for_agent(&agent, limit)
        .await
        .map_err(|e| format!("wire_history failed: {e}"))?;
    let ids: Vec<String> = msgs.iter().map(|m| m.id.clone()).collect();
    let acked: std::collections::HashSet<String> = store
        .acked_ids_for_agent(&agent, &ids)
        .await
        .map_err(|e| format!("wire_history acks failed: {e}"))?
        .into_iter()
        .collect();

    let (_, aliases) = crate::capability::wiremsg_store::WireMessage::wire_addr_aliases(&agent);
    let messages: Vec<serde_json::Value> = msgs
        .iter()
        .map(|m| {
            serde_json::json!({
                "id": m.id,
                "prev": m.prev,
                "from": m.from,
                "to": m.to,
                "body": m.body,
                "created_at": m.created_at,
                "local_seq": m.local_seq,
                "inbound": m.to.iter().any(|t| aliases.contains(t)),
                "acked": acked.contains(&m.id),
            })
        })
        .collect();
    Ok(serde_json::json!({ "agent": agent, "count": messages.len(), "messages": messages }))
}

/// wiremsg の per-agent 未読 count を取得する (read-only、 cursor 不触り)
///
/// payload: `{ agent }` → `{ status, total, by_thread }`
pub(crate) async fn wire_unread_count_store(
    store: &WiremsgStore,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let agent = payload
        .get("agent")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_unread_count: 'agent' required".to_string())?
        .to_string();
    validate_addr(&agent)?;

    let by_thread = store
        .unread_count_by_thread(&agent)
        .await
        .map_err(|e| format!("wire_unread_count failed: {e}"))?;
    let total: u64 = by_thread.values().sum();
    Ok(serde_json::json!({
        "status": "ok",
        "total": total,
        "by_thread": by_thread,
    }))
}

/// wiremsg の agent 関与最新 message を取得する (read-only、 cursor 不触り)
///
/// payload: `{ agent }`。 「関与」 = 当該 lane の全エイリアス集合に対する送受信一致。
pub(crate) async fn wire_latest_msg_store(
    store: &WiremsgStore,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let agent = payload
        .get("agent")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_latest_msg: 'agent' required".to_string())?
        .to_string();
    validate_addr(&agent)?;

    let latest = store
        .latest_msg_for_agent(&agent)
        .await
        .map_err(|e| format!("wire_latest_msg failed: {e}"))?;
    Ok(serde_json::json!({
        "status": "ok",
        "message": latest,
    }))
}

/// 指定 agent 発の未 ack `needs_user` wire (最新 1 件) を返す (read-only、 cursor 不触り)
///
/// payload: `{ agent }` → `{ status, message: WireMessage | null }`。
/// dev-flow FSM の `AwaitingUser` 判定入力 (LaneInfo flow_state 投影 / flow progress が使う)。
pub(crate) async fn wire_needs_user_pending_store(
    store: &WiremsgStore,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let agent = payload
        .get("agent")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_needs_user_pending: 'agent' required".to_string())?
        .to_string();
    validate_addr(&agent)?;

    let pending = store
        .pending_needs_user(&agent)
        .await
        .map_err(|e| format!("wire_needs_user_pending failed: {e}"))?;
    Ok(serde_json::json!({
        "status": "ok",
        "message": pending,
    }))
}

/// wiremsg を ack する (R2-a 新設、 決定 D3: cursor 非破壊の ack 台帳)
///
/// payload: `{ message_id, agent }` → `{ status, acked }` (acked: 新規 = true / 冪等 = false)
pub(crate) async fn wire_ack_store(
    store: &WiremsgStore,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let message_id = payload
        .get("message_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_ack: 'message_id' required".to_string())?;
    let agent = payload
        .get("agent")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_ack: 'agent' required".to_string())?;
    validate_addr(agent)?;
    let newly = store
        .ack(message_id, agent)
        .await
        .map_err(|e| format!("wire_ack failed: {e}"))?;
    Ok(serde_json::json!({ "status": "ok", "acked": newly }))
}

// =============================================================================
// Unison "wire" channel dispatch (L0 portless B-4: 旧 axum wrapper を置換)
// =============================================================================

/// "wire" Unison channel の method dispatch (daemon `handle_wire_channel` から呼ぶ)。
///
/// 旧 `daemon_wire_*_handler` (axum POST /api/wire/*) を unison channel に移行したもの (doc 27 §62)。
/// `method` は `daemon_wire::call` が path `"/api/wire/<m>"` から prefix を剥いだ sub-part
/// (= `"send"` / `"recv"` / `"thread"` / `"unread-count"` / `"latest-msg"` / `"ack"`)。
///
/// store / notifier / delivery_notify は `DaemonState::assemble` で plumb された daemon 中央の Arc。
/// エラーは Err(String) で返り、channel handler が Error frame で断る（doc 27 §3.4.7）。
pub(crate) async fn dispatch_wire(
    store: &WiremsgStore,
    notifier: &WireNotifier,
    delivery_notify: &tokio::sync::Notify,
    method: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    match method {
        "send" => {
            let is_command = coerce_wire_body(payload.get("body").cloned())
                .ok()
                .and_then(|b| {
                    b.get("category")
                        .and_then(|c| c.as_str())
                        .map(|s| s == "command")
                })
                .unwrap_or(false);
            let v = wire_send_store(store, notifier, payload).await?;
            if is_command {
                delivery_notify.notify_one();
            }
            Ok(v)
        }
        "recv" => wire_recv_store(store, notifier, payload).await,
        "thread" => wire_thread_store(store, payload).await,
        "unread-count" => wire_unread_count_store(store, payload).await,
        // doc 34 §4 V1: GUI inbox 用の read-only 履歴 (cursor 不触り)
        "history" => wire_history_store(store, payload).await,
        "latest-msg" => wire_latest_msg_store(store, payload).await,
        "needs-user-pending" => wire_needs_user_pending_store(store, payload).await,
        "ack" => wire_ack_store(store, payload).await,
        _ => Err(format!("不明な wire method: {method}")),
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// kv-mem の VpDb (define_schema 済 = wire_acks 含む本物の SCHEMA_SQL) 上に store を作る
    async fn mem_store() -> WiremsgStore {
        let db = crate::db::VpDb::connect_mem().await.expect("connect_mem");
        db.define_schema().await.expect("define_schema");
        WiremsgStore::new(std::sync::Arc::new(db.inner().clone()))
            .await
            .expect("WiremsgStore::new")
    }

    /// bare "agent" は中央 store で reject される (正規化は repo の責務)
    #[tokio::test]
    async fn send_store_rejects_bare_agent() {
        let store = mem_store().await;
        let notifier = WireNotifier::new();
        let err = wire_send_store(
            &store,
            &notifier,
            json!({"from": "agent", "to": ["agent@nexus"], "body": {"k": 1}}),
        )
        .await
        .unwrap_err();
        assert!(err.contains("bare"), "bare reject の説明を含む: {err}");
    }

    /// send → recv の round-trip が store handler 経由で閉じる
    #[tokio::test]
    async fn send_recv_roundtrip_via_store_handlers() {
        let store = mem_store().await;
        let notifier = WireNotifier::new();
        let sent = wire_send_store(
            &store,
            &notifier,
            json!({"from": "agent@vp", "to": ["agent@nexus"], "body": {"kind": "event"}}),
        )
        .await
        .expect("send");
        assert_eq!(sent["status"], "ok");

        let recvd = wire_recv_store(
            &store,
            &notifier,
            json!({"agent": "agent@nexus", "timeout": 0}),
        )
        .await
        .expect("recv");
        assert_eq!(recvd["count"], 1);

        // drain 後の unread-count は 0
        let inbox = wire_unread_count_store(&store, json!({"agent": "agent@nexus"}))
            .await
            .expect("unread_count");
        assert_eq!(inbox["total"], 0);
    }

    /// ack handler の round-trip (新規 true → 冪等 false)
    #[tokio::test]
    async fn ack_store_roundtrip() {
        let store = mem_store().await;
        let notifier = WireNotifier::new();
        let sent = wire_send_store(
            &store,
            &notifier,
            json!({"from": "agent@vp", "to": ["agent@nexus"], "body": {"kind": "command"}}),
        )
        .await
        .expect("send");
        let id = sent["id"].as_str().expect("id");

        let acked = wire_ack_store(&store, json!({"message_id": id, "agent": "agent@nexus"}))
            .await
            .expect("ack");
        assert_eq!(acked["acked"], true);
        let again = wire_ack_store(&store, json!({"message_id": id, "agent": "agent@nexus"}))
            .await
            .expect("再 ack");
        assert_eq!(again["acked"], false);
    }

    /// doc 34 §4 V1: history は read-only(cursor 不触り)で、 inbound / acked flag を正しく付ける
    #[tokio::test]
    async fn history_is_readonly_with_flags() {
        let store = mem_store().await;
        let notifier = WireNotifier::new();
        // 受信 1 件(command、 後で ack)+ 送信 1 件
        let sent_in = wire_send_store(
            &store,
            &notifier,
            json!({"from": "agent@vp", "to": ["agent@nexus"], "body": {"category": "command"}}),
        )
        .await
        .expect("send inbound");
        let in_id = sent_in["id"].as_str().expect("id");
        wire_send_store(
            &store,
            &notifier,
            json!({"from": "agent@nexus", "to": ["agent@vp"], "body": {"kind": "ack"}}),
        )
        .await
        .expect("send outbound");
        wire_ack_store(&store, json!({"message_id": in_id, "agent": "agent@nexus"}))
            .await
            .expect("ack");

        let hist = wire_history_store(&store, json!({"agent": "agent@nexus"}))
            .await
            .expect("history");
        assert_eq!(hist["count"], 2);
        let msgs = hist["messages"].as_array().expect("messages");
        // local_seq 降順 = 新しい順: [0] = 送信(outbound)、 [1] = 受信(inbound, acked)
        assert_eq!(msgs[0]["inbound"], false, "自分の送信は inbound=false");
        assert_eq!(msgs[1]["inbound"], true);
        assert_eq!(msgs[1]["acked"], true, "ack 済み flag");
        assert_eq!(msgs[1]["id"], in_id);

        // read-only の証明: history を何度呼んでも未読は減らない(cursor 不触り)
        let inbox = wire_unread_count_store(&store, json!({"agent": "agent@nexus"}))
            .await
            .expect("unread_count");
        assert_eq!(inbox["total"], 1, "history 後も未読 1 件のまま");
    }

    /// coerce_wire_body: string で来た JSON object は救済、 平文 string は { message } に自動ラップ、
    /// JSON 配列や数値は Err (mem_1ChaZwXSVoUDnD5H3udkEj)
    #[test]
    fn coerce_wire_body_rescues_stringified_object_and_wraps_plain_string() {
        let coerced = coerce_wire_body(Some(json!("{\"k\": 1}"))).expect("救済");
        assert_eq!(coerced, json!({"k": 1}));
        let wrapped =
            coerce_wire_body(Some(json!("完了しました。確認お願いします"))).expect("平文ラップ");
        assert_eq!(
            wrapped,
            json!({"message": "完了しました。確認お願いします"})
        );
        assert!(coerce_wire_body(Some(json!("[1, 2]"))).is_err());
        assert!(coerce_wire_body(Some(json!(42))).is_err());
        assert_eq!(coerce_wire_body(None).expect("省略は空 object"), json!({}));
    }

    /// 非 `@` エイリアス宛 thread への返信・自己宛 root・空アドレス検証・文字列化 command の delivery_notify 起床
    #[tokio::test]
    async fn alias_self_exclusion_history_flags_and_stringified_command_notify() {
        let store = mem_store().await;
        let notifier = WireNotifier::new();
        let delivery_notify = tokio::sync::Notify::new();

        // 空・空白のみのアドレスは validate_addr で弾かれる
        assert!(
            wire_recv_store(&store, &notifier, json!({"agent": "   ", "timeout": 0}))
                .await
                .is_err()
        );

        // 文字列化 JSON の command 送信で delivery_notify が即起床する
        let wake_fut = delivery_notify.notified();
        tokio::pin!(wake_fut);
        let sent_root = dispatch_wire(
            &store,
            &notifier,
            &delivery_notify,
            "send",
            json!({
                "from": "agent@vp",
                "to": ["creo-memories/lane/lead"],
                "body": "{\"category\":\"command\",\"message\":\"review please\"}"
            }),
        )
        .await
        .expect("dispatch send");
        tokio::time::timeout(std::time::Duration::from_millis(200), wake_fut)
            .await
            .expect("stringified command JSON wakes delivery_notify");
        let root_id = sent_root["id"].as_str().expect("root id").to_string();

        // 受信側 `agent@creo-memories` が返信しても自分に通知されず、history の inbound も false になる
        let sent_reply = wire_send_store(
            &store,
            &notifier,
            json!({
                "from": "agent@creo-memories",
                "to": [],
                "reply_to": root_id,
                "body": "了解しました"
            }),
        )
        .await
        .expect("send reply");
        assert_eq!(sent_reply["notified"], 1, "相手 (agent@vp) 1 件のみ通知");

        // 自分自身の別名宛 root 送信も自己除外され notified=0・未読にならない
        let self_root = wire_send_store(
            &store,
            &notifier,
            json!({
                "from": "agent@creo-memories",
                "to": ["creo-memories/lane/lead"],
                "body": "self note"
            }),
        )
        .await
        .expect("self root");
        assert_eq!(self_root["notified"], 0);

        let hist = wire_history_store(&store, json!({"agent": "agent@creo-memories"}))
            .await
            .expect("history");
        let msgs = hist["messages"].as_array().expect("messages");
        assert_eq!(msgs.len(), 3);
        // 新しい順: [0] = self_root (outbound), [1] = reply (outbound), [2] = root (inbound)
        assert_eq!(msgs[0]["inbound"], false);
        assert_eq!(
            msgs[1]["inbound"], false,
            "非 `@` alias thread への返信も outbound"
        );
        assert_eq!(msgs[2]["inbound"], true);
    }
}
