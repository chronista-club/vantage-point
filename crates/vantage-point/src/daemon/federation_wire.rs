//! wire の node 境界。アドレス変換と routing 計画は transport の副作用から分離する。

use crate::capability::wiremsg_store::WireMessage;
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[cfg(test)]
#[path = "federation_wire_tests.rs"]
mod tests;

pub(crate) fn address_host(addr: &str) -> Option<&str> {
    address_host_known(addr, &[])
}

pub(crate) fn address_host_known<'a>(addr: &'a str, hosts: &[String]) -> Option<&'a str> {
    let (actor, location) = addr.split_once('@')?;
    if actor == "vp-cli" && !location.contains('/') {
        return Some(location);
    }
    let (host, _) = location.split_once('/')?;
    (host.contains('.') || hosts.iter().any(|known| known == host)).then_some(host)
}

pub(crate) fn qualify_address(addr: &str, host: &str) -> String {
    qualify_known(addr, host, &[host.to_string()])
}

fn qualify_known(addr: &str, host: &str, hosts: &[String]) -> String {
    if !addr.contains('@') {
        return format!("vp-cli@{host}");
    }
    let normalized = WireMessage::normalize_with_hosts(addr, hosts);
    if address_host_known(&normalized, hosts).is_some() {
        return normalized;
    }
    let (actor, location) = normalized.split_once('@').unwrap();
    format!("{actor}@{host}/{location}")
}

fn qualify_recipient(addr: &str, own: &str, hosts: &[String]) -> String {
    let canonical = if addr.contains('@') {
        WireMessage::normalize_with_hosts(addr, hosts)
    } else {
        WireMessage::canonicalize_query_agent(addr)
    };
    qualify_known(&canonical, own, hosts)
}

pub(crate) fn localize_address(addr: &str, own: &str) -> String {
    if let Some((actor, location)) = addr.trim().split_once('@') {
        if actor == "vp-cli" && location == own {
            return "vp-cli".into();
        }
        if let Some(rest) = location.strip_prefix(&format!("{own}/")) {
            return WireMessage::canonicalize_query_agent(&format!("{actor}@{rest}"));
        }
    }
    addr.trim().to_string()
}

pub(crate) fn is_inbound(payload: &Value, own: &str) -> bool {
    payload
        .get("federation_from")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        || payload
            .get("from")
            .and_then(Value::as_str)
            .and_then(address_host)
            .is_some_and(|host| host != own)
}

pub(crate) fn normalize_inbound(mut payload: Value, own: &str) -> Value {
    if let Some(peer) = payload
        .get("federation_from")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        let from = payload
            .get("from")
            .and_then(Value::as_str)
            .unwrap_or("vp-cli");
        payload["from"] = qualify_address(from, peer).into();
    } else if !is_inbound(&payload, own)
        && let Some(from) = payload.get("from").and_then(Value::as_str)
        && from.contains('@')
    {
        payload["from"] = localize_address(from, own).into();
    }
    if let Some(to) = payload.get_mut("to").and_then(Value::as_array_mut) {
        for addr in to {
            if let Some(value) = addr.as_str() {
                *addr = localize_address(value, own).into();
            }
        }
    }
    payload
}

/// 参加者の住所から転送先 node を重複なく列挙する。
pub(crate) fn remote_hosts(message: &WireMessage, own: &str) -> BTreeSet<String> {
    message
        .to
        .iter()
        .filter_map(|addr| address_host_known(addr, &message.federation_hosts))
        .filter(|host| *host != own)
        .map(str::to_string)
        .collect()
}

pub(crate) fn envelope(message: &WireMessage, own: &str) -> Value {
    json!({
        "id": message.id,
        "from": qualify_known(&message.from, own, &message.federation_hosts),
        "to": message.to.iter().map(|addr| qualify_recipient(addr, own, &message.federation_hosts)).collect::<Vec<_>>(),
        "body": message.body,
        "reply_to": message.prev,
        "federation_from": own,
        "federation_hosts": message.federation_hosts,
    })
}

