use super::super::event::{CodexPermissionChoice, CodexRuntime, ConversationEvent};
use super::{RpcInner, native_queue};
use serde_json::{Value, json};
use std::sync::Arc;

struct Choice {
    view: CodexPermissionChoice,
    profile: String,
    approval: Option<&'static str>,
    reviewer: Option<&'static str>,
}

/// VP が名前を付けた権限の組。表示・切替・新しい会話の既定が、同じ表を使う。
pub(crate) struct PermissionPreset {
    pub id: &'static str,
    pub label: &'static str,
    description: &'static str,
    profile: &'static str,
    approval: &'static str,
    reviewer: &'static str,
}

pub(crate) const PRESETS: [PermissionPreset; 4] = [
    PermissionPreset {
        id: "read-only",
        label: "承認を求める",
        description: "読み取りを基本にし、編集やネット利用は承認を求めます。",
        profile: ":read-only",
        approval: "on-request",
        reviewer: "user",
    },
    PermissionPreset {
        id: "standard",
        label: "標準",
        description: "作業範囲内の編集を許可し、範囲外の操作は承認を求めます。",
        profile: ":workspace",
        approval: "on-request",
        reviewer: "user",
    },
    PermissionPreset {
        id: "auto-review",
        label: "代わりに承認",
        description: "標準の作業範囲を使い、承認が必要な操作を自動レビューへ渡します。",
        profile: ":workspace",
        approval: "on-request",
        reviewer: "auto_review",
    },
    PermissionPreset {
        id: "full-access",
        label: "フルアクセス",
        description: "ファイルとネットワークへのアクセス制限を外します。",
        profile: ":danger-full-access",
        approval: "never",
        reviewer: "user",
    },
];

/// 新しい thread を `mode` で始めるための `thread/start` の追加 field。
/// 名前付きプロファイルの承認方法は、切替の時と同じく native の設定に任せる。
pub(crate) fn thread_start_fields(mode: &str) -> Value {
    if let Some(preset) = PRESETS.iter().find(|p| p.id == mode) {
        json!({
            "permissions": preset.profile,
            "approvalPolicy": preset.approval,
            "approvalsReviewer": preset.reviewer,
        })
    } else if let Some(profile) = mode.strip_prefix("profile:") {
        json!({ "permissions": profile })
    } else {
        json!({})
    }
}

fn allowed(requirements: &Value, key: &str, value: &str) -> bool {
    requirements[key].is_null()
        || requirements[key]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item == value))
}

