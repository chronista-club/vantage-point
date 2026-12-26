//! 予定の実行（action）— `bokka-resident` supervisor のロックを持つ 1 本だけが回す。
//!
//! 全 Bokka の予定を 1 件ずつ直列に走らせる。常駐モデルの起動・死活管理は supervisor の仕事で、
//! ここは結果（`resident.json`）を読むだけ。future を drop すると、走っている HTTP / CLI ごと止まる。

use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Local};

use crate::chat::{MAX_RESPONSE_BYTES, StreamEvent};
use crate::companions::turn::{ReadRevisions, finalize_reply, run_companion_turn, visible_reply};
use crate::companions::{
    BrainSpec, CompanionMessage, CompanionRole, ScheduledExchange, build_companion_system_prompt,
    list_companions, load_chat, load_companion,
};
use crate::error::Result;
use crate::resident::{ResidentState, read_status, touch};
use crate::schedule::{Claim, claim_next, finish_run};

/// 期日を見に行く間隔。
const TICK: Duration = Duration::from_secs(5);
/// 常駐モデルの読み込みを待つ上限。
const RESIDENT_WAIT: Duration = Duration::from_secs(180);
/// 1 回の実行全体の上限（モデルの読み込み待ちを含む）。
const RUN_TIMEOUT: Duration = Duration::from_secs(600);

/// 予定 1 回分の実行に要るもの一式。
#[derive(Debug, Clone)]
pub struct ScheduledTurn {
    pub brain: BrainSpec,
    pub system_prompt: String,
    /// 末尾が予定の prompt。
    pub history: Vec<CompanionMessage>,
}

/// 頭脳の生の返事。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnReply {
    pub brain: Option<String>,
    pub text: String,
}

/// 止められるまで回す。
pub async fn run(data_dir: PathBuf, state_dir: PathBuf) {
    loop {
        run_due(&data_dir, |turn| execute(turn, &state_dir)).await;
        tokio::time::sleep(TICK).await;
    }
}

/// 期日が来た予定を、1 件ずつ、それぞれ高々 1 回走らせる。
pub async fn run_due<F, Fut>(data_dir: &Path, run_turn: F)
where
    F: Fn(ScheduledTurn) -> Fut,
    Fut: Future<Output = std::result::Result<TurnReply, String>>,
{
    let companions = match list_companions(data_dir) {
        Ok(list) => list,
        Err(e) => {
            tracing::debug!("bokka-schedule: 一覧を読めません: {e}");
            return;
        }
    };
    for id in companions
        .into_iter()
        .filter(|c| c.meta.as_ref().is_ok_and(|m| !m.schedules.is_empty()))
        .map(|c| c.id)
    {
        let mut tried = BTreeSet::new();
        loop {
            let claim = match claim_next(data_dir, &id, &mut tried, &Local::now()) {
                Ok(Some(claim)) => claim,
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(id, "bokka-schedule: 予定を確かめられません: {e}");
                    break;
                }
            };
            let outcome = run_claim(data_dir, &claim, &run_turn).await;
            if let Err(e) = &outcome {
                tracing::info!(
                    id,
                    schedule = claim.schedule.id,
                    "bokka-schedule: 失敗: {e}"
                );
            }
            if let Err(e) = finish_run(data_dir, &claim, outcome, &Local::now()) {
                tracing::warn!(id, "bokka-schedule: 結果を記録できません: {e}");
            }
        }
    }
}

async fn run_claim<F, Fut>(
    data_dir: &Path,
    claim: &Claim,
    run_turn: &F,
) -> std::result::Result<ScheduledExchange, String>
where
    F: Fn(ScheduledTurn) -> Fut,
    Fut: Future<Output = std::result::Result<TurnReply, String>>,
{
    let started_at = Local::now();
    let (turn, read) = prepare(data_dir, claim, &started_at).map_err(|e| e.to_string())?;
    // 上限を数えた時と違う相手には送らない。
    if turn.brain != claim.brain {
        return Err("実行の直前に頭脳が切り替わったため、見送りました".to_string());
    }
    let hides_think = matches!(turn.brain, BrainSpec::Local { .. });
    let reply = tokio::time::timeout(RUN_TIMEOUT, run_turn(turn))
        .await
        .map_err(|_| format!("{} 分以内に終わりませんでした", RUN_TIMEOUT.as_secs() / 60))??;
    let (content, proposals) = finalize_reply(&visible_reply(hides_think, &reply.text), &read)?;
    let now = Local::now();
    Ok(ScheduledExchange {
        schedule_id: claim.schedule.id.clone(),
        prompt: claim.schedule.prompt.clone(),
        reply: content,
        proposals,
        brain: reply.brain,
        now_ms: millis(now.timestamp_millis()),
        elapsed_ms: millis((now - started_at).num_milliseconds()),
    })
}

