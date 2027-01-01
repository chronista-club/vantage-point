//! daemon が唯一の writer なので、[`WiremsgStore`] の AtomicU64 採番がそのままマシン大域で厳密単調になる。

use crate::capability::{WireNotifier, WiremsgStore};

/// daemon は repo 文脈が無く bare `"agent"` を正規化できないので reject する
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

fn canonical_delivery_category(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "command" => Some("command"),
        "event" => Some("event"),
        "state" => Some("state"),
        "data" => Some("data"),
        "log" => Some("log"),
        _ => None,
    }
}

fn canonical_action_kind(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "task" => Some("task"),
        "complete" | "completion" | "done" | "ready" => Some("complete"),
        "question" => Some("question"),
        "needs_user" => Some("needs_user"),
        "request" => Some("request"),
        "approve" => Some("approve"),
        "modify" => Some("modify"),
        "clarify" => Some("clarify"),
        _ => None,
    }
}

fn canonical_quiet_kind(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ack" => Some("ack"),
        "decision" => Some("decision"),
        "progress" => Some("progress"),
        "status" => Some("status"),
        "info" => Some("info"),
        "fyi" => Some("fyi"),
        _ => None,
    }
}

fn is_known_non_policy_kind(raw: &str) -> bool {
    canonical_action_kind(raw).is_some() || canonical_quiet_kind(raw).is_some()
}

pub(crate) fn normalize_wire_body(mut body: serde_json::Value) -> serde_json::Value {
    let Some(obj) = body.as_object_mut() else {
        return body;
    };

    let raw_cat = obj
        .get("category")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let raw_kind = obj.get("kind").and_then(|v| v.as_str()).map(str::to_string);
    let kind_is_absent_or_blank = match obj.get("kind") {
        None | Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::String(s)) => s.trim().is_empty(),
        _ => false,
    };

    match (raw_cat.as_deref(), raw_kind.as_deref()) {
        (Some(cat), Some(kind))
            if canonical_delivery_category(kind).is_some() && is_known_non_policy_kind(cat) =>
        {
            if let Some(canon_cat) = canonical_delivery_category(kind) {
                obj.insert(
                    "category".to_string(),
                    serde_json::Value::String(canon_cat.to_string()),
                );
            }
            obj.insert(
                "kind".to_string(),
                serde_json::Value::String(cat.trim().to_string()),
            );
        }
        (Some(cat), _)
            if !cat.trim().is_empty()
                && canonical_delivery_category(cat).is_none()
                && kind_is_absent_or_blank =>
        {
            obj.insert(
                "kind".to_string(),
                serde_json::Value::String(cat.trim().to_string()),
            );
            obj.remove("category");
        }
        _ => {}
    }

    match obj.get("category") {
        Some(serde_json::Value::Null) => {
            obj.remove("category");
        }
        Some(serde_json::Value::String(cat)) => {
            let cat = cat.clone();
            if cat.trim().is_empty() {
                obj.remove("category");
            } else if let Some(canon_cat) = canonical_delivery_category(&cat) {
                obj.insert(
                    "category".to_string(),
                    serde_json::Value::String(canon_cat.to_string()),
                );
            }
        }
        _ => {}
    }

    if let Some(kind) = obj.get("kind").and_then(|v| v.as_str()).map(str::to_string) {
        if let Some(canon_action) = canonical_action_kind(&kind) {
            obj.insert(
                "kind".to_string(),
                serde_json::Value::String(canon_action.to_string()),
            );
            obj.insert(
                "category".to_string(),
                serde_json::Value::String("command".to_string()),
            );
        } else if let Some(canon_quiet) = canonical_quiet_kind(&kind) {
            obj.insert(
                "kind".to_string(),
                serde_json::Value::String(canon_quiet.to_string()),
            );
        }
    }

    body
}