async fn choices(inner: &RpcInner, deadline: tokio::time::Instant) -> anyhow::Result<Vec<Choice>> {
    // 通知に cwd が無い・直前の変更が失敗した時は、host を起こした作業場所を使う。
    let cwd = inner
        .state
        .lock()
        .expect("rpc state lock")
        .config
        .runtime
        .as_ref()
        .and_then(|runtime| runtime.cwd.clone())
        .unwrap_or_else(|| inner.cwd.clone());
    let requirements =
        native_queue::rpc_until(inner, "configRequirements/read", json!({}), deadline).await?;
    anyhow::ensure!(
        requirements
            .get("requirements")
            .is_some_and(|r| r.is_null() || r.is_object()),
        "Codex の管理設定を確認できません。"
    );
    let requirements = &requirements["requirements"];
    let mut profiles = Vec::new();
    let mut cursors = Vec::new();
    let mut cursor = Value::Null;
    loop {
        let page = native_queue::rpc_until(
            inner,
            "permissionProfile/list",
            json!({"cwd":cwd,"limit":100,"cursor":cursor}),
            deadline,
        )
        .await?;
        let rows = page["data"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("権限候補を確認できません。"))?;
        profiles.extend(rows.iter().cloned());
        anyhow::ensure!(
            profiles.len() <= 1000,
            "権限候補が多すぎるため読み込みを中断しました。"
        );
        match page.get("nextCursor") {
            Some(Value::Null) => break,
            Some(Value::String(next))
                if !next.is_empty() && next.len() <= 32768 && !cursors.contains(next) =>
            {
                cursors.push(next.clone());
                cursor = json!(next);
            }
            _ => anyhow::bail!("権限候補の続きを確認できません。"),
        }
    }
    let mut result = Vec::new();
    for PermissionPreset {
        id,
        label,
        description,
        profile,
        approval,
        reviewer,
        ..
    } in PRESETS
    {
        let available = profiles.iter().find(|p| p["id"] == profile);
        let reason = if available.is_none() {
            Some("この Codex では対応する権限を確認できません。")
        } else if available.is_some_and(|p| p["allowed"] != true)
            || !allowed(requirements, "allowedApprovalPolicies", approval)
            || !allowed(requirements, "allowedApprovalsReviewers", reviewer)
            || (reviewer == "auto_review"
                && (requirements["featureRequirements"]["guardian_approval"] == false
                    || requirements["featureRequirements"]["auto_review"] == false))
        {
            Some("管理設定により選択できません。")
        } else {
            None
        };
        result.push(Choice {
            view: CodexPermissionChoice {
                id: id.into(),
                label: label.into(),
                description: description.into(),
                disabled_reason: reason.map(str::to_owned),
            },
            profile: profile.into(),
            approval: Some(approval),
            reviewer: Some(reviewer),
        });
    }
    for profile in profiles {
        let Some(id) = profile["id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 32768 && !id.starts_with(':'))
        else {
            continue;
        };
        result.push(Choice {
            view: CodexPermissionChoice {
                id: format!("profile:{id}"),
                label: format!("カスタム: {id}"),
                description: profile["description"]
                    .as_str()
                    .filter(|s| s.len() <= 32768)
                    .unwrap_or("名前付きプロファイル。承認方法と承認先は現在の設定を保持します。")
                    .into(),
                disabled_reason: (profile["allowed"] != true)
                    .then(|| "管理設定により選択できません。".into()),
            },
            profile: id.into(),
            approval: None,
            reviewer: None,
        });
    }
    Ok(result)
}

/// 起こした直後の host は thread を再開し終えていない。変更の場合は待機一覧の初回読込も待つ。
/// 起動に失敗した時はその理由を返す。
async fn wait_for_resume(
    inner: &RpcInner,
    change: bool,
    deadline: tokio::time::Instant,
) -> anyhow::Result<()> {
    let mut events = inner.event_tx.subscribe();
    if inner
        .state
        .lock()
        .expect("rpc state lock")
        .thread_id
        .is_some()
    {
        return Ok(());
    }
    tokio::time::timeout_at(deadline, async {
        loop {
            {
                let state = inner.state.lock().expect("rpc state lock");
                if let Some(message) = &state.startup_error {
                    anyhow::bail!("{message}");
                }
                anyhow::ensure!(!state.dead, "Codex host は終了しています");
                if state.thread_id.is_some()
                    && (!change || !(state.queue_dirty || state.queue_refreshing))
                {
                    return Ok(());
                }
            }
            if let Err(tokio::sync::broadcast::error::RecvError::Closed) = events.recv().await {
                anyhow::bail!("Codex の会話の再開を確認できません。");
            }
        }
    })
    .await
    .map_err(|_| {
        anyhow::anyhow!("Codex の会話の再開が完了していません。もう一度操作してください。")
    })?
}

pub(super) async fn control(
    inner: Arc<RpcInner>,
    thread: String,
    action: Value,
) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(25);
    tokio::spawn(async move {
        let change = action["kind"] == "permissions";
        if change && action["choice"] == "full-access" {
            anyhow::ensure!(
                action["confirmed"] == true,
                "フルアクセスの適用範囲を確認してください。"
            );
        }
        wait_for_resume(&inner, change, deadline).await?;
        {
            let mut state = inner.state.lock().expect("rpc state lock");
            anyhow::ensure!(
                !state.dead && state.thread_id.as_deref() == Some(&thread),
                "会話が切り替わっています。"
            );
            // 読むだけなら、応答や待機入力の途中でも通す。排他を取るのは変更だけ。
            anyhow::ensure!(
                !state.queue_busy,
                "実行中の操作の完了後にやり直してください。"
            );
            if change {
                anyhow::ensure!(
                    !state.turn_active
                        && state.queue.is_empty()
                        && state.native_queue.items.is_empty()
                        && !state.queue_dirty
                        && !state.queue_refreshing
                        && state.native_queue.ready,
                    "応答と待機入力の完了後に権限を変更してください。"
                );
                state.queue_busy = true;
            }
        }
        let mut update_attempted = false;
        let result = async {
            let choices = choices(&inner, deadline).await?;
            {
                let mut state = inner.state.lock().expect("rpc state lock");
                anyhow::ensure!(
                    !state.dead && state.thread_id.as_deref() == Some(&thread),
                    "設定確認中に接続が終了しました。"
                );
                state.config.permission_choices =
                    Some(choices.iter().map(|c| c.view.clone()).collect());
                crate::conversation::engine_profile::observe_codex_modes(
                    choices.iter().map(|c| c.view.clone()).collect(),
                );
                let event = RpcInner::config_event(&state);
                inner.emit_locked(&mut state, event);
            }
            if !change {
                return Ok(());
            }
            let choice = choices
                .iter()
                .find(|c| action["choice"] == c.view.id)
                .ok_or_else(|| anyhow::anyhow!("未対応の権限です。候補を開き直してください。"))?;
            anyhow::ensure!(
                choice.view.disabled_reason.is_none(),
                "{}",
                choice
                    .view
                    .disabled_reason
                    .as_deref()
                    .unwrap_or("選択できません。")
            );
            {
                let state = inner.state.lock().expect("rpc state lock");
                anyhow::ensure!(
                    !state.dead
                        && state.thread_id.as_deref() == Some(&thread)
                        && !state.turn_active
                        && state.queue.is_empty()
                        && state.native_queue.items.is_empty()
                        && !state.queue_dirty
                        && !state.queue_refreshing
                        && state.native_queue.ready,
                    "候補の確認中に会話が更新されました。応答と待機入力の完了後に変更してください。"
                );
                // 実効権限が未確認（直前の変更が失敗）なら、省略せず送り直す。
                if state.config.runtime.as_ref().is_some_and(|runtime| {
                    runtime.preset.as_deref() == Some(choice.view.id.as_str())
                        || (choice.approval.is_none()
                            && runtime.profile.as_deref() == Some(choice.profile.as_str()))
                }) {
                    return Ok(());
                }
            }
            let mut params = json!({"threadId":thread,"permissions":choice.profile});
            if let Some(approval) = choice.approval {
                params["approvalPolicy"] = json!(approval);
            }
            if let Some(reviewer) = choice.reviewer {
                params["approvalsReviewer"] = json!(reviewer);
            }
            let mut events = inner.event_tx.subscribe();
            update_attempted = true;
            native_queue::rpc_until(&inner, "thread/settings/update", params, deadline).await?;
            let confirms = |runtime: &CodexRuntime| {
                runtime.profile.as_deref() == Some(choice.profile.as_str())
                    // 名前付きプロファイルは承認方法と承認先を送らないので、指定した値だけ照合する。
                    && choice.approval.is_none_or(|value| runtime.approval == value)
                    && choice
                        .reviewer
                        .is_none_or(|value| runtime.reviewer.as_deref() == Some(value))
            };
            // Codex は値が変わらない更新を通知しない。受理され、最後の通知が選択どおりなら確定。
            {
                let mut state = inner.state.lock().expect("rpc state lock");
                anyhow::ensure!(
                    !state.dead && state.thread_id.as_deref() == Some(&thread),
                    "設定変更中に接続が終了しました。"
                );
                let known = state
                    .config
                    .runtime
                    .as_ref()
                    .or(state.unconfirmed_runtime.as_ref())
                    .filter(|runtime| confirms(runtime))
                    .cloned();
                if let Some(runtime) = known {
                    if state.config.runtime.is_none() {
                        state.config.runtime = Some(runtime);
                        let event = RpcInner::config_event(&state);
                        inner.emit_locked(&mut state, event);
                    }
                    return Ok(());
                }
            }
            // 値が変わる更新は、キャッシュではなく購読開始後に届いた native 通知で確定する。
            tokio::time::timeout_at(deadline, async {
                loop {
                    let event = events
                        .recv()
                        .await
                        .map_err(|_| anyhow::anyhow!("権限変更の通知を確認できません。"))?;
                    let state = inner.state.lock().expect("rpc state lock");
                    anyhow::ensure!(
                        !state.dead && state.thread_id.as_deref() == Some(&thread),
                        "設定変更中に接続が終了しました。"
                    );
                    if let ConversationEvent::CodexConfig {
                        config: Some(config),
                        ..
                    } = event
                        && let Some(runtime) = config.runtime
                        && confirms(&runtime)
                    {
                        return Ok(());
                    }
                }
            })
            .await
            .map_err(|_| {
                anyhow::anyhow!("権限変更の実効値を確認できません。自動再送はしていません。")
            })?
        }
        .await;
        let mut state = inner.state.lock().expect("rpc state lock");
        if change {
            state.queue_busy = false;
        }
        if result.is_err() && update_attempted {
            // 遅れて反映される可能性があるため、以前の権限を現在値として残さない。
            if let Some(runtime) = state.config.runtime.take() {
                state.unconfirmed_runtime = Some(runtime);
            }
            let event = RpcInner::config_event(&state);
            inner.emit_locked(&mut state, event);
        }
        result
    })
    .await?
}
