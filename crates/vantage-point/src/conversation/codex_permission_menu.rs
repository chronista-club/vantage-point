use super::super::event::{CodexPermissionChoice, ConversationEvent};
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
    /// 同じ権限で TUI を起動する引数。
    pub cli_args: &'static [&'static str],
}

pub(crate) const PRESETS: [PermissionPreset; 4] = [
    PermissionPreset {
        id: "read-only",
        label: "承認を求める",
        description: "読み取りを基本にし、編集やネット利用は承認を求めます。",
        profile: ":read-only",
        approval: "on-request",
        reviewer: "user",
        cli_args: &["-s", "read-only", "-a", "on-request"],
    },
    PermissionPreset {
        id: "standard",
        label: "標準",
        description: "作業範囲内の編集を許可し、範囲外の操作は承認を求めます。",
        profile: ":workspace",
        approval: "on-request",
        reviewer: "user",
        cli_args: &["-s", "workspace-write", "-a", "on-request"],
    },
    PermissionPreset {
        id: "auto-review",
        label: "代わりに承認",
        description: "標準の作業範囲を使い、承認が必要な操作を自動レビューへ渡します。",
        profile: ":workspace",
        approval: "on-request",
        reviewer: "auto_review",
        cli_args: &["--approve-for-me"],
    },
    PermissionPreset {
        id: "full-access",
        label: "フルアクセス",
        description: "ファイルとネットワークへのアクセス制限を外します。",
        profile: ":danger-full-access",
        approval: "never",
        reviewer: "user",
        cli_args: &["-s", "danger-full-access", "-a", "never"],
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
    let cwd = inner
        .state
        .lock()
        .expect("rpc state lock")
        .config
        .runtime
        .as_ref()
        .and_then(|runtime| runtime.cwd.clone())
        .ok_or_else(|| {
            anyhow::anyhow!("会話の作業場所を確認できません。再接続してから変更してください。")
        })?;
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
        {
            let mut state = inner.state.lock().expect("rpc state lock");
            anyhow::ensure!(
                !state.dead && state.thread_id.as_deref() == Some(&thread),
                "会話が切り替わっています。"
            );
            anyhow::ensure!(
                !state.turn_active
                    && state.queue.is_empty()
                    && state.native_queue.items.is_empty()
                    && !state.queue_busy
                    && !state.queue_dirty
                    && !state.queue_refreshing
                    && state.native_queue.ready,
                "応答と待機入力の完了後に権限を変更してください。"
            );
            anyhow::ensure!(
                state.config.runtime.is_some(),
                "実効権限の取得完了後に変更してください。"
            );
            state.queue_busy = true;
            state.config.permission_choices = None;
            let event = RpcInner::config_event(&state);
            inner.emit_locked(&mut state, event);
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
            let (approval, reviewer) = {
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
                let runtime = state
                    .config
                    .runtime
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("実効権限が未確認です。"))?;
                if runtime.preset.as_deref() == Some(choice.view.id.as_str())
                    || (choice.approval.is_none()
                        && runtime.profile.as_deref() == Some(choice.profile.as_str()))
                {
                    return Ok(());
                }
                (
                    choice
                        .approval
                        .map(str::to_owned)
                        .unwrap_or_else(|| runtime.approval.clone()),
                    choice
                        .reviewer
                        .map(str::to_owned)
                        .or_else(|| runtime.reviewer.clone()),
                )
            };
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
            // キャッシュ一致では成功にしない。購読開始後に届いた native 通知が必要。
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
                        && runtime.profile.as_deref() == Some(&choice.profile)
                        && runtime.approval == approval
                        && runtime.reviewer == reviewer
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
        state.queue_busy = false;
        if result.is_err() && update_attempted {
            // 遅れて反映される可能性があるため、以前の権限を現在値として残さない。
            state.config.runtime = None;
            let event = RpcInner::config_event(&state);
            inner.emit_locked(&mut state, event);
        }
        result
    })
    .await?
}