/// `wire_messages.body` は SurrealDB 上 `TYPE object`。文字列は JSON として読み、object ならそれを使い、
/// JSON 配列なら Err、それ以外は `{"message": s}` に包む。文字列以外の非 object 値は Err。
pub(crate) fn coerce_wire_body(
    raw: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let body = match raw {
        None => return Ok(serde_json::json!({})),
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
    Ok(normalize_wire_body(body))
}

fn default_known_repos(lanes: Option<&[(String, crate::repo::lane::LaneInfo)]>) -> Vec<String> {
    let cfg_repos = crate::config::Config::load()
        .map(|c| crate::lane::session_registry::known_repos_from_config(&c))
        .unwrap_or_default();
    crate::repo::delivery_actor::known_repos_with_lanes(&cfg_repos, lanes.unwrap_or(&[]))
}

/// `SessionHandle`（`ses_...` または `<agent>@<3〜22文字>`）を解決し、原則 `<agent>@<3文字>` へ正規化する。
/// 万一 World 内で同 agent の末尾 3 文字衝突が存在する場合は、一意になる最小末尾長 `4..=22` 文字へ自動伸長する
/// （曖昧な短縮コードのまま渡された場合は `Err` を返し、誤配送を防ぐ）。
/// 役割アドレス（`agent@<repo>` 等）は一切書き換えずそのまま返す。
pub(crate) fn canonicalize_session_wire_addr_in(
    state_base: &std::path::Path,
    known_repos: &[String],
    lanes: Option<&[(String, crate::repo::lane::LaneInfo)]>,
    addr: &str,
) -> Result<String, String> {
    use crate::lane::session_registry::{
        ResolveSessionError, SESSION_ID_PREFIX, SESSION_SHORT_CODE_LEN, SessionHandle, SessionId,
        resolve_handle_in,
    };

    let trimmed = addr.trim();
    let Some(handle) = SessionHandle::parse(trimmed) else {
        return Ok(addr.to_string());
    };
    let combined_repos =
        crate::repo::delivery_actor::known_repos_with_lanes(known_repos, lanes.unwrap_or(&[]));

    match resolve_handle_in(state_base, &combined_repos, &handle) {
        Ok(resolved) => {
            let max_len = resolved
                .id
                .as_str()
                .strip_prefix(SESSION_ID_PREFIX)
                .map_or(22, str::len);
            for len in SESSION_SHORT_CODE_LEN..=max_len {
                let code = resolved.id.suffix_code(len);
                let cand_handle = SessionHandle::AgentCode {
                    agent: resolved.agent.clone(),
                    code: code.to_string(),
                };
                if resolve_handle_in(state_base, &combined_repos, &cand_handle).is_ok() {
                    return Ok(format!("{}@{code}", resolved.agent));
                }
            }
            Ok(resolved.id.as_str().to_string())
        }
        Err(ResolveSessionError::Ambiguous(cands)) => {
            Err(ResolveSessionError::Ambiguous(cands).to_string())
        }
        Err(ResolveSessionError::NotFound(_)) => {
            if let Some(ls) = lanes {
                let mut matched: Vec<(String, String)> = Vec::new();
                for (_, lane) in ls {
                    let Some(sv) = lane.sessions.as_ref() else {
                        continue;
                    };
                    for s in &sv.sessions {
                        if let Some(sid) = s.id.as_deref()
                            && handle.matches_id_and_agent(&SessionId::from(sid), &s.agent)
                        {
                            matched.push((sid.to_string(), s.agent.clone()));
                        }
                    }
                }
                matched.sort();
                matched.dedup();
                if matched.len() > 1 {
                    return Err(format!(
                        "セッション指定が複数候補に一致しました（より長い末尾コード `<agent>@<4〜6文字>` またはフル EntId `ses_...` で指定してください）: {trimmed}"
                    ));
                }
                if let Some((sid, agent)) = matched.into_iter().next() {
                    let ent = SessionId::from(sid.as_str());
                    let max_len = sid.strip_prefix(SESSION_ID_PREFIX).map_or(22, str::len);
                    for len in SESSION_SHORT_CODE_LEN..=max_len {
                        let code = ent.suffix_code(len);
                        let cand_handle = SessionHandle::AgentCode {
                            agent: agent.clone(),
                            code: code.to_string(),
                        };
                        let mut cand_matches = Vec::new();
                        for (_, lane) in ls {
                            if let Some(sv) = lane.sessions.as_ref() {
                                for s in &sv.sessions {
                                    if let Some(cand_id) = s.id.as_deref()
                                        && cand_handle.matches_id_and_agent(
                                            &SessionId::from(cand_id),
                                            &s.agent,
                                        )
                                    {
                                        cand_matches.push(cand_id.to_string());
                                    }
                                }
                            }
                        }
                        cand_matches.sort();
                        cand_matches.dedup();
                        if cand_matches.len() <= 1 {
                            return Ok(format!("{agent}@{code}"));
                        }
                    }
                    return Ok(sid);
                }
            }
            Ok(crate::capability::wiremsg_store::WireMessage::normalize_wire_addr(trimmed))
        }
    }
}

#[cfg(test)]
pub(crate) async fn wire_send_store(
    store: &WiremsgStore,
    notifier: &WireNotifier,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let state_base = crate::config::vp_state_dir();
    let known = default_known_repos(None);
    wire_send_store_inner_in(&state_base, &known, store, notifier, None, payload)
        .await
        .map(|(resp, _)| resp)
}

async fn wire_send_store_inner_in(
    state_base: &std::path::Path,
    known_repos: &[String],
    store: &WiremsgStore,
    notifier: &WireNotifier,
    lanes: Option<&[(String, crate::repo::lane::LaneInfo)]>,
    payload: serde_json::Value,
) -> Result<(serde_json::Value, bool), String> {
    let own = super::hub_client::resolve_handle(None);
    let msg = prepare_wire_message_in(state_base, known_repos, lanes, store, payload, &own).await?;
    deliver_prepared_in(
        state_base,
        known_repos,
        store,
        notifier,
        lanes,
        msg,
        &own,
        &Default::default(),
    )
    .await
}

#[cfg(test)]
pub(crate) async fn prepare_wire_message(
    store: &WiremsgStore,
    payload: serde_json::Value,
    own: &str,
) -> Result<crate::capability::wiremsg_store::WireMessage, String> {
    prepare_wire_message_with_lanes(store, None, payload, own).await
}

pub(crate) async fn prepare_wire_message_with_lanes(
    store: &WiremsgStore,
    lanes: Option<&[(String, crate::repo::lane::LaneInfo)]>,
    payload: serde_json::Value,
    own: &str,
) -> Result<crate::capability::wiremsg_store::WireMessage, String> {
    let state_base = crate::config::vp_state_dir();
    let known = default_known_repos(lanes);
    prepare_wire_message_in(&state_base, &known, lanes, store, payload, own).await
}

pub(crate) async fn prepare_wire_message_in(
    state_base: &std::path::Path,
    known_repos: &[String],
    lanes: Option<&[(String, crate::repo::lane::LaneInfo)]>,
    store: &WiremsgStore,
    payload: serde_json::Value,
    own: &str,
) -> Result<crate::capability::wiremsg_store::WireMessage, String> {
    let inbound = super::federation_wire::is_inbound(&payload, own);
    let payload = super::federation_wire::normalize_inbound(payload, own);
    let raw_from = payload
        .get("from")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_send: 'from' required".to_string())?;
    validate_addr(raw_from)?;
    let mut from = if inbound {
        raw_from.to_string()
    } else {
        canonicalize_session_wire_addr_in(state_base, known_repos, lanes, raw_from)?
    };
    let raw_to: Vec<&str> = payload
        .get("to")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    let mut to = Vec::with_capacity(raw_to.len());
    for addr in raw_to {
        validate_addr(addr)?;
        to.push(canonicalize_session_wire_addr_in(
            state_base,
            known_repos,
            lanes,
            addr,
        )?);
    }
    let body = coerce_wire_body(payload.get("body").cloned())?;
    let reply_to = payload
        .get("reply_to")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let mut hosts: Vec<String> = payload
        .get("federation_hosts")
        .and_then(|v| v.as_array())
        .map(|values| {
            values
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    hosts.push(own.to_string());
    for field in ["node", "federation_from"] {
        if let Some(host) = payload
            .get(field)
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            hosts.push(host.to_string());
        }
    }
    hosts.sort();
    hosts.dedup();
    if !inbound
        && let Some(inferred) = infer_session_reply_sender_in(
            state_base,
            known_repos,
            lanes,
            store,
            &from,
            reply_to.as_deref(),
            &hosts,
        )
        .await
    {
        from = inferred;
    }
    let mut msg = store
        .prepare_send(&from, &to, body, reply_to.as_deref(), !inbound, hosts)
        .await
        .map_err(|e| format!("wire_send prepare failed: {e}"))?;
    if let Some(id) = payload.get("id") {
        let id = id.as_str().ok_or("wire_send: id must be a UUID string")?;
        uuid::Uuid::parse_str(id).map_err(|_| "wire_send: invalid message UUID")?;
        msg.id = id.to_string();
    }
    Ok(msg)
}

/// 個体セッション宛（`to: ["<agent>@<code>"]` 等）に届いたメッセージへ、その lane の agent が `from` 省略（役割アドレス既定 `agent@<repo>[/<lane>]`）で `reply_to` 返信したとき、
/// 元メッセージに役割アドレス自身が参加しておらず、当該 lane に属する個体セッション参加者が一意に 1 件だけ存在するなら、
/// 返信送信者をその個体セッションアドレスへ自動補完して自己宛 `reply.to` 残留（自己再通知ループ）を防ぐ。
async fn infer_session_reply_sender_in(
    state_base: &std::path::Path,
    known_repos: &[String],
    lanes: Option<&[(String, crate::repo::lane::LaneInfo)]>,
    store: &WiremsgStore,
    from: &str,
    reply_to: Option<&str>,
    hosts: &[String],
) -> Option<String> {
    use crate::capability::wiremsg_store::WireMessage;
    use crate::lane::session_registry::{SessionHandle, SessionId, resolve_handle_in};

    let prev_id = reply_to?;
    if SessionHandle::parse(from).is_some() {
        return None;
    }
    let prev_msg = store.get_message(prev_id).await.ok().flatten()?;
    let mut merged_hosts = hosts.to_vec();
    merged_hosts.extend(prev_msg.federation_hosts.iter().cloned());
    merged_hosts.sort();
    merged_hosts.dedup();

    let from_canon = WireMessage::canonical_with_hosts(from, &merged_hosts);
    let role_already_in_prev = std::iter::once(&prev_msg.from)
        .chain(prev_msg.to.iter())
        .any(|p| WireMessage::canonical_with_hosts(p, &merged_hosts) == from_canon);
    if role_already_in_prev {
        return None;
    }

    let from_local = WireMessage::canonicalize_query_agent(from);
    let combined_repos =
        crate::repo::delivery_actor::known_repos_with_lanes(known_repos, lanes.unwrap_or(&[]));
    let mut matched = std::collections::BTreeSet::new();

    for participant in std::iter::once(&prev_msg.from).chain(prev_msg.to.iter()) {
        let Some(handle) = SessionHandle::parse(participant) else {
            continue;
        };
        let on_sender_lane = match resolve_handle_in(state_base, &combined_repos, &handle) {
            Ok(resolved) => resolved.lane.wire_agent_address() == from_local,
            Err(_) => lanes.is_some_and(|ls| {
                ls.iter()
                    .filter(|(_, l)| l.address.wire_agent_address() == from_local)
                    .any(|(_, l)| {
                        l.sessions.as_ref().is_some_and(|sv| {
                            sv.sessions.iter().any(|s| {
                                s.id.as_deref().is_some_and(|sid| {
                                    handle.matches_id_and_agent(&SessionId::from(sid), &s.agent)
                                })
                            })
                        })
                    })
            }),
        };
        if on_sender_lane
            && let Ok(canon) =
                canonicalize_session_wire_addr_in(state_base, known_repos, lanes, participant)
        {
            matched.insert(canon);
        }
    }

    (matched.len() == 1).then(|| matched.into_iter().next().unwrap())
}

pub(crate) async fn deliver_prepared(
    store: &WiremsgStore,
    notifier: &WireNotifier,
    lanes: Option<&[(String, crate::repo::lane::LaneInfo)]>,
    msg: crate::capability::wiremsg_store::WireMessage,
    own: &str,
    remote_hosts: &std::collections::BTreeSet<String>,
) -> Result<(serde_json::Value, bool), String> {
    let state_base = crate::config::vp_state_dir();
    let known = default_known_repos(lanes);
    deliver_prepared_in(
        &state_base,
        &known,
        store,
        notifier,
        lanes,
        msg,
        own,
        remote_hosts,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn deliver_prepared_in(
    state_base: &std::path::Path,
    known_repos: &[String],
    store: &WiremsgStore,
    notifier: &WireNotifier,
    lanes: Option<&[(String, crate::repo::lane::LaneInfo)]>,
    mut msg: crate::capability::wiremsg_store::WireMessage,
    own: &str,
    remote_hosts: &std::collections::BTreeSet<String>,
) -> Result<(serde_json::Value, bool), String> {
    msg.delivery_to = Some(
        msg.to
            .iter()
            .filter(|addr| {
                super::federation_wire::address_host_known(addr, &msg.federation_hosts)
                    .is_none_or(|host| host == own)
                    && !remote_hosts.iter().any(|host| {
                        addr.split_once('@')
                            .is_some_and(|(_, location)| location.starts_with(&format!("{host}/")))
                    })
            })
            .cloned()
            .collect(),
    );
    let (msg, inserted) = store.save_prepared(msg).await.map_err(|e| e.to_string())?;
    let is_command =
        inserted && msg.body.get("category").and_then(|c| c.as_str()) == Some("command");
    let is_lane_deliverable = |agent: &str| -> bool {
        if !is_command {
            return false;
        }
        let Some(ls) = lanes else {
            return false;
        };
        let canonical =
            crate::capability::wiremsg_store::WireMessage::canonicalize_query_agent(agent);
        if let Some(disp) = crate::repo::delivery_actor::wire_agent_to_lane_display(&canonical) {
            let Some(target) = crate::repo::delivery_actor::pick_nudge_target(ls, &disp) else {
                return false;
            };
            let eff = crate::repo::delivery_actor::resolve_effective_root(&canonical, &target);
            return crate::repo::delivery_actor::is_target_deliverable(&eff.agent, eff.mode);
        }
        if let Some(sd) = crate::repo::delivery_actor::resolve_session_delivery_target_in(
            state_base,
            known_repos,
            ls,
            &canonical,
        ) {
            return crate::repo::delivery_actor::is_target_deliverable(&sd.eff.agent, sd.eff.mode);
        }
        false
    };

    let recipients: Vec<&String> = msg
        .delivery_to
        .as_ref()
        .unwrap_or(&msg.to)
        .iter()
        .filter(|_| inserted)
        .collect();
    let mut woken_count = 0usize;
    for agent in &recipients {
        if notifier.notify(agent).await || is_lane_deliverable(agent) {
            woken_count += 1;
        }
    }
    let woken = !recipients.is_empty() && woken_count == recipients.len();
    Ok((
        serde_json::json!({
            "status": "ok", "id": msg.id, "prev": msg.prev,
            "local_seq": msg.local_seq, "notified": recipients.len(), "woken": woken,
            "duplicate": !inserted,
        }),
        is_command,
    ))
}

/// 取りこぼし防止のため、`notified()` future を store poll の前に生成する。
#[cfg(test)]
pub(crate) async fn wire_recv_store(
    store: &WiremsgStore,
    notifier: &WireNotifier,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let state_base = crate::config::vp_state_dir();
    let known = default_known_repos(None);
    wire_recv_store_in(&state_base, &known, None, store, notifier, payload).await
}

pub(crate) async fn wire_recv_store_in(
    state_base: &std::path::Path,
    known_repos: &[String],
    lanes: Option<&[(String, crate::repo::lane::LaneInfo)]>,
    store: &WiremsgStore,
    notifier: &WireNotifier,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let raw_agent = payload
        .get("agent")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_recv: 'agent' required".to_string())?;
    validate_addr(raw_agent)?;
    let agent = canonicalize_session_wire_addr_in(state_base, known_repos, lanes, raw_agent)?;
    let timeout_secs = payload
        .get("timeout")
        .and_then(|v| v.as_u64())
        .unwrap_or(5)
        .min(30);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);

    // まず待機登録なしで未読を確認する。waiter_counts を一時的にも増やすと、並行する wire_send が誤って woken=true を返す。
    let initial = store
        .recv(&agent)
        .await
        .map_err(|e| format!("wire_recv failed: {e}"))?;
    if !initial.is_empty() {
        let value = serde_json::to_value(&initial)
            .map_err(|e| format!("wire_recv serialize failed: {e}"))?;
        return Ok(serde_json::json!({
            "messages": value,
            "count": initial.len(),
        }));
    }
    if timeout_secs == 0 {
        return Ok(serde_json::json!({
            "messages": [],
            "count": 0,
            "reason": "timeout",
        }));
    }

    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Ok(serde_json::json!({
                "messages": [],
                "count": 0,
                "reason": "timeout",
            }));
        }

        // 再 poll の前に待機 future と waiter_guard を準備し、初回 poll との隙間に来た wire_send も拾う。
        let (notify, waiter_guard) = notifier.enter_wait(&agent).await;
        let notified = notify.notified();
        tokio::pin!(notified);

        let unread = store
            .recv(&agent)
            .await
            .map_err(|e| format!("wire_recv failed: {e}"))?;
        if !unread.is_empty() {
            drop(waiter_guard);
            let value = serde_json::to_value(&unread)
                .map_err(|e| format!("wire_recv serialize failed: {e}"))?;
            return Ok(serde_json::json!({
                "messages": value,
                "count": unread.len(),
            }));
        }

        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            drop(waiter_guard);
            return Ok(serde_json::json!({
                "messages": [],
                "count": 0,
                "reason": "timeout",
            }));
        }

        // timeout 時は enter_wait を踏み直さず、直ちに guard を落として返す。
        if tokio::time::timeout(remaining, notified).await.is_err() {
            drop(waiter_guard);
            return Ok(serde_json::json!({
                "messages": [],
                "count": 0,
                "reason": "timeout",
            }));
        }
        drop(waiter_guard);

        let woken_unread = store
            .recv(&agent)
            .await
            .map_err(|e| format!("wire_recv failed: {e}"))?;
        if !woken_unread.is_empty() {
            let value = serde_json::to_value(&woken_unread)
                .map_err(|e| format!("wire_recv serialize failed: {e}"))?;
            return Ok(serde_json::json!({
                "messages": value,
                "count": woken_unread.len(),
            }));
        }
    }
}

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

