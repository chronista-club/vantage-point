use crate::capability::DelegationStore;
use crate::repo::delegation::Outcome;

fn record_json(d: &crate::repo::delegation::Delegation) -> serde_json::Value {
    serde_json::json!({
        "id": d.id,
        "requester": d.requester,
        "doer": d.doer,
        "task": d.task,
        "state": serde_json::to_value(d.state).unwrap_or(serde_json::Value::Null),
        "outcome": d.outcome.as_ref().map(|o| serde_json::to_value(o).ok()),
    })
}

pub(crate) async fn dispatch_delegation(
    store: &DelegationStore,
    method: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    match method {
        "create" => {
            let (id, requester, doer, task) = match (
                payload.get("id").and_then(|v| v.as_str()),
                payload.get("requester").and_then(|v| v.as_str()),
                payload.get("doer").and_then(|v| v.as_str()),
                payload.get("task").and_then(|v| v.as_str()),
            ) {
                (Some(i), Some(r), Some(d), Some(t)) => (i, r, d, t),
                _ => return Err("delegation create: id/requester/doer/task required".to_string()),
            };
            store
                .create(id, requester, doer, task)
                .await
                .map(|d| record_json(&d))
                .map_err(|e| format!("delegation create: {e}"))
        }
        "complete" => {
            let Some(id) = payload.get("id").and_then(|v| v.as_str()) else {
                return Err("delegation complete: 'id' required".to_string());
            };
            let outcome: Outcome = match payload
                .get("outcome")
                .cloned()
                .map(serde_json::from_value::<Outcome>)
            {
                Some(Ok(o)) => o,
                _ => return Err("delegation complete: invalid outcome".to_string()),
            };
            match store.apply_complete(id, &outcome).await {
                Ok(Some(d)) => Ok(record_json(&d)),
                Ok(None) => Err(format!("complete: unknown delegation id: {id}")),
                Err(e) => Err(format!("delegation complete: {e}")),
            }
        }
        "respond" => {
            let Some(id) = payload.get("id").and_then(|v| v.as_str()) else {
                return Err("delegation respond: 'id' required".to_string());
            };
            match store.apply_respond(id).await {
                Ok(Some(d)) => Ok(record_json(&d)),
                Ok(None) => Err(format!("respond: unknown delegation id: {id}")),
                Err(e) => Err(format!("delegation respond: {e}")),
            }
        }
        "poll" => {
            let Some(agent) = payload.get("agent").and_then(|v| v.as_str()) else {
                return Err("delegation poll: 'agent' required".to_string());
            };
            store
                .poll_for_agent(agent)
                .await
                .map(|ds| {
                    let arr: Vec<serde_json::Value> = ds.iter().map(record_json).collect();
                    serde_json::json!({ "delegations": arr })
                })
                .map_err(|e| format!("delegation poll: {e}"))
        }
        "list" => store
            .list_all()
            .await
            .map(|ds| {
                let arr: Vec<serde_json::Value> = ds.iter().map(record_json).collect();
                serde_json::json!({ "delegations": arr })
            })
            .map_err(|e| format!("delegation list: {e}")),
        "mark_delivered" => {
            let Some(id) = payload.get("id").and_then(|v| v.as_str()) else {
                return Err("delegation mark_delivered: 'id' required".to_string());
            };
            let delivered = payload
                .get("delivered")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            store
                .mark_delivered(id, delivered)
                .await
                .map(|()| serde_json::json!({ "status": "ok" }))
                .map_err(|e| format!("delegation mark_delivered: {e}"))
        }
        _ => Err(format!("不明な delegation method: {method}")),
    }
}
