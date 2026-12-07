use serde::{Deserialize, Serialize};

use super::state::RepoState;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Delegation {
    pub id: String,
    pub requester: String,
    pub doer: String,
    pub task: String,
    pub state: DelegationState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DelegationState {
    Pending,
    Active,
    AwaitingResponse,
    Done,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(crate) enum Outcome {
    Done { result: String },
    Failed { reason: String },
    NeedsInput { question: String },
}

pub(crate) fn lane_query_for(addr: &str) -> String {
    let rest = addr.strip_prefix("agent@").unwrap_or(addr);
    match rest.split_once('/') {
        Some((_, tail))
            if tail == crate::repo::lane::ROOT_LANE_NAME
                || tail == "lead"
                || vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&tail)
                || tail.starts_with("sub/")
                || tail.starts_with("wing/") =>
        {
            rest.to_string()
        }
        Some((repo, name)) => format!("{repo}/sub/{name}"),
        None => format!("{rest}/{}", crate::repo::lane::ROOT_LANE_NAME),
    }
}

/// 改行は入れない（Enter は別送されるので、本文中の改行はプロンプトの途中送信を招く）。
pub(crate) fn doer_wake_prompt(id: &str, requester: &str, task: &str) -> String {
    format!(
        "[委譲 {id}] {requester} からタスクを委譲されました: {task} — 完了したら \
         mcp__vantage-point__complete(id=\"{id}\", outcome=\"done\", result=\"<結果の要約>\") で \
         報告してください (失敗時は outcome=\"failed\", result=\"<失敗理由>\"、進めるのに確認が要る \
         ときは outcome=\"needs_input\", result=\"<質問>\" で requester に聞けます)。"
    )
}

pub(crate) fn requester_wake_prompt(id: &str, doer: &str, task: &str, outcome: &Outcome) -> String {
    match outcome {
        Outcome::Done { result } => format!(
            "[委譲 {id} → Done] {doer} に委譲したタスク「{task}」が完了しました。結果: {result}。\
             委譲待ちで中断していた作業を再開してください。"
        ),
        Outcome::Failed { reason } => format!(
            "[委譲 {id} → Failed] {doer} に委譲したタスク「{task}」が失敗しました。理由: {reason}。\
             再委譲・自分で実施・スコープ変更などを判断してください。"
        ),
        Outcome::NeedsInput { question } => format!(
            "[委譲 {id} ← 質問] {doer} がタスク「{task}」を進めるのに確認したいことがあります: {question} \
             — mcp__vantage-point__respond(id=\"{id}\", answer=\"<回答>\") で回答すると doer が再開します。"
        ),
    }
}

fn respond_wake_prompt(id: &str, task: &str, answer: &str) -> String {
    format!(
        "[委譲 {id} → 回答] あなたが聞いた件への回答: {answer} — タスク「{task}」の続きを進め、\
         完了したら mcp__vantage-point__complete(id=\"{id}\", outcome=\"done\", result=\"<結果>\") で \
         報告してください。"
    )
}

pub(crate) async fn handle_delegate(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let doer = payload
        .get("doer")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("delegate: 'doer' required")?
        .to_string();
    let task = payload
        .get("task")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("delegate: 'task' required")?
        .to_string();
    let requester = payload
        .get("requester")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("delegate: 'requester' required")?
        .to_string();

    let id = format!("dlg-{}", uuid::Uuid::new_v4());

    super::daemon_wire::call(
        "/api/delegation/create",
        serde_json::json!({ "id": id, "requester": requester, "doer": doer, "task": task }),
    )
    .await?;

    let prompt = doer_wake_prompt(&id, &requester, &task);
    let woke = state.nudge_lane(&doer, &prompt).await;
    mark_delivered(&id, woke).await;

    tracing::debug!("delegate {id}: {requester} → {doer} (woke={woke})");

    Ok(serde_json::json!({ "id": id, "state": "active", "woke": woke }))
}

pub(crate) async fn handle_complete(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let id = payload
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("complete: 'id' required")?
        .to_string();
    let outcome: Outcome = payload
        .get("outcome")
        .cloned()
        .ok_or_else(|| "complete: 'outcome' required".to_string())
        .and_then(|v| {
            serde_json::from_value(v).map_err(|e| format!("complete: invalid outcome ({e})"))
        })?;

    let rec = super::daemon_wire::call(
        "/api/delegation/complete",
        serde_json::json!({ "id": id, "outcome": outcome }),
    )
    .await?;
    let requester = rec["requester"].as_str().unwrap_or_default().to_string();
    let doer = rec["doer"].as_str().unwrap_or_default().to_string();
    let task = rec["task"].as_str().unwrap_or_default().to_string();
    let state_str = rec["state"].as_str().unwrap_or("done").to_string();

    let prompt = requester_wake_prompt(&id, &doer, &task, &outcome);
    let woke = state.nudge_lane(&requester, &prompt).await;
    mark_delivered(&id, woke).await;

    tracing::debug!("complete {id}: {state_str} → wake {requester} (woke={woke})");

    Ok(serde_json::json!({ "id": id, "state": state_str, "woke": woke }))
}

pub(crate) async fn handle_respond(
    state: &RepoState,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let id = payload
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("respond: 'id' required")?
        .to_string();
    let answer = payload
        .get("answer")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("respond: 'answer' required")?
        .to_string();

    let rec = super::daemon_wire::call("/api/delegation/respond", serde_json::json!({ "id": id }))
        .await?;
    let doer = rec["doer"].as_str().unwrap_or_default().to_string();
    let task = rec["task"].as_str().unwrap_or_default().to_string();

    let prompt = respond_wake_prompt(&id, &task, &answer);
    let woke = state.nudge_lane(&doer, &prompt).await;
    mark_delivered(&id, woke).await;

    tracing::debug!("respond {id}: → wake {doer} (woke={woke})");

    Ok(serde_json::json!({ "id": id, "state": "active", "woke": woke }))
}

async fn mark_delivered(id: &str, delivered: bool) {
    let _ = super::daemon_wire::call(
        "/api/delegation/mark_delivered",
        serde_json::json!({ "id": id, "delivered": delivered }),
    )
    .await;
}

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use super::lane::LaneInfo;

const RECONCILE_TICK: Duration = Duration::from_secs(30);
const TIMEOUT_MS: i64 = 30 * 60 * 1000;

/// respond 直後の active は answer が保存されていないため、doer には task を再送する。
fn wake_for(d: &Delegation) -> (String, String) {
    match d.state {
        DelegationState::Active | DelegationState::Pending => (
            d.doer.clone(),
            doer_wake_prompt(&d.id, &d.requester, &d.task),
        ),
        DelegationState::Done | DelegationState::Failed | DelegationState::AwaitingResponse => {
            let outcome = d.outcome.clone().unwrap_or(Outcome::Failed {
                reason: "(unknown)".to_string(),
            });
            (
                d.requester.clone(),
                requester_wake_prompt(&d.id, &d.doer, &d.task, &outcome),
            )
        }
    }
}

pub(crate) async fn reconcile_loop(
    store: crate::capability::DelegationStore,
    lane_registry: Arc<RwLock<HashMap<String, Vec<LaneInfo>>>>,
    control_channels: crate::daemon::server::ControlChannels,
    shutdown: CancellationToken,
) {
    tracing::info!(
        "delegation reconcile loop 起動 (tick={:?}, timeout={}ms)",
        RECONCILE_TICK,
        TIMEOUT_MS
    );
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = tokio::time::sleep(RECONCILE_TICK) => {}
        }
        if let Err(e) = reconcile_pulse(&store, &lane_registry, &control_channels, TIMEOUT_MS).await
        {
            tracing::warn!("delegation reconcile pulse 失敗 (次 tick で再試行): {e}");
        }
    }
    tracing::info!("delegation reconcile loop: shutdown");
}

