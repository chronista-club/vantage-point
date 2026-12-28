//! 会話 1 ターンの組み立て・実行・確定。GUI の会話と daemon のスケジューラが同じ規則を使う。

use std::sync::atomic::AtomicBool;
use std::time::Instant;

use super::{
    BrainSpec, Companion, CompanionDoc, CompanionDocKind, CompanionMessage, CompanionRole,
    FrontierEngine, ProposalRecord, ProposalStatus, fits_in_prompt, parse_proposals,
};
use crate::chat::{
    BokkaChatRole, EMPTY_RESPONSE_MSG, MAX_HISTORY_CHARS, PromptEntry, StreamEvent,
    build_chat_body, select_prompt_turns, stream_local_chat, strip_think_blocks,
};
use crate::frontier::run_frontier_turn;

pub const PROPOSAL_ONLY_TEXT: &str = "（提案だけが届きました）";
const UNLOADED_MODEL_HINT: &str =
    "対象モデルを読み込むか、ヘッダーでモデルを「自動」に戻してください。";

/// 過去の会話を prompt に載せる上限（文字、最新の発言は含まない）。
#[must_use]
pub const fn history_limit(brain: &BrainSpec) -> usize {
    match brain {
        BrainSpec::Local { .. } => MAX_HISTORY_CHARS,
        BrainSpec::Frontier { .. } => 60_000,
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// prompt に載せる発言を選ぶ。最新の発言はそのまま、過去の発言は 1 つを上限の 1/4 までに縮める。
/// こうすると、長文を貼った後でも直近の往復は必ず残る。
#[must_use]
pub fn prompt_turns(
    brain: &BrainSpec,
    history: &[CompanionMessage],
) -> Vec<(BokkaChatRole, String)> {
    let limit = history_limit(brain);
    let latest = history.len().saturating_sub(1);
    let texts: Vec<String> = history
        .iter()
        .enumerate()
        .map(|(i, m)| {
            if i == latest {
                m.content.clone()
            } else {
                truncate_chars(&m.content, limit / 4)
            }
        })
        .collect();
    let latest_chars = texts.last().map_or(0, |t| t.chars().count());
    let entries = history.iter().zip(&texts).map(|(m, text)| PromptEntry {
        role: match m.role {
            CompanionRole::User => BokkaChatRole::User,
            CompanionRole::Assistant => BokkaChatRole::Assistant,
        },
        content: text,
        failed: m.error.is_some(),
    });
    select_prompt_turns(entries, limit + latest_chars)
        .into_iter()
        .map(|(role, text)| (role, text.to_string()))
        .collect()
}

/// 1 ターン実行して `tx` へ流す。future を drop すると HTTP / CLI ごと止まる。
pub async fn run_companion_turn(
    brain: &BrainSpec,
    system_prompt: &str,
    history: &[CompanionMessage],
    tx: async_channel::Sender<StreamEvent>,
) {
    let started = Instant::now();
    let owned = prompt_turns(brain, history);
    let turns: Vec<(BokkaChatRole, &str)> = owned.iter().map(|(r, t)| (*r, t.as_str())).collect();
    let (model, error) = match brain {
        BrainSpec::Local { model } => {
            // 中止は future の drop で行うので、この旗は倒れない。
            let cancel = AtomicBool::new(false);
            let build = |m: &str| build_chat_body(m, system_prompt, &turns);
            match stream_local_chat(&cancel, model.as_deref(), UNLOADED_MODEL_HINT, build, &tx)
                .await
            {
                Ok(m) => (Some(m), None),
                Err((m, e)) => (m, Some(e)),
            }
        }
        BrainSpec::Frontier { engine, model } => {
            let label = frontier_label(*engine, model.as_deref());
            let _ = tx.send(StreamEvent::Model(label.clone())).await;
            let reply = run_frontier_turn(*engine, model.as_deref(), system_prompt, &turns).await;
            let error = match reply {
                Ok(text) => {
                    let _ = tx.send(StreamEvent::Delta(text)).await;
                    None
                }
                Err(e) => Some(e),
            };
            (Some(label), error)
        }
    };
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let _ = tx
        .send(StreamEvent::Finished {
            model,
            elapsed_ms,
            error,
        })
        .await;
}

fn frontier_label(engine: FrontierEngine, model: Option<&str>) -> String {
    model.map_or_else(
        || engine.label().to_string(),
        |m| format!("{} · {m}", engine.label()),
    )
}

/// 返事を書く時に全文を読ませた 2 枚の revision（省略した時は `None`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReadRevisions {
    pub context: Option<String>,
    pub memory: Option<String>,
}

impl ReadRevisions {
    #[must_use]
    pub fn of(brain: &BrainSpec, saved: &Companion) -> Self {
        let read =
            |doc: &CompanionDoc| fits_in_prompt(brain, &doc.text).then(|| doc.revision.clone());
        Self {
            context: read(&saved.context),
            memory: read(&saved.memory),
        }
    }
}

/// 生の出力から人に見せる返事を取り出す。
/// ローカルモデルは `<think>` を本文に混ぜる。フロンティアの返事にある `<think>` は本文そのもの。
#[must_use]
pub fn visible_reply(hides_think: bool, raw: &str) -> String {
    if hides_think {
        strip_think_blocks(raw)
    } else {
        raw.to_string()
    }
}

/// 最後まで届いた返事を `(本文, 提案カード)` に分ける。提案は保留で、ファイルには触らない。
/// 本文も提案も無ければエラー文を返す。
pub fn finalize_reply(
    text: &str,
    read: &ReadRevisions,
) -> Result<(String, Vec<ProposalRecord>), String> {
    let (clean, found) = parse_proposals(text);
    let proposals: Vec<ProposalRecord> = found
        .into_iter()
        .map(|proposal| ProposalRecord {
            base_revision: match proposal.target {
                CompanionDocKind::Context => read.context.clone(),
                CompanionDocKind::Memory => read.memory.clone(),
            },
            status: ProposalStatus::Pending,
            proposal,
        })
        .collect();
    if !clean.trim().is_empty() {
        Ok((clean, proposals))
    } else if proposals.is_empty() {
        Err(EMPTY_RESPONSE_MSG.to_string())
    } else {
        Ok((PROPOSAL_ONLY_TEXT.to_string(), proposals))
    }
}