fn envelope_for_node(message: &WireMessage, own: &str, target: &str) -> Value {
    let mut wire = envelope(message, own);
    // 旧 peer にも自 node 宛ては logical address で届ける。短い明示 handle の再修飾も避ける。
    wire["to"] = message
        .to
        .iter()
        .map(|addr| {
            let local = localize_address(addr, target);
            if &local != addr {
                local
            } else {
                qualify_recipient(addr, own, &message.federation_hosts)
            }
        })
        .collect::<Vec<_>>()
        .into();
    wire
}

/// 保存後の配送失敗は構造化した結果で返す。Err にすると古い peer が全体を再送しうる。
pub(crate) async fn send(
    store: &crate::capability::WiremsgStore,
    notifier: &crate::capability::WireNotifier,
    delivery: &tokio::sync::Notify,
    lanes: Option<&[(String, crate::repo::lane::LaneInfo)]>,
    mut payload: Value,
    own: &str,
    hub_addr: Option<&str>,
) -> Result<Value, String> {
    let explicit = payload
        .get("node")
        .and_then(Value::as_str)
        .filter(|node| !node.is_empty())
        .map(str::to_string);
    let inbound = is_inbound(&payload, own);
    if inbound && explicit.is_some() {
        return Err("wire: inbound envelope cannot request federation forwarding".into());
    }
    if let Some(node) = &explicit
        && let Some(to) = payload.get_mut("to").and_then(Value::as_array_mut)
    {
        for target in to {
            if let Some(addr) = target.as_str() {
                if let Some(host) = address_host(addr)
                    && host != node
                {
                    return Err(format!(
                        "wire: destination host {host} conflicts with --node {node}"
                    ));
                }
                let logical = if addr.contains('@') {
                    addr.to_string()
                } else {
                    WireMessage::canonicalize_query_agent(addr)
                };
                *target = qualify_address(&logical, node).into();
            }
        }
    }
    let message =
        super::wire_ops::prepare_wire_message_with_lanes(store, lanes, payload, own).await?;
    let mut hosts = if inbound {
        BTreeSet::new()
    } else {
        remote_hosts(&message, own)
    };
    if let Some(node) = explicit
        && node != own
    {
        hosts.insert(node);
    }
    if !hosts.is_empty() && hub_addr.is_none() {
        return Err("wire: hub addr 未設定（env CHRONISTA_HUB_ADDR / config.kdl hub-addr）— federation 無効".into());
    }
    let envelopes: Vec<_> = hosts
        .iter()
        .map(|host| (host.clone(), envelope_for_node(&message, own, host)))
        .collect();
    let (mut response, is_command) =
        super::wire_ops::deliver_prepared(store, notifier, lanes, message, own, &hosts).await?;
    if is_command {
        delivery.notify_one();
    }
    if response["duplicate"] == true {
        if !hosts.is_empty() {
            response["status"] = "partial".into();
            response["federated"] = hosts.iter().map(|host| json!({
                "node": host, "status": "not_replayed", "error": "message already stored; remote delivery not rechecked"
            })).collect::<Vec<_>>().into();
        }
        return Ok(response);
    }
    let mut routes = Vec::new();
    for (host, wire) in envelopes {
        let result =
            super::hub_client::federate_wire_send(hub_addr.unwrap(), &host, own, &wire).await;
        routes.push(match result {
            Ok(()) => json!({"node": host, "status": "sent"}),
            Err(error) => {
                json!({"node": host, "status": "unknown_or_failed", "error": format!("{error:#}")})
            }
        });
    }
    if routes.iter().any(|route| route["status"] != "sent") {
        response["status"] = "partial".into();
    }
    if !routes.is_empty() {
        response["federated"] = routes.into();
    }
    Ok(response)
}