async fn reconcile_pulse(
    store: &crate::capability::DelegationStore,
    lane_registry: &Arc<RwLock<HashMap<String, Vec<LaneInfo>>>>,
    control_channels: &crate::daemon::server::ControlChannels,
    timeout_ms: i64,
) -> anyhow::Result<()> {
    let now = chrono::Utc::now().timestamp_millis();

    // fail_timeout は state ガード付き（race で done に遷移済なら no-op）なので結果の state を見る。
    for d in store.list_stale_open(now - timeout_ms).await? {
        if let Some(updated) = store.fail_timeout(&d.id).await?
            && updated.state == DelegationState::Failed
        {
            tracing::info!("delegation reconcile: timeout → Failed (id={})", d.id);
        }
    }

    let undelivered = store.list_undelivered().await?;
    if undelivered.is_empty() {
        return Ok(());
    }
    let lanes: Vec<(String, LaneInfo)> = lane_registry
        .read()
        .await
        .iter()
        .flat_map(|(k, v)| v.iter().map(move |l| (k.clone(), l.clone())))
        .collect();
    for d in undelivered {
        let (target, text) = wake_for(&d);
        let Some(display) = super::delivery_actor::wire_agent_to_lane_display(&target) else {
            continue;
        };
        let Some(nudge) = super::delivery_actor::pick_nudge_target(&lanes, &display) else {
            continue;
        };
        // method は root の mode で分岐する。Chat lane に lane_nudge を送ると PtySlot 不在で必ず失敗し、
        // delivered が立たず永久リトライになる。
        let root_mode = super::delivery_actor::lane_identity_from_agent(&target)
            .map(|(p, l)| crate::lane::session_registry::root_mode(&p, &l))
            .unwrap_or_default();
        let forwarded = crate::daemon::server::forward_to_sp_control(
            control_channels,
            &nudge.path_key,
            super::delivery_actor::nudge_method_for(root_mode),
            &serde_json::json!({ "lane": nudge.lane_display, "text": text }),
        )
        .await;
        if forwarded.is_ok() {
            store.mark_delivered(&d.id, true).await?;
            tracing::info!(
                "delegation reconcile: re-nudge delivered (id={}, target={})",
                d.id,
                target
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reconcile_loop_exits_on_cancel() {
        let db = crate::db::VpDb::connect_mem().await.unwrap();
        db.define_schema().await.unwrap();
        let store = crate::capability::DelegationStore::new(Arc::new(db.inner().clone()));
        let lane_registry = Arc::new(RwLock::new(HashMap::new()));
        let control_channels = Arc::new(crate::repo::repo_registry::RepoRuntimes::new());
        let shutdown = CancellationToken::new();
        let handle = tokio::spawn(reconcile_loop(
            store,
            lane_registry,
            control_channels,
            shutdown.clone(),
        ));
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("cancel で 1 秒以内に終わる")
            .expect("panic せず終わる");
    }

    #[test]
    fn lane_query_wire_main_to_lane() {
        assert_eq!(lane_query_for("agent@vp"), "vp/lead");
    }

    #[test]
    fn lane_query_wire_sub_to_lane() {
        assert_eq!(lane_query_for("agent@vp/feat-api"), "vp/sub/feat-api");
    }

    #[test]
    fn lane_query_bare_lane_form_passthrough() {
        assert_eq!(lane_query_for("vp/lead"), "vp/lead");
        assert_eq!(lane_query_for("vp/sub/x"), "vp/sub/x");
        assert_eq!(lane_query_for("vp/root"), "vp/root");
        assert_eq!(lane_query_for("vp/lead"), "vp/lead");
        assert_eq!(lane_query_for("vp/wing/x"), "vp/wing/x");
    }

    #[test]
    fn outcome_serde_roundtrip() {
        let done = Outcome::Done {
            result: "ok".to_string(),
        };
        let v = serde_json::to_value(&done).unwrap();
        assert_eq!(v, serde_json::json!({"kind": "done", "result": "ok"}));
        let back: Outcome = serde_json::from_value(v).unwrap();
        assert!(matches!(back, Outcome::Done { result } if result == "ok"));

        let failed: Outcome =
            serde_json::from_value(serde_json::json!({"kind": "failed", "reason": "boom"}))
                .unwrap();
        assert!(matches!(failed, Outcome::Failed { reason } if reason == "boom"));

        let ni = Outcome::NeedsInput {
            question: "どの DB?".to_string(),
        };
        let v = serde_json::to_value(&ni).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"kind": "needsinput", "question": "どの DB?"})
        );
        let back: Outcome = serde_json::from_value(v).unwrap();
        assert!(matches!(back, Outcome::NeedsInput { question } if question == "どの DB?"));
    }

    #[test]
    fn doer_prompt_is_single_line_and_self_contained() {
        let p = doer_wake_prompt("dlg-1", "agent@vp", "DB schema を書く");
        assert!(!p.contains('\n'), "wake prompt は単一行 (Enter 別送のため)");
        assert!(p.contains("dlg-1"));
        assert!(p.contains("DB schema を書く"));
        assert!(p.contains("mcp__vantage-point__complete"));
    }

    #[test]
    fn wake_for_targets_by_state() {
        let base = Delegation {
            id: "dlg-1".into(),
            requester: "agent@vp".into(),
            doer: "agent@vp/w1".into(),
            task: "T".into(),
            state: DelegationState::Active,
            outcome: None,
        };
        let (target, text) = wake_for(&base);
        assert_eq!(target, "agent@vp/w1");
        assert!(text.contains("委譲されました"));

        let done = Delegation {
            state: DelegationState::Done,
            outcome: Some(Outcome::Done { result: "R".into() }),
            ..base.clone()
        };
        let (target, text) = wake_for(&done);
        assert_eq!(target, "agent@vp");
        assert!(text.contains("→ Done"));

        let ni = Delegation {
            state: DelegationState::AwaitingResponse,
            outcome: Some(Outcome::NeedsInput {
                question: "Q?".into(),
            }),
            ..base.clone()
        };
        let (target, text) = wake_for(&ni);
        assert_eq!(target, "agent@vp");
        assert!(text.contains("← 質問"));
    }
}