/// cursor は動かさない — GUI が覗いても lane の claude の未読が減らないように（cursor は per-agent に 1 本）。
#[cfg(test)]
pub(crate) async fn wire_history_store(
    store: &WiremsgStore,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let state_base = crate::config::vp_state_dir();
    let known = default_known_repos(None);
    wire_history_store_in(&state_base, &known, None, store, payload).await
}

pub(crate) async fn wire_history_store_in(
    state_base: &std::path::Path,
    known_repos: &[String],
    lanes: Option<&[(String, crate::repo::lane::LaneInfo)]>,
    store: &WiremsgStore,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let raw_agent = payload
        .get("agent")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_history: 'agent' required".to_string())?;
    validate_addr(raw_agent)?;
    let agent = canonicalize_session_wire_addr_in(state_base, known_repos, lanes, raw_agent)?;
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

#[cfg(test)]
pub(crate) async fn wire_unread_count_store(
    store: &WiremsgStore,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let state_base = crate::config::vp_state_dir();
    let known = default_known_repos(None);
    wire_unread_count_store_in(&state_base, &known, None, store, payload).await
}

pub(crate) async fn wire_unread_count_store_in(
    state_base: &std::path::Path,
    known_repos: &[String],
    lanes: Option<&[(String, crate::repo::lane::LaneInfo)]>,
    store: &WiremsgStore,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let raw_agent = payload
        .get("agent")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_unread_count: 'agent' required".to_string())?;
    validate_addr(raw_agent)?;
    let agent = canonicalize_session_wire_addr_in(state_base, known_repos, lanes, raw_agent)?;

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

pub(crate) async fn wire_latest_msg_store_in(
    state_base: &std::path::Path,
    known_repos: &[String],
    lanes: Option<&[(String, crate::repo::lane::LaneInfo)]>,
    store: &WiremsgStore,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let raw_agent = payload
        .get("agent")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_latest_msg: 'agent' required".to_string())?;
    validate_addr(raw_agent)?;
    let agent = canonicalize_session_wire_addr_in(state_base, known_repos, lanes, raw_agent)?;

    let latest = store
        .latest_msg_for_agent(&agent)
        .await
        .map_err(|e| format!("wire_latest_msg failed: {e}"))?;
    Ok(serde_json::json!({
        "status": "ok",
        "message": latest,
    }))
}

pub(crate) async fn wire_needs_user_pending_store_in(
    state_base: &std::path::Path,
    known_repos: &[String],
    lanes: Option<&[(String, crate::repo::lane::LaneInfo)]>,
    store: &WiremsgStore,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let raw_agent = payload
        .get("agent")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_needs_user_pending: 'agent' required".to_string())?;
    validate_addr(raw_agent)?;
    let agent = canonicalize_session_wire_addr_in(state_base, known_repos, lanes, raw_agent)?;

    let pending = store
        .pending_needs_user(&agent)
        .await
        .map_err(|e| format!("wire_needs_user_pending failed: {e}"))?;
    Ok(serde_json::json!({
        "status": "ok",
        "message": pending,
    }))
}

#[cfg(test)]
pub(crate) async fn wire_ack_store(
    store: &WiremsgStore,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let state_base = crate::config::vp_state_dir();
    let known = default_known_repos(None);
    wire_ack_store_in(&state_base, &known, None, store, payload).await
}

pub(crate) async fn wire_ack_store_in(
    state_base: &std::path::Path,
    known_repos: &[String],
    lanes: Option<&[(String, crate::repo::lane::LaneInfo)]>,
    store: &WiremsgStore,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let message_id = payload
        .get("message_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_ack: 'message_id' required".to_string())?;
    let raw_agent = payload
        .get("agent")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "wire_ack: 'agent' required".to_string())?;
    validate_addr(raw_agent)?;
    let agent = canonicalize_session_wire_addr_in(state_base, known_repos, lanes, raw_agent)?;
    let newly = store
        .ack(message_id, &agent)
        .await
        .map_err(|e| format!("wire_ack failed: {e}"))?;
    Ok(serde_json::json!({ "status": "ok", "acked": newly }))
}

pub(crate) async fn dispatch_wire(
    store: &WiremsgStore,
    notifier: &WireNotifier,
    delivery_notify: &tokio::sync::Notify,
    method: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    dispatch_wire_with_lanes(store, notifier, delivery_notify, None, method, payload).await
}

/// relay の transport 送信元を論理 `handle` に直して `federation_from` を補う。
pub(crate) async fn dispatch_relay(
    store: &WiremsgStore,
    notifier: &WireNotifier,
    delivery_notify: &tokio::sync::Notify,
    inbound: &super::hub_client::RelayInbound,
    nodes: &super::hub_client::HubNodesCache,
    session: &super::hub_relay::HubRelaySession,
) -> Result<serde_json::Value, String> {
    let mut payload = inbound.payload.clone();
    let object = payload
        .as_object_mut()
        .ok_or("wire relay: envelope must be an object")?;
    let transport = inbound.from.trim();
    let handle = if transport.starts_with(crate::node::node_id::NODE_ID_PREFIX) {
        match super::hub_relay::resolve_peer_handle(transport, nodes, session).await {
            Some(handle) => Some(handle),
            // 実 handle を引けない時は、送信元が envelope に書いた handle を node_id で潰さない。
            None => object
                .get("federation_from")
                .and_then(|v| v.as_str())
                .is_none_or(|s| s.trim().is_empty())
                .then(|| transport.to_string()),
        }
    } else {
        (!transport.is_empty()).then(|| transport.to_string())
    };
    if let Some(handle) = handle {
        object.insert("federation_from".into(), handle.into());
    }
    dispatch_wire(store, notifier, delivery_notify, "send", payload).await
}

pub(crate) async fn dispatch_wire_with_lanes(
    store: &WiremsgStore,
    notifier: &WireNotifier,
    delivery_notify: &tokio::sync::Notify,
    lanes: Option<&[(String, crate::repo::lane::LaneInfo)]>,
    method: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let state_base = crate::config::vp_state_dir();
    let known = default_known_repos(lanes);
    dispatch_wire_with_lanes_in(
        &state_base,
        &known,
        store,
        notifier,
        delivery_notify,
        lanes,
        method,
        payload,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn dispatch_wire_with_lanes_in(
    state_base: &std::path::Path,
    known_repos: &[String],
    store: &WiremsgStore,
    notifier: &WireNotifier,
    delivery_notify: &tokio::sync::Notify,
    lanes: Option<&[(String, crate::repo::lane::LaneInfo)]>,
    method: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    match method {
        "send" => {
            let (v, is_command) =
                wire_send_store_inner_in(state_base, known_repos, store, notifier, lanes, payload)
                    .await?;
            if is_command {
                delivery_notify.notify_one();
            }
            Ok(v)
        }
        "recv" => {
            wire_recv_store_in(state_base, known_repos, lanes, store, notifier, payload).await
        }
        "thread" => wire_thread_store(store, payload).await,
        "unread-count" => {
            wire_unread_count_store_in(state_base, known_repos, lanes, store, payload).await
        }
        "history" => wire_history_store_in(state_base, known_repos, lanes, store, payload).await,
        "latest-msg" => {
            wire_latest_msg_store_in(state_base, known_repos, lanes, store, payload).await
        }
        "needs-user-pending" => {
            wire_needs_user_pending_store_in(state_base, known_repos, lanes, store, payload).await
        }
        "ack" => wire_ack_store_in(state_base, known_repos, lanes, store, payload).await,
        _ => Err(format!("不明な wire method: {method}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Action Memory: mem_1ChqooXgc1iFTuXYMvxdWR
    #[tokio::test]
    async fn federation_delivery_qualifies_same_named_sender() {
        let store = mem_store().await;
        let response = wire_send_store(
            &store,
            &WireNotifier::new(),
            json!({
                "federation_from": "mito-mba.local",
                "from": "agent@world", "to": ["agent@world"],
                "body": {"message": "hello"}
            }),
        )
        .await
        .unwrap();
        assert_eq!(response["notified"], 1);
        let messages = store.recv("agent@world").await.unwrap();
        assert_eq!(messages[0].from, "agent@mito-mba.local/world");
    }

    #[tokio::test]
    async fn federation_delivery_preserves_id_and_deduplicates() {
        let store = mem_store().await;
        let id = uuid::Uuid::now_v7().to_string();
        let payload = json!({"id": id, "federation_from": "peer.local",
            "from": "agent@peer.local/world", "to": ["agent@world"],
            "body": {"message": "once"}});
        let notifier = WireNotifier::new();
        let first = wire_send_store(&store, &notifier, payload.clone())
            .await
            .unwrap();
        let second = wire_send_store(&store, &notifier, payload).await.unwrap();
        assert_eq!(first["id"], id);
        assert_eq!(second["id"], id);
        assert_eq!(store.recv("agent@world").await.unwrap().len(), 1);
        assert_eq!(second["notified"], 0);
    }

    #[tokio::test]
    async fn federation_delivery_rescues_unknown_reply() {
        let store = mem_store().await;
        let response = wire_send_store(
            &store,
            &WireNotifier::new(),
            json!({
                "from": "agent@peer.local/world", "to": ["agent@world"],
                "reply_to": "lost-parent", "body": {"message": "keep me"}
            }),
        )
        .await
        .expect("親が不在でも配送する");
        assert_eq!(response["notified"], 1);
        let messages = store.recv("agent@world").await.unwrap();
        assert_eq!(messages[0].prev, None);
        assert_eq!(messages[0].body["reply_to_missing_prev"], "lost-parent");
        assert_eq!(messages[0].body["message"], "keep me");
    }

    async fn mem_store() -> WiremsgStore {
        let db = crate::db::VpDb::connect_mem().await.expect("connect_mem");
        db.define_schema().await.expect("define_schema");
        WiremsgStore::new(std::sync::Arc::new(db.inner().clone()))
            .await
            .expect("WiremsgStore::new")
    }

    // direct / relay federation の双方が通る受信 dispatch。
    #[tokio::test]
    async fn world_federated_envelopes_resolve_all_local_names() {
        let store = mem_store().await;
        let notifier = WireNotifier::new();
        let notify = tokio::sync::Notify::new();
        for target in ["agent@world", "agent@daemon", "agent@machine"] {
            dispatch_wire(
                &store,
                &notifier,
                &notify,
                "send",
                json!({
                    "from": "agent@peer.local/world",
                    "to": [target], "body": { "category": "event", "message": "follow up" }
                }),
            )
            .await
            .unwrap();
        }
        let received = dispatch_wire(
            &store,
            &notifier,
            &notify,
            "recv",
            json!({
                "agent": "agent@world", "timeout": 0
            }),
        )
        .await
        .unwrap();
        assert_eq!(received["count"], 3);
        for msg in received["messages"].as_array().unwrap() {
            assert_eq!(msg["to"], json!(["agent@world"]));
            assert_eq!(msg["from"], "agent@peer.local/world");
        }
    }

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

        let inbox = wire_unread_count_store(&store, json!({"agent": "agent@nexus"}))
            .await
            .expect("unread_count");
        assert_eq!(inbox["total"], 0);
    }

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

    #[tokio::test]
    async fn history_is_readonly_with_flags() {
        let store = mem_store().await;
        let notifier = WireNotifier::new();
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
        assert_eq!(msgs[0]["inbound"], false, "自分の送信は inbound=false");
        assert_eq!(msgs[1]["inbound"], true);
        assert_eq!(msgs[1]["acked"], true, "ack 済み flag");
        assert_eq!(msgs[1]["id"], in_id);

        let inbox = wire_unread_count_store(&store, json!({"agent": "agent@nexus"}))
            .await
            .expect("unread_count");
        assert_eq!(inbox["total"], 1, "history 後も未読 1 件のまま");
    }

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

    #[tokio::test]
    async fn alias_self_exclusion_history_flags_and_stringified_command_notify() {
        let store = mem_store().await;
        let notifier = WireNotifier::new();
        let delivery_notify = tokio::sync::Notify::new();

        assert!(
            wire_recv_store(&store, &notifier, json!({"agent": "   ", "timeout": 0}))
                .await
                .is_err()
        );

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
        assert_eq!(msgs[0]["inbound"], false);
        assert_eq!(
            msgs[1]["inbound"], false,
            "非 `@` alias thread への返信も outbound"
        );
        assert_eq!(msgs[2]["inbound"], true);
    }

    #[tokio::test]
    async fn wire_send_reports_woken_truthfully() {
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        let _state = crate::test_env::state_dir_async().await;
        let store = mem_store().await;
        let notifier = WireNotifier::new();
        let delivery_notify = tokio::sync::Notify::new();

        let unwoken = dispatch_wire_with_lanes(
            &store,
            &notifier,
            &delivery_notify,
            Some(&[]),
            "send",
            json!({
                "from": "agent@vp",
                "to": ["agent@vp/sub1"],
                "body": {"category": "command", "message": "ping"}
            }),
        )
        .await
        .expect("send unwoken");
        assert_eq!(unwoken["notified"], 1);
        assert_eq!(unwoken["woken"], false);

        let running_lane = LaneInfo {
            id: Default::default(),
            address: LaneAddress::sub("vp", "sub1"),
            state: LaneState::Running,
            agent: "codex".to_string(),
            created_at: "2026-12-02T00:00:00Z".to_string(),
            pid: Some(1234),
            cwd: "/tmp/sub1".to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            engine_session_id: None,
            agent_name: Some("codex".to_string()),
            sessions: None,
            flow_state: None,
        };
        let shell_lane = LaneInfo {
            address: LaneAddress::sub("vp", "shell-sub"),
            agent: "shell".to_string(),
            agent_name: Some("shell".to_string()),
            ..running_lane.clone()
        };
        let vpcode_tui_lane = LaneInfo {
            address: LaneAddress::sub("vp", "vpcode-tui"),
            agent: "vpcode".to_string(),
            agent_name: Some("vpcode".to_string()),
            ..running_lane.clone()
        };
        let vpcode_gui_lane = LaneInfo {
            address: LaneAddress::sub("vp", "vpcode-gui"),
            agent: "vpcode".to_string(),
            agent_name: Some("vpcode".to_string()),
            sessions: Some(crate::repo::lane::info::LaneSessionsView {
                root: 1,
                focused: 1,
                sessions: vec![crate::repo::lane::info::LaneSessionView {
                    id: None,
                    key: 1,
                    agent: "vpcode".to_string(),
                    mode: crate::lane::session_registry::SessionMode::Gui,
                    conversation: None,
                    chat_capable: true,
                    image_capable: false,
                    attachment_support: None,
                    model_choices: vec![],
                    effort_choices: vec![],
                    output_style_choices: vec![],
                    settings: None,
                    permission_choices: vec![],
                    last_activity_at: None,
                    last_response_at: None,
                    title: None,
                    progress: None,
                    acp_config: None,
                }],
            }),
            ..running_lane.clone()
        };
        let lanes = vec![
            ("/repos/vp".to_string(), running_lane),
            ("/repos/vp".to_string(), shell_lane),
            ("/repos/vp".to_string(), vpcode_tui_lane),
            ("/repos/vp".to_string(), vpcode_gui_lane),
        ];
        let woken_cmd = dispatch_wire_with_lanes(
            &store,
            &notifier,
            &delivery_notify,
            Some(&lanes),
            "send",
            json!({
                "from": "agent@vp",
                "to": ["vp/lane/sub1"],
                "body": {"category": "command", "message": "wake"}
            }),
        )
        .await
        .expect("send woken cmd");
        assert_eq!(woken_cmd["woken"], true);

        for non_deliverable in ["agent@vp/shell-sub", "agent@vp/vpcode-tui"] {
            let shell_resp = dispatch_wire_with_lanes(
                &store,
                &notifier,
                &delivery_notify,
                Some(&lanes),
                "send",
                json!({
                    "from": "agent@vp",
                    "to": [non_deliverable],
                    "body": {"category": "command", "message": "do not inject into raw shell"}
                }),
            )
            .await
            .expect("send to non-deliverable TUI");
            assert_eq!(
                shell_resp["woken"], false,
                "{non_deliverable} must not report woken=true"
            );
        }

        let vpcode_gui_resp = dispatch_wire_with_lanes(
            &store,
            &notifier,
            &delivery_notify,
            Some(&lanes),
            "send",
            json!({
                "from": "agent@vp",
                "to": ["agent@vp/vpcode-gui"],
                "body": {"category": "command", "message": "chat wake"}
            }),
        )
        .await
        .expect("send to vpcode Gui");
        assert_eq!(vpcode_gui_resp["woken"], true);

        crate::lane::session_registry::create_root(
            "vp",
            "vpcode-gui",
            "vpcode",
            "shell",
            crate::lane::session_registry::SessionMode::Tui,
        )
        .expect("switch vpcode-gui root to shell on disk");
        let switched_shell_resp = dispatch_wire_with_lanes(
            &store,
            &notifier,
            &delivery_notify,
            Some(&lanes),
            "send",
            json!({
                "from": "agent@vp",
                "to": ["agent@vp/vpcode-gui"],
                "body": {"category": "command", "message": "must see disk shell root"}
            }),
        )
        .await
        .expect("send after disk root switch to shell");
        assert_eq!(
            switched_shell_resp["woken"], false,
            "disk root=shell に切り替わった窓では古い LaneInfo(vpcode Gui) と合成せず woken=false"
        );

        let event_resp = dispatch_wire_with_lanes(
            &store,
            &notifier,
            &delivery_notify,
            Some(&lanes),
            "send",
            json!({
                "from": "agent@vp",
                "to": ["agent@vp/sub1"],
                "body": {"category": "event", "message": "fyi"}
            }),
        )
        .await
        .expect("send event");
        assert_eq!(event_resp["woken"], false);

        let store_recv = store.clone();
        let notifier_recv = notifier.clone();
        let waiter = tokio::spawn(async move {
            wire_recv_store(
                &store_recv,
                &notifier_recv,
                json!({"agent": "agent@vp/waiter", "timeout": 5}),
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let woken_waiter = dispatch_wire_with_lanes(
            &store,
            &notifier,
            &delivery_notify,
            Some(&[]),
            "send",
            json!({
                "from": "agent@vp",
                "to": ["vp/lane/waiter"],
                "body": {"category": "event", "message": "live wake"}
            }),
        )
        .await
        .expect("send to active waiter");
        assert_eq!(woken_waiter["woken"], true);
        let recv_res = waiter.await.expect("join").expect("recv ok");
        assert_eq!(recv_res["count"], 1);

        let after_waiter_exit = dispatch_wire_with_lanes(
            &store,
            &notifier,
            &delivery_notify,
            Some(&[]),
            "send",
            json!({
                "from": "agent@vp",
                "to": ["agent@vp/waiter"],
                "body": {"category": "event", "message": "after exit"}
            }),
        )
        .await
        .expect("send after waiter exit");
        assert_eq!(
            after_waiter_exit["woken"], false,
            "waiter 終了後は guard drop により woken=false に戻る"
        );
        let _ = wire_recv_store(
            &store,
            &notifier,
            json!({"agent": "agent@vp/waiter", "timeout": 0}),
        )
        .await
        .expect("drain");

        let store_abort = store.clone();
        let notifier_abort = notifier.clone();
        let aborted_waiter = tokio::spawn(async move {
            let _ = wire_recv_store(
                &store_abort,
                &notifier_abort,
                json!({"agent": "agent@vp/waiter", "timeout": 10}),
            )
            .await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        aborted_waiter.abort();
        let _ = aborted_waiter.await;
        let after_abort = dispatch_wire_with_lanes(
            &store,
            &notifier,
            &delivery_notify,
            Some(&[]),
            "send",
            json!({
                "from": "agent@vp",
                "to": ["agent@vp/waiter"],
                "body": {"category": "event", "message": "after abort"}
            }),
        )
        .await
        .expect("send after abort");
        assert_eq!(
            after_abort["woken"], false,
            "abort キャンセル後も waiter_counts がリークしない"
        );

        let root_id = woken_cmd["id"].as_str().expect("root id").to_string();
        let reply_woken = dispatch_wire_with_lanes(
            &store,
            &notifier,
            &delivery_notify,
            Some(&lanes),
            "send",
            json!({
                "from": "agent@vp",
                "to": [],
                "reply_to": root_id,
                "body": {"category": "command", "message": "reply to running sub1"}
            }),
        )
        .await
        .expect("reply woken");
        assert_eq!(reply_woken["notified"], 1);
        assert_eq!(reply_woken["woken"], true);

        let partial = dispatch_wire_with_lanes(
            &store,
            &notifier,
            &delivery_notify,
            Some(&lanes),
            "send",
            json!({
                "from": "agent@vp",
                "to": ["agent@vp/sub1", "agent@vp/offline-sub"],
                "body": {"category": "command", "message": "partial"}
            }),
        )
        .await
        .expect("partial");
        assert_eq!(partial["notified"], 2);
        assert_eq!(
            partial["woken"], false,
            "一部でも未起床の宛先があれば woken=false"
        );

        let self_only = dispatch_wire_with_lanes(
            &store,
            &notifier,
            &delivery_notify,
            Some(&lanes),
            "send",
            json!({
                "from": "agent@vp",
                "to": ["vp/lane/lead"],
                "body": {"category": "command", "message": "self"}
            }),
        )
        .await
        .expect("self only");
        assert_eq!(self_only["notified"], 0);
        assert_eq!(self_only["woken"], false);

        let stringified_cmd = dispatch_wire_with_lanes(
            &store,
            &notifier,
            &delivery_notify,
            Some(&lanes),
            "send",
            json!({
                "from": "agent@vp",
                "to": ["agent@vp/sub1"],
                "body": "{\"category\":\"command\",\"message\":\"stringified\"}"
            }),
        )
        .await
        .expect("stringified cmd");
        assert_eq!(stringified_cmd["woken"], true);

        let timed_out = wire_recv_store(
            &store,
            &notifier,
            json!({"agent": "agent@vp/timeout-agent", "timeout": 1}),
        )
        .await
        .expect("recv timeout");
        assert_eq!(timed_out["reason"], "timeout");
        let after_timeout = dispatch_wire_with_lanes(
            &store,
            &notifier,
            &delivery_notify,
            Some(&[]),
            "send",
            json!({
                "from": "agent@vp",
                "to": ["agent@vp/timeout-agent"],
                "body": {"category": "event", "message": "after natural timeout"}
            }),
        )
        .await
        .expect("send after timeout");
        assert_eq!(after_timeout["woken"], false);
    }

    #[test]
    fn normalize_wire_body_rescues_swapped_fields_synonyms_and_promotes_action_kinds() {
        assert_eq!(
            coerce_wire_body(Some(
                json!({"category": "task", "kind": "command", "msg": "go"})
            ))
            .unwrap(),
            json!({"category": "command", "kind": "task", "msg": "go"})
        );
        assert_eq!(
            coerce_wire_body(Some(json!({"category": "completion", "kind": "event"}))).unwrap(),
            json!({"category": "command", "kind": "complete"})
        );
        assert_eq!(
            coerce_wire_body(Some(json!({"category": "ack", "kind": "event"}))).unwrap(),
            json!({"category": "event", "kind": "ack"})
        );

        assert_eq!(
            coerce_wire_body(Some(json!({"category": "task"}))).unwrap(),
            json!({"category": "command", "kind": "task"})
        );
        assert_eq!(
            coerce_wire_body(Some(json!({"category": "complete", "kind": "  "}))).unwrap(),
            json!({"category": "command", "kind": "complete"})
        );
        assert_eq!(
            coerce_wire_body(Some(json!({"category": "fyi"}))).unwrap(),
            json!({"kind": "fyi"})
        );

        for syn in [
            "complete",
            "completion",
            "Completion",
            " done ",
            "READY",
            "ready",
        ] {
            assert_eq!(
                coerce_wire_body(Some(json!({"category": "event", "kind": syn}))).unwrap(),
                json!({"category": "command", "kind": "complete"}),
                "synonym={syn}"
            );
        }

        for kind in [
            "task",
            "complete",
            "question",
            "needs_user",
            "request",
            "approve",
            "modify",
            "clarify",
        ] {
            assert_eq!(
                coerce_wire_body(Some(json!({"kind": kind}))).unwrap(),
                json!({"category": "command", "kind": kind}),
                "omitted category should promote: {kind}"
            );
            assert_eq!(
                coerce_wire_body(Some(json!({"category": "event", "kind": kind}))).unwrap(),
                json!({"category": "command", "kind": kind}),
                "event category should promote: {kind}"
            );
            assert_eq!(
                coerce_wire_body(Some(json!({"category": "log", "kind": kind}))).unwrap(),
                json!({"category": "command", "kind": kind}),
                "log category should promote: {kind}"
            );
        }

        assert_eq!(
            coerce_wire_body(Some(json!(
                "{\"category\":\"event\",\"kind\":\"Completion\",\"pr\":123}"
            )))
            .unwrap(),
            json!({"category": "command", "kind": "complete", "pr": 123})
        );

        assert_eq!(
            coerce_wire_body(Some(json!({"category": "custom", "kind": 123}))).unwrap(),
            json!({"category": "custom", "kind": 123})
        );
        assert_eq!(
            coerce_wire_body(Some(json!({"category": "task", "kind": null}))).unwrap(),
            json!({"category": "command", "kind": "task"})
        );
        assert_eq!(
            coerce_wire_body(Some(json!({"category": null, "message": "done"}))).unwrap(),
            json!({"message": "done"})
        );
    }

    #[test]
    fn normalize_wire_body_preserves_quiet_events_and_non_action_kinds() {
        assert_eq!(
            coerce_wire_body(Some(
                json!({"category": "event", "text": "30s before swap"})
            ))
            .unwrap(),
            json!({"category": "event", "text": "30s before swap"})
        );
        assert_eq!(
            coerce_wire_body(Some(json!({
                "category": "event",
                "kind": "ack",
                "message": "cargo build start"
            })))
            .unwrap(),
            json!({"category": "event", "kind": "ack", "message": "cargo build start"})
        );
        for kind in [
            "ack", "decision", "progress", "status", "info", "fyi", "log",
        ] {
            for cat in ["event", "state", "data", "log"] {
                assert_eq!(
                    coerce_wire_body(Some(json!({"category": cat, "kind": kind}))).unwrap(),
                    json!({"category": cat, "kind": kind}),
                    "quiet preservation failed for cat={cat} kind={kind}"
                );
            }
        }
        assert_eq!(
            coerce_wire_body(Some(json!({"category": " EVENT ", "kind": "ack"}))).unwrap(),
            json!({"category": "event", "kind": "ack"})
        );
    }

    #[tokio::test]
    async fn dispatch_wire_normalized_command_wakes_delivery_and_matches_sql_unacked() {
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};
        let _state = crate::test_env::state_dir_async().await;
        let store = mem_store().await;
        let notifier = WireNotifier::new();
        let delivery_notify = tokio::sync::Notify::new();

        let lead_lane = LaneInfo {
            id: Default::default(),
            address: LaneAddress::root("vp"),
            state: LaneState::Running,
            agent: "agy".to_string(),
            created_at: "2026-12-06T00:00:00Z".to_string(),
            pid: Some(4321),
            cwd: "/tmp/vp".to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            engine_session_id: None,
            agent_name: Some("agy".to_string()),
            sessions: Some(crate::repo::lane::info::LaneSessionsView {
                root: 1,
                focused: 1,
                sessions: vec![crate::repo::lane::info::LaneSessionView {
                    id: None,
                    key: 1,
                    agent: "agy".to_string(),
                    mode: crate::lane::session_registry::SessionMode::Gui,
                    conversation: None,
                    chat_capable: true,
                    image_capable: false,
                    attachment_support: None,
                    model_choices: vec![],
                    effort_choices: vec![],
                    output_style_choices: vec![],
                    settings: None,
                    permission_choices: vec![],
                    last_activity_at: None,
                    last_response_at: None,
                    title: None,
                    progress: None,
                    acp_config: None,
                }],
            }),
            flow_state: None,
        };
        let lanes = vec![("/repos/vp".to_string(), lead_lane)];

        let wake_fut = delivery_notify.notified();
        tokio::pin!(wake_fut);
        let resp = dispatch_wire_with_lanes(
            &store,
            &notifier,
            &delivery_notify,
            Some(&lanes),
            "send",
            json!({
                "from": "agent@vp/sub1",
                "to": ["agent@vp"],
                "body": {"category": "event", "kind": "completion", "summary": "done"}
            }),
        )
        .await
        .expect("send completion");
        tokio::time::timeout(std::time::Duration::from_millis(200), wake_fut)
            .await
            .expect("promoted completion wakes delivery_notify");
        assert_eq!(resp["woken"], true);

        let wake_fut2 = delivery_notify.notified();
        tokio::pin!(wake_fut2);
        let resp2 = dispatch_wire_with_lanes(
            &store,
            &notifier,
            &delivery_notify,
            Some(&lanes),
            "send",
            json!({
                "from": "agent@vp/sub1",
                "to": ["agent@vp"],
                "body": {"category": "task", "kind": "command"}
            }),
        )
        .await
        .expect("send swapped");
        tokio::time::timeout(std::time::Duration::from_millis(200), wake_fut2)
            .await
            .expect("swapped task/command wakes delivery_notify");
        assert_eq!(resp2["woken"], true);

        let quiet_wake = delivery_notify.notified();
        tokio::pin!(quiet_wake);
        let quiet1 = dispatch_wire_with_lanes(
            &store,
            &notifier,
            &delivery_notify,
            Some(&lanes),
            "send",
            json!({
                "from": "agent@vp/sub1",
                "to": ["agent@vp"],
                "body": {"category": "event", "kind": "ack", "message": "build start"}
            }),
        )
        .await
        .expect("send quiet ack");
        assert_eq!(quiet1["woken"], false);
        let quiet2 = dispatch_wire_with_lanes(
            &store,
            &notifier,
            &delivery_notify,
            Some(&lanes),
            "send",
            json!({
                "from": "agent@vp/sub1",
                "to": ["agent@vp"],
                "body": {"category": "event", "text": "swap in 30s"}
            }),
        )
        .await
        .expect("send quiet swap notice");
        assert_eq!(quiet2["woken"], false);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), quiet_wake)
                .await
                .is_err(),
            "quiet events must NOT wake delivery_notify"
        );

        let pending = store.unacked_commands().await.expect("unacked_commands");
        assert_eq!(
            pending.len(),
            2,
            "only promoted completion and swapped task are unacked commands"
        );
        let recvd = wire_recv_store(
            &store,
            &notifier,
            json!({"agent": "agent@vp", "timeout": 0}),
        )
        .await
        .expect("recv");
        let msgs = recvd["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["body"]["category"], "command");
        assert_eq!(msgs[0]["body"]["kind"], "complete");
        assert_eq!(msgs[1]["body"]["category"], "command");
        assert_eq!(msgs[1]["body"]["kind"], "task");
        assert_eq!(msgs[2]["body"]["category"], "event");
        assert_eq!(msgs[2]["body"]["kind"], "ack");
        assert_eq!(msgs[3]["body"]["category"], "event");
    }

    #[tokio::test]
    async fn session_handle_entid_and_short_code_interoperate_across_send_inbox_recv_and_ack() {
        use crate::lane::session_registry::{
            SessionEntry, SessionId, SessionMode, SessionRegistry, save_in,
        };
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};

        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let known = vec!["vantage-point".to_string(), "anycreative.tech".to_string()];
        save_in(
            base,
            "vantage-point",
            "sub-x",
            &SessionRegistry {
                focused: 2,
                root: 1,
                next: 3,
                sessions: vec![
                    SessionEntry {
                        id: SessionId::from("ses_1Ci5sYuD1iE3dmBy88Mmia"),
                        key: 1,
                        agent: "claude".into(),
                        mode: SessionMode::Gui,
                        conversation: None,
                        settings: None,
                        permission_mode: None,
                        start_model: None,
                        last_response: None,
                        title: None,
                        title_origin: None,
                        engine_title: None,
                    },
                    SessionEntry {
                        id: SessionId::from("ses_1CXK2Q8WPAUUueD7jdRJCt"),
                        key: 2,
                        agent: "agy".into(),
                        mode: SessionMode::Gui,
                        conversation: None,
                        settings: None,
                        permission_mode: None,
                        start_model: None,
                        last_response: None,
                        title: None,
                        title_origin: None,
                        engine_title: None,
                    },
                ],
            },
        )
        .unwrap();

        let sub_lane = LaneInfo {
            id: Default::default(),
            address: LaneAddress::sub("vantage-point", "sub-x"),
            state: LaneState::Running,
            agent: "claude".into(),
            created_at: "2026-12-16T00:00:00Z".into(),
            pid: Some(999),
            cwd: "/repos/vp/.vp/lanes/sub-x".into(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            engine_session_id: None,
            agent_name: Some("claude".into()),
            sessions: None,
            flow_state: None,
        };
        let lanes = vec![("/repos/vp".to_string(), sub_lane)];

        let store = mem_store().await;
        let notifier = WireNotifier::new();
        let notify = tokio::sync::Notify::new();

        // 1. フル EntId `ses_...` で送信 → 非 root (#2) の `agy@JCt` が deliverable と判定され woken=true
        let sent1 = dispatch_wire_with_lanes_in(
            base,
            &known,
            &store,
            &notifier,
            &notify,
            Some(&lanes),
            "send",
            json!({
                "from": "ses_1Ci5sYuD1iE3dmBy88Mmia",
                "to": ["ses_1CXK2Q8WPAUUueD7jdRJCt"],
                "body": {"category": "command", "message": "ping by entid"}
            }),
        )
        .await
        .expect("send by entid");
        assert_eq!(sent1["woken"], true);
        let msg1_id = sent1["id"].as_str().unwrap().to_string();

        // `<agent>@<3文字>` で inbox & recv でき、`from` / `to` は `<agent>@<3文字>` に正規化されている
        let inbox = dispatch_wire_with_lanes_in(
            base,
            &known,
            &store,
            &notifier,
            &notify,
            Some(&lanes),
            "unread-count",
            json!({"agent": "agy@JCt"}),
        )
        .await
        .unwrap();
        assert_eq!(inbox["total"], 1);

        let recvd1 = dispatch_wire_with_lanes_in(
            base,
            &known,
            &store,
            &notifier,
            &notify,
            Some(&lanes),
            "recv",
            json!({"agent": "agy@JCt", "timeout": 0}),
        )
        .await
        .unwrap();
        assert_eq!(recvd1["count"], 1);
        assert_eq!(recvd1["messages"][0]["from"], "claude@mia");
        assert_eq!(recvd1["messages"][0]["to"], json!(["agy@JCt"]));

        // フル EntId で ack しても `<agent>@<3文字>` と同じ台帳に記録され unacked_commands から消える
        let ack1 = dispatch_wire_with_lanes_in(
            base,
            &known,
            &store,
            &notifier,
            &notify,
            Some(&lanes),
            "ack",
            json!({"message_id": msg1_id, "agent": "ses_1CXK2Q8WPAUUueD7jdRJCt"}),
        )
        .await
        .unwrap();
        assert_eq!(ack1["acked"], true);
        assert!(store.unacked_commands().await.unwrap().is_empty());

        // 2. 逆方向: `<agent>@<3文字>` で送信 → フル EntId `ses_...`（または 6 文字コード `agy@jdRJCt`）で recv できる
        dispatch_wire_with_lanes_in(
            base,
            &known,
            &store,
            &notifier,
            &notify,
            Some(&lanes),
            "send",
            json!({
                "from": "agent@vantage-point",
                "to": ["agy@JCt"],
                "body": {"category": "event", "message": "ping by short code"}
            }),
        )
        .await
        .expect("send by short code");

        let recvd2 = dispatch_wire_with_lanes_in(
            base,
            &known,
            &store,
            &notifier,
            &notify,
            Some(&lanes),
            "recv",
            json!({"agent": "ses_1CXK2Q8WPAUUueD7jdRJCt", "timeout": 0}),
        )
        .await
        .unwrap();
        assert_eq!(recvd2["count"], 1);
        assert_eq!(
            recvd2["messages"][0]["body"]["message"],
            "ping by short code"
        );

        // 3. 万一同 agent の末尾 3 文字衝突が存在する場合: 3 文字指定は Err、フル EntId 指定は一意な最小末尾長 4 文字 `agy@RJCt` へ自動伸長
        save_in(
            base,
            "anycreative.tech",
            "lead",
            &SessionRegistry {
                focused: 1,
                root: 1,
                next: 2,
                sessions: vec![SessionEntry {
                    id: SessionId::from("ses_1ZZZZZZZZZZZZZZZZZZJCt"),
                    key: 1,
                    agent: "agy".into(),
                    mode: SessionMode::Gui,
                    conversation: None,
                    settings: None,
                    permission_mode: None,
                    start_model: None,
                    last_response: None,
                    title: None,
                    title_origin: None,
                    engine_title: None,
                }],
            },
        )
        .unwrap();
        assert!(canonicalize_session_wire_addr_in(base, &known, Some(&lanes), "agy@JCt").is_err());
        assert_eq!(
            canonicalize_session_wire_addr_in(
                base,
                &known,
                Some(&lanes),
                "ses_1CXK2Q8WPAUUueD7jdRJCt"
            )
            .unwrap(),
            "agy@RJCt"
        );
        assert_eq!(
            canonicalize_session_wire_addr_in(base, &known, Some(&lanes), "agy@jdRJCt").unwrap(),
            "agy@RJCt"
        );
    }

    #[tokio::test]
    async fn session_addressed_reply_excludes_self_for_explicit_or_inferred_lane_sender() {
        use crate::lane::session_registry::{
            SessionEntry, SessionId, SessionMode, SessionRegistry, save_in,
        };
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};

        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let known = vec!["vantage-point".to_string()];
        save_in(
            base,
            "vantage-point",
            "sub-x",
            &SessionRegistry {
                focused: 2,
                root: 1,
                next: 3,
                sessions: vec![
                    SessionEntry {
                        id: SessionId::from("ses_1Ci5sYuD1iE3dmBy88Mmia"),
                        key: 1,
                        agent: "claude".into(),
                        mode: SessionMode::Gui,
                        conversation: None,
                        settings: None,
                        permission_mode: None,
                        start_model: None,
                        last_response: None,
                        title: None,
                        title_origin: None,
                        engine_title: None,
                    },
                    SessionEntry {
                        id: SessionId::from("ses_1CXK2Q8WPAUUueD7jdRJCt"),
                        key: 2,
                        agent: "agy".into(),
                        mode: SessionMode::Gui,
                        conversation: None,
                        settings: None,
                        permission_mode: None,
                        start_model: None,
                        last_response: None,
                        title: None,
                        title_origin: None,
                        engine_title: None,
                    },
                ],
            },
        )
        .unwrap();

        let lead_lane = LaneInfo {
            id: Default::default(),
            address: LaneAddress::root("vantage-point"),
            state: LaneState::Running,
            agent: "claude".into(),
            created_at: "2026-12-16T00:00:00Z".into(),
            pid: Some(100),
            cwd: "/repos/vp".into(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            engine_session_id: None,
            agent_name: Some("claude".into()),
            sessions: None,
            flow_state: None,
        };
        let sub_lane = LaneInfo {
            id: Default::default(),
            address: LaneAddress::sub("vantage-point", "sub-x"),
            state: LaneState::Running,
            agent: "claude".into(),
            created_at: "2026-12-16T00:00:00Z".into(),
            pid: Some(999),
            cwd: "/repos/vp/.vp/lanes/sub-x".into(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            engine_session_id: None,
            agent_name: Some("claude".into()),
            sessions: None,
            flow_state: None,
        };
        let lanes = vec![
            ("/repos/vp".to_string(), lead_lane),
            ("/repos/vp".to_string(), sub_lane),
        ];

        let store = mem_store().await;
        let notifier = WireNotifier::new();
        let notify = tokio::sync::Notify::new();

        // Lead sends a command to individual non-root session `agy@JCt` on `vantage-point/sub-x`
        let root_sent = dispatch_wire_with_lanes_in(
            base,
            &known,
            &store,
            &notifier,
            &notify,
            Some(&lanes),
            "send",
            json!({
                "from": "agent@vantage-point",
                "to": ["agy@JCt"],
                "body": {"category": "command", "kind": "question", "message": "status?"}
            }),
        )
        .await
        .expect("initial send");
        let root_id = root_sent["id"].as_str().unwrap().to_string();
        dispatch_wire_with_lanes_in(
            base,
            &known,
            &store,
            &notifier,
            &notify,
            Some(&lanes),
            "ack",
            json!({"message_id": root_id, "agent": "agy@JCt"}),
        )
        .await
        .unwrap();

        // 1. Reply with omitted `from` (MCP default lane role `agent@vantage-point/sub-x`)
        //    must infer `from = "agy@JCt"` and exclude `agy@JCt` from `reply.to`!
        let reply1 = dispatch_wire_with_lanes_in(
            base,
            &known,
            &store,
            &notifier,
            &notify,
            Some(&lanes),
            "send",
            json!({
                "from": "agent@vantage-point/sub-x",
                "reply_to": root_id,
                "body": {"category": "command", "kind": "ready", "message": "done"}
            }),
        )
        .await
        .expect("reply with lane role default");
        let reply1_id = reply1["id"].as_str().unwrap();
        let reply1_msg = store.get_message(reply1_id).await.unwrap().unwrap();
        assert_eq!(reply1_msg.from, "agy@JCt");
        assert_eq!(
            reply1_msg.to,
            vec!["agent@vantage-point".to_string()],
            "reply.to must NOT retain self (`agy@JCt`)"
        );

        // 2. Reply with explicit `from: "ses_1CXK2Q8WPAUUueD7jdRJCt"` also canonicalizes to `agy@JCt` and excludes self
        let reply2 = dispatch_wire_with_lanes_in(
            base,
            &known,
            &store,
            &notifier,
            &notify,
            Some(&lanes),
            "send",
            json!({
                "from": "ses_1CXK2Q8WPAUUueD7jdRJCt",
                "reply_to": root_id,
                "body": {"category": "event", "message": "follow-up note"}
            }),
        )
        .await
        .expect("reply with explicit entid");
        let reply2_id = reply2["id"].as_str().unwrap();
        let reply2_msg = store.get_message(reply2_id).await.unwrap().unwrap();
        assert_eq!(reply2_msg.from, "agy@JCt");
        assert_eq!(reply2_msg.to, vec!["agent@vantage-point".to_string()]);
    }
}