fn millis(ms: i64) -> u64 {
    u64::try_from(ms).unwrap_or(0)
}

/// 役割・記憶・会話をディスクから読んで 1 ターンに組む。
fn prepare(
    data_dir: &Path,
    claim: &Claim,
    now: &DateTime<Local>,
) -> Result<(ScheduledTurn, ReadRevisions)> {
    let id = claim.companion_id.as_str();
    let saved = load_companion(data_dir, id)?;
    let mut history = load_chat(data_dir, id)?.messages;
    history.push(CompanionMessage {
        id: 0,
        role: CompanionRole::User,
        content: claim.schedule.prompt.clone(),
        created_at_ms: 0,
        brain: None,
        elapsed_ms: None,
        error: None,
        proposals: Vec::new(),
        schedule: Some(claim.schedule.id.clone()),
    });
    let read = ReadRevisions::of(&saved.meta.brain, &saved);
    let system_prompt = format!(
        "{}\n\n# 今回の呼び出し\n今は {}。最後の発言は、相手が前もって登録した予定（{}）による自動の呼びかけです。\
相手は画面の前に居ないかもしれないので、聞き返さずに答えてください。",
        build_companion_system_prompt(&saved.meta, &saved.context.text, &saved.memory.text),
        now.format("%Y-%m-%d %H:%M"),
        claim.schedule.spec.label(),
    );
    Ok((
        ScheduledTurn {
            brain: saved.meta.brain,
            system_prompt,
            history,
        },
        read,
    ))
}

async fn execute(turn: ScheduledTurn, state_dir: &Path) -> std::result::Result<TurnReply, String> {
    if matches!(turn.brain, BrainSpec::Local { .. }) {
        wait_for_resident(state_dir).await;
    }
    let (tx, rx) = async_channel::unbounded();
    run_companion_turn(&turn.brain, &turn.system_prompt, &turn.history, tx).await;
    collect(&rx)
}

/// 起動直後やアイドル中は、supervisor がモデルを載せ終わるのを待つ。
/// 待っても駄目なら、理由は推論の失敗として記録される。
async fn wait_for_resident(state_dir: &Path) {
    let wait = async {
        loop {
            // 前の daemon が残した状態は当てにしない。
            let state = read_status(state_dir)
                .filter(|s| s.supervisor_pid == Some(std::process::id()))
                .map(|s| s.state);
            match state {
                Some(
                    ResidentState::Ready | ResidentState::Unavailable | ResidentState::Disabled,
                ) => return,
                // 使いたいことを伝えると、次の見回りで起き直す。
                Some(ResidentState::Idle) => touch(),
                _ => {}
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    let _ = tokio::time::timeout(RESIDENT_WAIT, wait).await;
}

fn collect(rx: &async_channel::Receiver<StreamEvent>) -> std::result::Result<TurnReply, String> {
    let (mut brain, mut text) = (None, String::new());
    while let Ok(ev) = rx.try_recv() {
        match ev {
            StreamEvent::Model(m) => brain = Some(m),
            StreamEvent::Delta(d) if text.len() < MAX_RESPONSE_BYTES => text.push_str(&d),
            StreamEvent::Delta(_) => {}
            StreamEvent::Finished { model, error, .. } => {
                return match error {
                    Some(e) => Err(e),
                    None => Ok(TurnReply {
                        brain: model.or(brain),
                        text,
                    }),
                };
            }
        }
    }
    Err("返事が途中で途切れました".to_string())
}

#[cfg(test)]
mod tests;
