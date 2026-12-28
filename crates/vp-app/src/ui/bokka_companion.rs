//! 育つ常駐 Bokka（companion）の画面 — 名前だけで生やし、対話しながら役割と記憶を育てる。
//!
//! - 正本は [`vp_bokka::companions`]（ディスク上の `CONTEXT.md` / `MEMORY.md`）。ここは会話と編集の状態だけを持つ。
//! - 送信のたびにディスクから読み直して system prompt を組む。頭脳を替えても同じ役割と記憶で話す。
//! - `CONTEXT.md` / `MEMORY.md` を書くのは「保存」と、提案カードの「反映する」だけ。
//! - 予定を走らせるのは daemon（[`vp_bokka::scheduler`]）。ここは `bokka.kdl` と記録を読み書きするだけで、
//!   daemon が会話に足した返事は、下書きや応答中の発言に触らず末尾へ取り込む。
//! - 判断は GPUI 非依存の [`CompanionCore`] / [`DocState`] に置き、描画と分ける。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Local, NaiveDateTime, NaiveTime, TimeZone};
use creo_ui_gpui::{
    CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName, CreoIconSize, CreoInput,
    CreoListGap, CreoPill, CreoPillSize, CreoPillVariant, CreoScrollList, CreoSurface, CreoSwitch,
    CreoSwitchSize, CreoTextarea, CreoTheme, PresenceState, SurfaceElevation, SurfacePadding,
    TextareaSubmitMode, logical_px, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, div,
    prelude::FluentBuilder,
};
use vp_bokka::BokkaError;
use vp_bokka::chat::{MAX_RESPONSE_BYTES, STOPPED_RESPONSE_MSG, StreamEvent, now_epoch_ms};
use vp_bokka::companions::turn::{
    ReadRevisions, finalize_reply, run_companion_turn, visible_reply,
};
use vp_bokka::companions::{
    BrainSpec, CHAT_FILE, Companion, CompanionChat, CompanionDoc, CompanionDocKind, CompanionEntry,
    CompanionMessage, CompanionMeta, CompanionRole, FrontierEngine, ProposalMode, ProposalRecord,
    ProposalStatus, apply_proposal, build_companion_system_prompt, companions_root,
    create_companion_avoiding, delete_companion, list_companions, load_chat, load_companion,
    load_doc, save_chat, save_doc, set_brain, visible_streaming_text,
};
use vp_bokka::frontier::detect_engines;
use vp_bokka::schedule::{
    FRONTIER_DAILY_LIMIT, RunStatus, Schedule, ScheduleSpec, ScheduleState, add_schedule,
    clear_unread, compute_next_run, delete_schedule, read_schedule_state, request_run,
    set_schedule_enabled,
};

use super::VpShell;
use super::bokka_chat::{INTERRUPTED_ON_RESTART_MSG, format_elapsed_ms};
use super::world_center::WorldSelection;
use super::world_panel::{BOKKA_NODE_LABEL, ensure_bokka_overview_fresh};

pub(crate) const ADD_COMPANION_LABEL: &str = "+ Bokka";
/// daemon が書いた返事や記録を見に行く間隔（World を開いている間だけ）。
const POLL_INTERVAL: Duration = Duration::from_secs(3);
const SCHEDULES_OFF_NOTICE: &str = "外部へ送る頭脳に切り替えたため、予定をすべて OFF にしました。続ける予定は Schedules で ON にしてください";
const DIRTY_PROPOSAL_NOTICE: &str =
    "に未保存の編集があります。保存するか元に戻してから反映してください";

// ── 純粋状態: 文書 ──────────────────────────────────────────────────────────────────────────

/// 1 枚の Markdown の「ディスク上の版」と「編集中の版」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DocState {
    disk: CompanionDoc,
    draft: String,
    /// 編集中に外部で変わったディスク上の版。人が選ぶまで保留する。
    conflict: Option<CompanionDoc>,
    /// draft をプログラムが差し替え、editor がまだ追いついていない。
    editor_stale: bool,
}

/// `CreoTextarea` は改行を LF に揃える。同じ形で比べないと、CRLF のファイルが開いただけで
/// 「未保存」になる。
fn editor_text(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

impl DocState {
    pub(crate) fn new(disk: CompanionDoc) -> Self {
        Self {
            draft: editor_text(&disk.text),
            disk,
            conflict: None,
            editor_stale: true,
        }
    }

    pub(crate) fn is_dirty(&self) -> bool {
        self.draft != editor_text(&self.disk.text)
    }

    /// editor の変更を取り込む。変わった時だけ `true`。
    pub(crate) fn edit(&mut self, text: &str) -> bool {
        // 差し替えが editor に届く前の通知は古い内容なので、編集として扱わない。
        if self.editor_stale || self.draft == text {
            return false;
        }
        self.draft = text.to_string();
        true
    }

    fn adopt(&mut self, disk: CompanionDoc) {
        let text = editor_text(&disk.text);
        if self.draft != text {
            self.draft = text;
            self.editor_stale = true;
        }
        self.disk = disk;
        self.conflict = None;
    }

    /// ディスクを読み直した結果を反映する。未保存の編集は消さず、食い違いとして残す。
    pub(crate) fn observe_disk(&mut self, latest: CompanionDoc) {
        if latest.revision == self.disk.revision {
            self.conflict = None;
        } else if !self.is_dirty() || editor_text(&latest.text) == self.draft {
            self.adopt(latest);
        } else {
            self.conflict = Some(latest);
        }
    }

    /// 編集を捨ててディスクの版に戻す。
    pub(crate) fn revert(&mut self) {
        let disk = self.conflict.take().unwrap_or_else(|| self.disk.clone());
        self.adopt(disk);
    }

    /// 食い違いを承知で自分の編集を残す（次の保存で上書きする）。
    pub(crate) fn keep_mine(&mut self) {
        if let Some(latest) = self.conflict.take() {
            self.disk = latest;
        }
    }
}

// ── 純粋状態: 会話 ──────────────────────────────────────────────────────────────────────────

#[derive(Debug)]
struct ActiveTurn {
    generation: u64,
    assistant_id: u64,
    raw: String,
    hides_think: bool,
    started_at_ms: u64,
    read: ReadRevisions,
}

impl ActiveTurn {
    fn reply(&self) -> String {
        visible_reply(self.hides_think, &self.raw)
    }
}

/// 1 ターンの実行に要るもの一式。
#[derive(Debug, Clone)]
pub(crate) struct CompanionTicket {
    generation: u64,
    brain: BrainSpec,
    system_prompt: String,
    history: Vec<CompanionMessage>,
}

/// GPUI 非依存の companion 1 体分の状態。
#[derive(Debug)]
pub(crate) struct CompanionCore {
    pub(crate) meta: CompanionMeta,
    context: DocState,
    memory: DocState,
    chat: CompanionChat,
    active: Option<ActiveTurn>,
    next_generation: u64,
}

impl CompanionCore {
    pub(crate) fn new(companion: Companion, mut chat: CompanionChat) -> Self {
        for m in &mut chat.messages {
            if m.role == CompanionRole::Assistant && m.elapsed_ms.is_none() && m.error.is_none() {
                m.error = Some(INTERRUPTED_ON_RESTART_MSG.to_string());
            }
        }
        Self {
            meta: companion.meta,
            context: DocState::new(companion.context),
            memory: DocState::new(companion.memory),
            chat,
            active: None,
            next_generation: 1,
        }
    }

    pub(crate) fn doc(&self, kind: CompanionDocKind) -> &DocState {
        match kind {
            CompanionDocKind::Context => &self.context,
            CompanionDocKind::Memory => &self.memory,
        }
    }

    pub(crate) fn doc_mut(&mut self, kind: CompanionDocKind) -> &mut DocState {
        match kind {
            CompanionDocKind::Context => &mut self.context,
            CompanionDocKind::Memory => &mut self.memory,
        }
    }

    pub(crate) fn has_unsaved(&self) -> bool {
        self.context.is_dirty() || self.memory.is_dirty()
    }

    pub(crate) fn is_generating(&self) -> bool {
        self.active.is_some()
    }

    /// ディスクの最新を取り込む。
    pub(crate) fn observe_disk(&mut self, latest: Companion) {
        self.meta = latest.meta;
        self.context.observe_disk(latest.context);
        self.memory.observe_disk(latest.memory);
    }

    /// 予定が書いた返事を会話の末尾に足す。応答中の発言・下書き・提案の状態には触らない。
    pub(crate) fn absorb_scheduled(&mut self, disk: &CompanionChat) -> bool {
        self.chat.absorb_scheduled(disk)
    }

    /// 発言を足して新しい返事を始める。prompt には保存済みの版だけを使う。
    pub(crate) fn begin_turn(
        &mut self,
        prompt: &str,
        saved: &Companion,
        now_ms: u64,
    ) -> Option<CompanionTicket> {
        let prompt = prompt.trim();
        if prompt.is_empty() || self.is_generating() || !self.meta.enabled {
            return None;
        }
        let user_id = self.chat.next_message_id();
        let message = |id, role, content: &str| CompanionMessage {
            id,
            role,
            content: content.to_string(),
            created_at_ms: now_ms,
            brain: None,
            elapsed_ms: None,
            error: None,
            proposals: Vec::new(),
            schedule: None,
        };
        self.chat
            .messages
            .push(message(user_id, CompanionRole::User, prompt));
        let history = self.chat.messages.clone();
        self.chat
            .messages
            .push(message(user_id + 1, CompanionRole::Assistant, ""));

        let generation = self.next_generation;
        self.next_generation += 1;
        self.active = Some(ActiveTurn {
            generation,
            assistant_id: user_id + 1,
            raw: String::new(),
            hides_think: matches!(self.meta.brain, BrainSpec::Local { .. }),
            started_at_ms: now_ms,
            read: ReadRevisions::of(&self.meta.brain, saved),
        });
        Some(CompanionTicket {
            generation,
            brain: self.meta.brain.clone(),
            system_prompt: build_companion_system_prompt(
                &self.meta,
                &saved.context.text,
                &saved.memory.text,
            ),
            history,
        })
    }

    fn active_message(&mut self, generation: u64) -> Option<&mut CompanionMessage> {
        let id = self
            .active
            .as_ref()
            .filter(|a| a.generation == generation)?
            .assistant_id;
        self.chat.messages.iter_mut().find(|m| m.id == id)
    }

    pub(crate) fn set_brain_label(&mut self, generation: u64, label: String) {
        if let Some(m) = self.active_message(generation) {
            m.brain = Some(label);
        }
    }

    pub(crate) fn push_delta(&mut self, generation: u64, delta: &str) -> bool {
        let Some(active) = self
            .active
            .as_mut()
            .filter(|a| a.generation == generation && a.raw.len() < MAX_RESPONSE_BYTES)
        else {
            return false;
        };
        active.raw.push_str(delta);
        let visible = visible_streaming_text(&active.reply());
        if let Some(m) = self.active_message(generation) {
            m.content = visible;
        }
        true
    }

    /// 返事を確定する。提案を拾うのは、最後まで届いた返事からだけ。
    pub(crate) fn finish_turn(
        &mut self,
        generation: u64,
        error: Option<String>,
        now_ms: u64,
    ) -> bool {
        if self
            .active
            .as_ref()
            .is_none_or(|a| a.generation != generation)
        {
            return false;
        }
        let Some(active) = self.active.take() else {
            return false;
        };
        let text = active.reply();
        // 途中で終わった返事は、書きかけや閉じた提案ブロックも含めて届いたまま残す。
        let (content, proposals, error) = match error {
            Some(e) => (text, Vec::new(), Some(e)),
            None => match finalize_reply(&text, &active.read) {
                Ok((content, proposals)) => (content, proposals, None),
                Err(e) => (text, Vec::new(), Some(e)),
            },
        };
        if let Some(m) = self
            .chat
            .messages
            .iter_mut()
            .find(|m| m.id == active.assistant_id)
        {
            m.content = content;
            m.proposals = proposals;
            m.error = error;
            m.elapsed_ms = Some(now_ms.saturating_sub(active.started_at_ms));
        }
        true
    }

    pub(crate) fn cancel_turn(&mut self, now_ms: u64) -> bool {
        let Some(generation) = self.active.as_ref().map(|a| a.generation) else {
            return false;
        };
        self.finish_turn(generation, Some(STOPPED_RESPONSE_MSG.to_string()), now_ms)
    }

    fn pending_proposal(&mut self, message_id: u64, index: usize) -> Option<&mut ProposalRecord> {
        self.chat
            .messages
            .iter_mut()
            .find(|m| m.id == message_id)?
            .proposals
            .get_mut(index)
            .filter(|r| r.status == ProposalStatus::Pending)
    }

    pub(crate) fn dismiss_proposal(&mut self, message_id: u64, index: usize) -> bool {
        self.pending_proposal(message_id, index)
            .map(|r| r.status = ProposalStatus::Dismissed)
            .is_some()
    }

    fn set_proposal_status(&mut self, message_id: u64, index: usize, status: ProposalStatus) {
        if let Some(r) = self
            .chat
            .messages
            .iter_mut()
            .find(|m| m.id == message_id)
            .and_then(|m| m.proposals.get_mut(index))
        {
            r.status = status;
        }
    }

    /// 提案をファイルへ反映する。失敗した時は提案を保留のまま残す。
    ///
    /// 「反映済み」を先に `save_chat` で確定してから書く。逆の順だと、記録に失敗したまま
    /// 再起動した時に提案が復活し、同じ内容を二重に追記できてしまう。
    pub(crate) fn accept_proposal(
        &mut self,
        data_dir: &Path,
        message_id: u64,
        index: usize,
        mut save_chat: impl FnMut(&CompanionChat) -> Result<(), String>,
    ) -> Result<(), String> {
        let Some(record) = self.pending_proposal(message_id, index).cloned() else {
            return Ok(());
        };
        let kind = record.proposal.target;
        if self.doc(kind).is_dirty() {
            return Err(format!("{} {DIRTY_PROPOSAL_NOTICE}", kind.file_name()));
        }
        self.set_proposal_status(message_id, index, ProposalStatus::Applied);
        if let Err(e) = save_chat(&self.chat) {
            self.set_proposal_status(message_id, index, ProposalStatus::Pending);
            return Err(format!(
                "反映の記録を保存できないため、反映しませんでした: {e}"
            ));
        }
        let applied = apply_proposal(
            data_dir,
            &self.meta.id,
            &record.proposal,
            record.base_revision.as_deref(),
        );
        if applied.is_err() {
            self.set_proposal_status(message_id, index, ProposalStatus::Pending);
            // ここで落ちると「反映済み」のまま残るが、内容はカードに残る。
            let _ = save_chat(&self.chat);
        }
        let doc = applied.map_err(|e| match e {
            BokkaError::CompanionConflict { file } => format!(
                "{file} がこの提案の後に変わったため、全文の置き換えはできません。もう一度提案してもらってください"
            ),
            BokkaError::CompanionPartialRead { file } => format!(
                "{file} が長く、Bokka は全文を読めていません。全文の置き換えはできないので、手で整えてください"
            ),
            e => e.to_string(),
        })?;
        self.doc_mut(kind).adopt(doc);
        Ok(())
    }

    /// 編集中の版を保存する。外部で変わっていたら書かずに食い違いとして残す。
    pub(crate) fn save_draft(
        &mut self,
        data_dir: &Path,
        kind: CompanionDocKind,
    ) -> Result<(), String> {
        let id = self.meta.id.clone();
        let doc = self.doc_mut(kind);
        match save_doc(data_dir, &id, kind, &doc.draft, Some(&doc.disk.revision)) {
            Ok(saved) => {
                doc.adopt(saved);
                Ok(())
            }
            Err(BokkaError::CompanionConflict { .. }) => {
                doc.observe_disk(load_doc(data_dir, &id, kind).map_err(|e| e.to_string())?);
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        }
    }

    /// 頭脳を切り替える。会話・役割・記憶には触らない。
    pub(crate) fn switch_brain(&mut self, data_dir: &Path, brain: BrainSpec) -> Result<(), String> {
        if self.is_generating() {
            return Err("返事が終わってから切り替えてください".to_string());
        }
        self.meta = set_brain(data_dir, &self.meta.id, brain).map_err(|e| e.to_string())?;
        Ok(())
    }
}

// ── 予定（純粋） ────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScheduleKind {
    Daily,
    Every,
    Once,
}

impl ScheduleKind {
    const ALL: [Self; 3] = [Self::Daily, Self::Every, Self::Once];

    const fn label(self) -> &'static str {
        match self {
            Self::Daily => "毎日",
            Self::Every => "N 分おき",
            Self::Once => "1 回だけ",
        }
    }

    /// 入力欄の文字を予定に直す。全角の数字や `8:00` も受ける。
    fn parse(self, raw: &str) -> Result<ScheduleSpec, String> {
        let text: String = raw
            .trim()
            .chars()
            .map(|c| match c {
                '０'..='９' => char::from_digit(c as u32 - '０' as u32, 10).unwrap_or(c),
                '：' => ':',
                '\u{3000}' | 'T' => ' ',
                '/' | '／' | '－' => '-',
                c => c,
            })
            .collect();
        match self {
            Self::Daily => NaiveTime::parse_from_str(&text, "%H:%M")
                .map(|at| ScheduleSpec::Daily { at })
                .map_err(|_| "時刻は 08:00 のように書いてください".to_string()),
            Self::Every => text
                .trim_end_matches('分')
                .trim()
                .parse()
                .map(|minutes| ScheduleSpec::Every { minutes })
                .map_err(|_| "間隔は 30 のように分で書いてください".to_string()),
            Self::Once => NaiveDateTime::parse_from_str(&text, "%Y-%m-%d %H:%M")
                .map(|at| ScheduleSpec::Once { at })
                .map_err(|_| "日時は 2027-01-01 08:00 のように書いてください".to_string()),
        }
    }
}

/// 無人で外へ送ることの注意。ローカルの頭脳なら `None`。
fn schedule_warning(brain: &BrainSpec) -> Option<String> {
    let BrainSpec::Frontier { engine, .. } = brain else {
        return None;
    };
    Some(format!(
        "ON にすると、実行のたびに会話と CONTEXT.md / MEMORY.md が {} に送られ、利用枠や料金を使います（1 日 {FRONTIER_DAILY_LIMIT} 回まで）",
        engine.label()
    ))
}

/// `Schedules` タブの 1 件。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ScheduleRow {
    /// 次回、または今の様子。
    status: String,
    last: Option<String>,
    error: Option<String>,
    /// 実行中・順番待ち（「今すぐ実行」を重ねて押せなくする）。
    busy: bool,
}

fn schedule_row<Tz: TimeZone>(
    s: &Schedule,
    state: Option<&ScheduleState>,
    paused: bool,
    now: &DateTime<Tz>,
) -> ScheduleRow
where
    Tz::Offset: std::fmt::Display,
{
    let show = |t: DateTime<chrono::Utc>| {
        t.with_timezone(&now.timezone())
            .format("%Y-%m-%d %H:%M")
            .to_string()
    };
    let run = state.and_then(|st| st.runs.get(&s.id));
    let running = run.is_some_and(|r| r.last_status == Some(RunStatus::Running));
    let queued = run.is_some_and(|r| r.run_requested);
    let status = if running {
        "実行中…".to_string()
    } else if queued {
        "順番待ち（daemon がまもなく実行します）".to_string()
    } else if paused {
        "休止中".to_string()
    } else if !s.enabled {
        "OFF".to_string()
    } else {
        run.and_then(|r| r.next_run_at)
            .or_else(|| compute_next_run(s, now, run.and_then(|r| r.last_run_at)))
            .map_or_else(|| "OFF".to_string(), |t| format!("次回 {}", show(t)))
    };
    let last = run.and_then(|r| {
        let result = match r.last_status? {
            RunStatus::Running => return None,
            RunStatus::Ok => "成功",
            RunStatus::Error => "失敗",
        };
        let today = state.is_some_and(|st| st.day == Some(now.date_naive()));
        let count = if today { r.run_count_today } else { 0 };
        Some(format!(
            "前回 {} {result} · 今日 {count} 回",
            show(r.last_run_at?)
        ))
    });
    ScheduleRow {
        status,
        last,
        error: run.and_then(|r| r.last_error.clone()),
        busy: running || queued,
    }
}

// ── ディスクの読み直し ──────────────────────────────────────────────────────────────────────

/// `chat.json` が変わったかを見る目印。
type ChatStamp = (SystemTime, u64);

fn chat_stamp(data_dir: &Path, id: &str) -> Option<ChatStamp> {
    let path = companions_root(data_dir).join(id).join(CHAT_FILE);
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// 定期的な読み直しの結果。読むのは main thread の外で行う。
struct DiskSnapshot {
    /// 読み始めた時の [`BokkaCompanionsState::epoch`]。
    epoch: u64,
    entries: Vec<CompanionEntry>,
    states: HashMap<String, ScheduleState>,
    /// 前回から変わっていた会話。
    chats: Vec<(String, Option<ChatStamp>, CompanionChat)>,
}

impl DiskSnapshot {
    /// 読んでいる間に画面の操作が入っていたら、会話も含めて丸ごと捨てる。Bokka を消して同じ ID で
    /// 作り直していると、前の Bokka の会話が混ざるため。次の読み直しで拾い直す。
    fn if_current(self, epoch: u64) -> Option<Self> {
        (self.epoch == epoch).then_some(self)
    }
}

fn read_states(data_dir: &Path, entries: &[CompanionEntry]) -> HashMap<String, ScheduleState> {
    entries
        .iter()
        .filter_map(|e| Some((e.id.clone(), read_schedule_state(data_dir, &e.id).ok()?)))
        .collect()
}

fn read_snapshot(
    epoch: u64,
    data_dir: &Path,
    open: &[(String, Option<ChatStamp>)],
) -> vp_bokka::Result<DiskSnapshot> {
    let entries = list_companions(data_dir)?;
    // 記録 → 会話の順に読む。未読の印が見えたなら、その返事は会話にも入っている。
    let states = read_states(data_dir, &entries);
    let chats = open
        .iter()
        .filter_map(|(id, seen)| {
            // 目印を先に取る。読んだ後に書かれた分は、次の回で拾う。
            let stamp = chat_stamp(data_dir, id);
            if stamp.is_none() || stamp == *seen {
                return None;
            }
            Some((id.clone(), stamp, load_chat(data_dir, id).ok()?))
        })
        .collect();
    Ok(DiskSnapshot {
        epoch,
        entries,
        states,
        chats,
    })
}

// ── GPUI 状態 ───────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompanionTab {
    Context,
    Memory,
    Schedules,
    Mixins,
}

impl CompanionTab {
    const ALL: [Self; 4] = [Self::Context, Self::Memory, Self::Schedules, Self::Mixins];

    const fn label(self) -> &'static str {
        match self {
            Self::Context => "CONTEXT.md",
            Self::Memory => "MEMORY.md",
            Self::Schedules => "Schedules",
            Self::Mixins => "Mixins",
        }
    }

    const fn doc(self) -> Option<CompanionDocKind> {
        match self {
            Self::Context => Some(CompanionDocKind::Context),
            Self::Memory => Some(CompanionDocKind::Memory),
            Self::Schedules | Self::Mixins => None,
        }
    }
}

struct ScheduleForm {
    kind: ScheduleKind,
    time: Entity<CreoInput>,
    minutes: Entity<CreoInput>,
    date_time: Entity<CreoInput>,
    prompt: Entity<CreoTextarea>,
    error: Option<String>,
    confirm_delete: Option<String>,
}

impl ScheduleForm {
    fn new(cx: &mut Context<VpShell>) -> Self {
        let mut input = |placeholder: &'static str| cx.new(|cx| CreoInput::new(placeholder, cx));
        Self {
            kind: ScheduleKind::Daily,
            time: input("時刻（例: 08:00）"),
            minutes: input("間隔（分、例: 30）"),
            date_time: input("日時（例: 2027-01-01 08:00）"),
            prompt: cx.new(|cx| {
                CreoTextarea::new(
                    "その時に話しかける内容（例: 今日の予定を一緒に整理して）",
                    cx,
                )
                .with_submit_mode(TextareaSubmitMode::NewlineOnEnter)
                .with_rows(2, Some(6))
            }),
            error: None,
            confirm_delete: None,
        }
    }

    const fn when(&self) -> &Entity<CreoInput> {
        match self.kind {
            ScheduleKind::Daily => &self.time,
            ScheduleKind::Every => &self.minutes,
            ScheduleKind::Once => &self.date_time,
        }
    }
}

struct CompanionView {
    core: CompanionCore,
    input: Entity<CreoTextarea>,
    context_editor: Entity<CreoTextarea>,
    memory_editor: Entity<CreoTextarea>,
    scroll: ScrollHandle,
    scroll_pending: bool,
    tab: CompanionTab,
    notice: Option<String>,
    abort: Option<tokio::task::AbortHandle>,
    persist_rev: u64,
    /// 最後に書いた世代。`u64::MAX` は「削除済み。もう書くな」。
    persisted: Arc<Mutex<u64>>,
    schedule_form: ScheduleForm,
    /// 最後に取り込んだ `chat.json`。
    chat_seen: Option<ChatStamp>,
}

impl CompanionView {
    fn editor(&self, kind: CompanionDocKind) -> &Entity<CreoTextarea> {
        match kind {
            CompanionDocKind::Context => &self.context_editor,
            CompanionDocKind::Memory => &self.memory_editor,
        }
    }

    fn abort_turn(&mut self) {
        if let Some(handle) = self.abort.take() {
            handle.abort();
        }
    }
}

impl Drop for CompanionView {
    fn drop(&mut self) {
        self.abort_turn();
    }
}

struct CreateForm {
    open: bool,
    name: Entity<CreoInput>,
    first_words: Entity<CreoTextarea>,
    brain: BrainSpec,
    error: Option<String>,
}

pub(crate) struct BokkaCompanionsState {
    data_dir: PathBuf,
    entries: Vec<CompanionEntry>,
    states: HashMap<String, ScheduleState>,
    /// 画面の操作で書くたびに進める。それより前に読み始めた一覧は古いので使わない。
    epoch: u64,
    list_error: Option<String>,
    engines: Vec<FrontierEngine>,
    /// 一度開いた companion。編集中の下書きは、別の画面へ移っても残る。
    views: HashMap<String, CompanionView>,
    open_errors: HashMap<String, String>,
    confirm_delete: Option<String>,
    form: CreateForm,
}

impl BokkaCompanionsState {
    pub(crate) fn new(cx: &mut Context<VpShell>) -> Self {
        let weak = cx.weak_entity();
        let name = cx.new(|cx| {
            CreoInput::new("名前（例: ミナ）", cx).on_submit(move |_, window, cx| {
                let weak = weak.clone();
                window.defer(cx, move |window, cx| {
                    let _ = weak.update(cx, |shell, cx| {
                        shell.submit_companion_form(window, cx);
                    });
                });
            })
        });
        let first_words = cx.new(|cx| {
            CreoTextarea::new("最初のひとこと（省略できます）", cx)
                .with_submit_mode(TextareaSubmitMode::NewlineOnEnter)
                .with_rows(2, Some(4))
        });
        let mut state = Self {
            data_dir: vp_paths::vp_data_dir(),
            entries: Vec::new(),
            states: HashMap::new(),
            epoch: 0,
            list_error: None,
            engines: Vec::new(),
            views: HashMap::new(),
            open_errors: HashMap::new(),
            confirm_delete: None,
            form: CreateForm {
                open: false,
                name,
                first_words,
                brain: BrainSpec::default(),
                error: None,
            },
        };
        state.refresh_list();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(POLL_INTERVAL).await;
                let Ok(wanted) = this.update(cx, |shell, _| shell.companions_to_poll()) else {
                    break;
                };
                let Some((epoch, data_dir, open)) = wanted else {
                    continue;
                };
                let read = cx
                    .background_executor()
                    .spawn(async move { read_snapshot(epoch, &data_dir, &open) })
                    .await;
                if let Ok(snapshot) = read
                    && this
                        .update(cx, |shell, cx| {
                            shell.apply_companion_snapshot(snapshot, cx);
                        })
                        .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        state
    }

    fn refresh_list(&mut self) {
        self.engines = detect_engines();
        self.refresh_entries();
    }

    fn refresh_entries(&mut self) {
        self.epoch += 1;
        match list_companions(&self.data_dir) {
            Ok(entries) => {
                self.states = read_states(&self.data_dir, &entries);
                self.entries = entries;
                self.list_error = None;
                self.sync_view_metas();
            }
            Err(e) => self.list_error = Some(e.to_string()),
        }
    }

    /// 開いている画面の予定・頭脳を、読み直した `bokka.kdl` に合わせる。
    fn sync_view_metas(&mut self) {
        for entry in &self.entries {
            if let (Some(view), Ok(meta)) = (self.views.get_mut(&entry.id), &entry.meta) {
                view.core.meta = meta.clone();
            }
        }
    }

    /// 開いた Bokka を、画面が取り込んだ返事（`seen`）まで既読にする。
    fn mark_read(&mut self, id: &str, seen: u64) {
        let Some(state) = self.states.get_mut(id).filter(|s| s.unread) else {
            return;
        };
        match clear_unread(&self.data_dir, id, seen) {
            Ok(cleared) => {
                // 読んだ後に届いた分があれば残る。次の読み直しで取り込んでから消す。
                state.unread = !cleared;
                self.epoch += 1;
            }
            Err(e) => tracing::warn!(id, error = %e, "未読を消せません"),
        }
    }

    pub(crate) fn list_error(&self) -> Option<&str> {
        self.list_error.as_deref()
    }

    /// World Peek の行。
    pub(crate) fn rows(&self, resident: PresenceState) -> Vec<CompanionRow> {
        self.entries
            .iter()
            .map(|e| {
                let generating = self
                    .views
                    .get(&e.id)
                    .is_some_and(|v| v.core.is_generating());
                companion_row(
                    e,
                    self.states.get(&e.id),
                    generating,
                    &self.engines,
                    resident,
                )
            })
            .collect()
    }
}

/// World Peek に出す companion 1 行（純粋）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CompanionRow {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) badge: &'static str,
    pub(crate) active: bool,
    pub(crate) presence: PresenceState,
    /// 予定が書いた、まだ見ていない返事がある。
    pub(crate) unread: bool,
    /// ON の予定がある時の控えめな印。
    pub(crate) schedule: Option<&'static str>,
}

/// ON の予定が 1 つでもあれば印を出す。直近に失敗したものがあれば、そう書く。
/// `once` は終わると OFF になるので、失敗したものは消すまで数える。
fn schedule_mark(meta: &CompanionMeta, state: Option<&ScheduleState>) -> Option<&'static str> {
    if !meta.enabled {
        return None;
    }
    let failed = meta
        .schedules
        .iter()
        .filter(|s| s.enabled || matches!(s.spec, ScheduleSpec::Once { .. }))
        .any(|s| {
            state
                .and_then(|st| st.runs.get(&s.id))
                .is_some_and(|r| r.last_status == Some(RunStatus::Error))
        });
    if failed {
        return Some("予定失敗");
    }
    meta.schedules.iter().any(|s| s.enabled).then_some("予定")
}

fn companion_row(
    entry: &CompanionEntry,
    state: Option<&ScheduleState>,
    generating: bool,
    engines: &[FrontierEngine],
    resident: PresenceState,
) -> CompanionRow {
    let (label, badge, presence) = match &entry.meta {
        Err(_) => (entry.id.clone(), "破損", PresenceState::Offline),
        Ok(m) => {
            let presence = match &m.brain {
                _ if !m.enabled => PresenceState::Offline,
                _ if generating => PresenceState::Reconnecting,
                BrainSpec::Local { .. } => resident,
                BrainSpec::Frontier { engine, .. } if engines.contains(engine) => {
                    PresenceState::Online
                }
                BrainSpec::Frontier { .. } => PresenceState::Offline,
            };
            (m.name.clone(), m.brain.badge(), presence)
        }
    };
    CompanionRow {
        id: entry.id.clone(),
        label,
        badge,
        active: generating,
        presence,
        unread: state.is_some_and(|s| s.unread),
        schedule: entry
            .meta
            .as_ref()
            .ok()
            .and_then(|m| schedule_mark(m, state)),
    }
}

// ── 操作 ────────────────────────────────────────────────────────────────────────────────────

impl VpShell {
    /// World に入る・選び直すたびに、一覧と開いている companion をディスクに合わせる。
    pub(crate) fn sync_companions(&mut self, cx: &mut Context<Self>) {
        self.bokka_companions.confirm_delete = None;
        self.bokka_companions.refresh_list();
        if let WorldSelection::CustomBokka(id) = self.world_panel.selection.clone() {
            self.open_companion(&id, cx);
        }
    }

    fn open_companion(&mut self, id: &str, cx: &mut Context<Self>) {
        let state = &mut self.bokka_companions;
        let stamp = chat_stamp(&state.data_dir, id);
        let loaded = load_companion(&state.data_dir, id)
            .and_then(|c| Ok((c, load_chat(&state.data_dir, id)?)));
        if let Ok((_, chat)) = &loaded {
            state.mark_read(id, chat.last_scheduled_id());
        }
        if let Some(view) = state.views.get_mut(id) {
            match loaded {
                Ok((latest, chat)) => {
                    view.core.observe_disk(latest);
                    view.scroll_pending |= view.core.absorb_scheduled(&chat);
                    view.chat_seen = stamp;
                    view.notice = None;
                }
                // 下書きを失わないよう、画面は残して理由だけ出す。
                Err(e) => view.notice = Some(e.to_string()),
            }
            return;
        }
        match loaded {
            Ok((companion, chat)) => {
                let mut view = new_companion_view(id, CompanionCore::new(companion, chat), cx);
                view.chat_seen = stamp;
                self.bokka_companions.open_errors.remove(id);
                self.bokka_companions.views.insert(id.to_string(), view);
            }
            Err(e) => {
                state.open_errors.insert(id.to_string(), e.to_string());
            }
        }
    }

    /// 定期の読み直しに要るもの。World を見ていない間は読まない（開いた時に読み直す）。
    #[allow(clippy::type_complexity)]
    fn companions_to_poll(&self) -> Option<(u64, PathBuf, Vec<(String, Option<ChatStamp>)>)> {
        if self.active_section != super::NavSection::World {
            return None;
        }
        let state = &self.bokka_companions;
        let open = state
            .views
            .iter()
            .map(|(id, v)| (id.clone(), v.chat_seen))
            .collect();
        Some((state.epoch, state.data_dir.clone(), open))
    }

    fn apply_companion_snapshot(&mut self, snapshot: DiskSnapshot, cx: &mut Context<Self>) {
        let state = &mut self.bokka_companions;
        let Some(snapshot) = snapshot.if_current(state.epoch) else {
            return;
        };
        let mut changed = false;
        for (id, stamp, chat) in snapshot.chats {
            if let Some(view) = state.views.get_mut(&id) {
                view.chat_seen = stamp;
                if view.core.absorb_scheduled(&chat) {
                    view.scroll_pending = true;
                    changed = true;
                }
            }
        }
        if state.entries != snapshot.entries || state.states != snapshot.states {
            state.entries = snapshot.entries;
            state.states = snapshot.states;
            state.list_error = None;
            state.sync_view_metas();
            changed = true;
        }
        // 開いて見ている Bokka は、届いたその場で既読にする。アプリが裏にある間は残す。
        if cx.active_window().is_some()
            && self.active_section == super::NavSection::World
            && let WorldSelection::CustomBokka(id) = &self.world_panel.selection
            && let Some(seen) = state.views.get(id).map(|v| v.core.chat.last_scheduled_id())
            && state.states.get(id).is_some_and(|s| s.unread)
        {
            state.mark_read(id, seen);
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    /// 予定を書き換えて、一覧と画面に反映する。
    fn edit_schedules(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
        edit: impl FnOnce(&Path) -> vp_bokka::Result<()>,
    ) {
        let state = &mut self.bokka_companions;
        let error = edit(&state.data_dir).err().map(|e| e.to_string());
        state.refresh_entries();
        if let Some(view) = state.views.get_mut(id) {
            view.schedule_form.error = error;
            view.schedule_form.confirm_delete = None;
        }
        cx.notify();
    }

    fn submit_schedule_form(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.bokka_companions.views.get(id) else {
            return;
        };
        let form = &view.schedule_form;
        let (when, prompt) = (form.when().clone(), form.prompt.clone());
        if when.read(cx).is_composing() || prompt.read(cx).is_composing() {
            return;
        }
        let parsed = form.kind.parse(when.read(cx).text());
        let text = prompt.read(cx).text().to_string();
        let mut added = false;
        match parsed {
            Ok(spec) => self.edit_schedules(id, cx, |dir| {
                add_schedule(dir, id, spec, &text, &Local::now())?;
                added = true;
                Ok(())
            }),
            Err(e) => {
                if let Some(view) = self.bokka_companions.views.get_mut(id) {
                    view.schedule_form.error = Some(e);
                }
                cx.notify();
            }
        }
        if added {
            when.update(cx, |i, cx| i.set_text("", window, cx));
            prompt.update(cx, |t, cx| t.set_text("", window, cx));
        }
    }

    fn with_companion(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut CompanionView, &Path) -> Result<(), String>,
    ) {
        let state = &mut self.bokka_companions;
        if let Some(view) = state.views.get_mut(id) {
            view.notice = f(view, &state.data_dir).err();
            cx.notify();
        }
    }

    fn persist_companion_chat(&mut self, id: &str) {
        let state = &mut self.bokka_companions;
        let Some(view) = state.views.get_mut(id) else {
            return;
        };
        view.persist_rev += 1;
        let (rev, chat) = (view.persist_rev, view.core.chat.clone());
        let persisted = Arc::clone(&view.persisted);
        let (data_dir, id) = (state.data_dir.clone(), id.to_string());
        self.runtime.rt_handle.spawn_blocking(move || {
            let mut last = persisted.lock().unwrap_or_else(PoisonError::into_inner);
            if rev <= *last {
                return;
            }
            match save_chat(&data_dir, &id, &chat) {
                Ok(()) => *last = rev,
                Err(e) => tracing::warn!(id, error = %e, "companion の会話を保存できません"),
            }
        });
    }

    /// 送れた時だけ `true`（呼び出し側はその時だけ入力欄を空にする）。
    fn send_companion_message(&mut self, id: &str, prompt: &str, cx: &mut Context<Self>) -> bool {
        let state = &mut self.bokka_companions;
        let Some(view) = state.views.get_mut(id) else {
            return false;
        };
        // 他のエディタで直した役割と記憶も、この発言から効かせる。
        let saved = match load_companion(&state.data_dir, id) {
            Ok(saved) => saved,
            Err(e) => {
                view.notice = Some(e.to_string());
                cx.notify();
                return false;
            }
        };
        view.core.observe_disk(saved.clone());
        let Some(ticket) = view.core.begin_turn(prompt, &saved, now_epoch_ms()) else {
            return false;
        };
        view.notice = None;
        view.scroll_pending = true;
        view.abort_turn();
        let generation = ticket.generation;
        let (tx, rx) = async_channel::unbounded::<StreamEvent>();
        let join = self.runtime.rt_handle.spawn(async move {
            run_companion_turn(&ticket.brain, &ticket.system_prompt, &ticket.history, tx).await;
        });
        view.abort = Some(join.abort_handle());
        self.persist_companion_chat(id);
        cx.notify();

        let id = id.to_string();
        cx.spawn(async move |this, cx| {
            while let Ok(ev) = rx.recv().await {
                let keep_going = this
                    .update(cx, |shell, cx| {
                        shell.on_companion_event(&id, generation, ev, cx)
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
        true
    }

    fn on_companion_event(
        &mut self,
        id: &str,
        generation: u64,
        ev: StreamEvent,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(view) = self.bokka_companions.views.get_mut(id) else {
            return false;
        };
        cx.notify();
        match ev {
            StreamEvent::Model(label) => view.core.set_brain_label(generation, label),
            StreamEvent::Delta(delta) => {
                if view.core.push_delta(generation, &delta) {
                    view.scroll_pending = true;
                }
            }
            StreamEvent::Finished { model, error, .. } => {
                if let Some(label) = model {
                    view.core.set_brain_label(generation, label);
                }
                if view.core.finish_turn(generation, error, now_epoch_ms()) {
                    view.abort = None;
                    view.scroll_pending = true;
                    self.persist_companion_chat(id);
                }
                return false;
            }
        }
        true
    }

    fn cancel_companion_turn(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(view) = self.bokka_companions.views.get_mut(id) else {
            return;
        };
        view.abort_turn();
        if view.core.cancel_turn(now_epoch_ms()) {
            self.persist_companion_chat(id);
            cx.notify();
        }
    }

    fn submit_companion_input(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.bokka_companions.views.get(id) else {
            return;
        };
        let input = view.input.clone();
        if input.read(cx).is_composing() {
            return;
        }
        let text = input.read(cx).text().to_string();
        if self.send_companion_message(id, &text, cx) {
            input.update(cx, |ta, cx| ta.set_text("", window, cx));
        }
    }

    fn decide_proposal(
        &mut self,
        id: &str,
        message_id: u64,
        index: usize,
        accept: bool,
        cx: &mut Context<Self>,
    ) {
        if !accept {
            self.with_companion(id, cx, |view, _| {
                view.core.dismiss_proposal(message_id, index);
                Ok(())
            });
            self.persist_companion_chat(id);
            return;
        }
        self.with_companion(id, cx, |view, data_dir| {
            let mut last = view
                .persisted
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            view.core
                .accept_proposal(data_dir, message_id, index, |chat| {
                    // 順番待ちの古い写しに上書きされないよう、世代を進めて同じ鍵の中で書く。
                    view.persist_rev += 1;
                    save_chat(data_dir, id, chat).map_err(|e| e.to_string())?;
                    *last = view.persist_rev;
                    Ok(())
                })
        });
    }

    fn switch_companion_brain(&mut self, id: &str, brain: BrainSpec, cx: &mut Context<Self>) {
        self.with_companion(id, cx, |view, data_dir| {
            let had_schedules = view.core.meta.schedules.iter().any(|s| s.enabled);
            view.core.switch_brain(data_dir, brain)?;
            if had_schedules && view.core.meta.schedules.iter().all(|s| !s.enabled) {
                // 失敗ではないが、同じ場所に出して気づけるようにする。
                return Err(SCHEDULES_OFF_NOTICE.to_string());
            }
            Ok(())
        });
        self.bokka_companions.refresh_list();
    }

    fn delete_companion_confirmed(&mut self, id: &str, cx: &mut Context<Self>) {
        let state = &mut self.bokka_companions;
        state.confirm_delete = None;
        let deleted = match state.views.get_mut(id) {
            Some(view) => {
                view.abort_turn();
                let mut last = view
                    .persisted
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let deleted = delete_companion(&state.data_dir, id);
                if deleted.is_ok() {
                    // 順番待ちの保存が、同じ ID で作り直した companion に古い会話を書かないように。
                    *last = u64::MAX;
                }
                drop(last);
                if let Err(e) = &deleted {
                    view.core.cancel_turn(now_epoch_ms());
                    view.notice = Some(e.to_string());
                }
                deleted
            }
            None => delete_companion(&state.data_dir, id),
        };
        match deleted {
            Ok(()) => {
                state.views.remove(id);
                state.open_errors.remove(id);
                state.epoch += 1;
                self.select_world_target(WorldSelection::BokkaBase, cx);
            }
            Err(e) => {
                if !state.views.contains_key(id) {
                    state.open_errors.insert(id.to_string(), e.to_string());
                }
                cx.notify();
            }
        }
    }

    pub(crate) fn toggle_companion_form(&mut self, cx: &mut Context<Self>) {
        let form = &mut self.bokka_companions.form;
        form.open = !form.open;
        form.error = None;
        cx.notify();
    }

    fn submit_companion_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = &mut self.bokka_companions;
        let (name_input, words_input) = (state.form.name.clone(), state.form.first_words.clone());
        if !state.form.open
            || name_input.read(cx).is_composing()
            || words_input.read(cx).is_composing()
        {
            return;
        }
        let name = name_input.read(cx).text().to_string();
        let words = words_input.read(cx).text().to_string();
        let views = &state.views;
        let created =
            create_companion_avoiding(&state.data_dir, &name, state.form.brain.clone(), |id| {
                views.contains_key(id)
            });
        match created {
            Ok(meta) => {
                state.form.open = false;
                state.form.error = None;
                state.form.brain = BrainSpec::default();
                name_input.update(cx, |i, cx| i.set_text("", window, cx));
                words_input.update(cx, |i, cx| i.set_text("", window, cx));
                self.select_world_target(WorldSelection::CustomBokka(meta.id.clone()), cx);
                if !words.trim().is_empty() {
                    self.send_companion_message(&meta.id, &words, cx);
                }
            }
            Err(e) => {
                state.form.error = Some(e.to_string());
                cx.notify();
            }
        }
    }
}

fn new_companion_view(id: &str, core: CompanionCore, cx: &mut Context<VpShell>) -> CompanionView {
    let weak = cx.weak_entity();
    let submit_id = id.to_string();
    let placeholder = format!(
        "{} に話しかける（Enter 送信 / Shift+Enter 改行）…",
        core.meta.name
    );
    let input = cx.new(|cx| {
        CreoTextarea::new(placeholder, cx)
            .with_submit_mode(TextareaSubmitMode::EnterSubmits)
            .with_rows(2, Some(6))
            .on_submit(move |_, window, cx| {
                let (weak, id) = (weak.clone(), submit_id.clone());
                // textarea の排他借用が抜けてから読む・空にする。
                window.defer(cx, move |window, cx| {
                    let _ = weak.update(cx, |shell, cx| {
                        shell.submit_companion_input(&id, window, cx);
                    });
                });
            })
    });
    // 送信ボタンの見た目に関わる変化だけで描き直す。
    let mut last_gate = (true, false);
    cx.observe(&input, move |_, input, cx| {
        let input = input.read(cx);
        let gate = (input.text().trim().is_empty(), input.is_composing());
        if gate != last_gate {
            last_gate = gate;
            cx.notify();
        }
    })
    .detach();
    let mut editor = |kind: CompanionDocKind, placeholder: &'static str| {
        let weak = cx.weak_entity();
        let save_id = id.to_string();
        let editor = cx.new(|cx| {
            CreoTextarea::new(placeholder, cx)
                .with_submit_mode(TextareaSubmitMode::NewlineOnEnter)
                .with_rows(16, Some(28))
                // ⌘Enter / Ctrl+Enter で保存。
                .on_submit(move |_, window, cx| {
                    let (weak, id) = (weak.clone(), save_id.clone());
                    window.defer(cx, move |_, cx| {
                        let _ = weak.update(cx, |shell, cx| {
                            shell.with_companion(&id, cx, |view, dir| {
                                view.core.save_draft(dir, kind)
                            });
                        });
                    });
                })
        });
        let id = id.to_string();
        cx.observe(&editor, move |shell, editor, cx| {
            if let Some(view) = shell.bokka_companions.views.get_mut(&id)
                && view.core.doc_mut(kind).edit(editor.read(cx).text())
            {
                cx.notify();
            }
        })
        .detach();
        editor
    };
    let context_editor = editor(
        CompanionDocKind::Context,
        "今の役割・口調・関心事。空のまま話し始めても大丈夫です。",
    );
    let memory_editor = editor(
        CompanionDocKind::Memory,
        "覚えたこと・約束・出来事。提案カードの「反映する」でも増えます。",
    );
    let schedule_form = ScheduleForm::new(cx);
    CompanionView {
        context_editor,
        memory_editor,
        core,
        input,
        scroll: ScrollHandle::new(),
        scroll_pending: true,
        tab: CompanionTab::Context,
        notice: None,
        abort: None,
        persist_rev: 0,
        persisted: Arc::new(Mutex::new(0)),
        schedule_form,
        chat_seen: None,
    }
}

// ── 描画 ────────────────────────────────────────────────────────────────────────────────────

pub(crate) fn render_companion_page(
    shell: &mut VpShell,
    id: &str,
    window: &mut Window,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = shell.creo_theme(cx);
    let overview = ensure_bokka_overview_fresh(shell, cx);
    let (mood, pose, _) = super::world_center::bokka_avatar_state(shell, &overview, cx);
    let avatar = super::bokka_bot::render_bokka_avatar(mood, pose, &theme).into_any_element();
    let local_models: Vec<String> = shell
        .world_panel
        .active_chat_model_keys()
        .into_iter()
        .collect();

    let confirming = shell.bokka_companions.confirm_delete.as_deref() == Some(id);
    let Some(view) = shell.bokka_companions.views.get_mut(id) else {
        let error = shell.bokka_companions.open_errors.get(id).cloned();
        return render_unopened(id, error, confirming, &theme, cx);
    };
    for kind in [CompanionDocKind::Context, CompanionDocKind::Memory] {
        if view.core.doc(kind).editor_stale {
            let draft = view.core.doc(kind).draft.clone();
            view.editor(kind)
                .update(cx, |ta, cx| ta.set_text(draft, window, cx));
            view.core.doc_mut(kind).editor_stale = false;
        }
    }
    if std::mem::take(&mut view.scroll_pending) {
        view.scroll.scroll_to_bottom();
    }

    let view = &shell.bokka_companions.views[id];
    let engines = &shell.bokka_companions.engines;
    let header = render_header(
        id,
        view,
        avatar,
        engines,
        &local_models,
        confirming,
        &theme,
        cx,
    );
    let chat = div()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .flex()
        .flex_col()
        .child(
            super::world_center::world_center_scroll_body_host()
                .child(render_timeline(id, view, &theme, cx)),
        )
        .child(render_composer(id, view, &theme, cx));
    let side = render_side(id, view, shell.bokka_companions.states.get(id), &theme, cx);

    let mut page = super::world_center::world_center_page_shell().child(header);
    if let Some(notice) = &view.notice {
        page = page.child(
            div()
                .flex_shrink_0()
                .px(logical_px(tokens::SPACING_L))
                .py(logical_px(tokens::SPACING_XS))
                .child(warning_line(notice.clone(), &theme)),
        );
    }
    page.child(
        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .child(chat)
            .child(side),
    )
    .into_any_element()
}

fn caption(text: impl Into<SharedString>, theme: &CreoTheme) -> gpui::Div {
    div()
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .text_color(to_rgba(theme.text_secondary))
        .child(text.into())
}

fn warning_line(text: String, theme: &CreoTheme) -> gpui::Div {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            CreoIcon::new(CreoIconName::Warning)
                .size(CreoIconSize::Xs)
                .color(to_hsla(theme.text_secondary)),
        )
        .child(caption(text, theme).flex_1().min_w_0().whitespace_normal())
}

fn chip(
    id: String,
    label: String,
    selected: bool,
    disabled: bool,
    theme: &CreoTheme,
) -> gpui::Stateful<gpui::Div> {
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    div()
        .id(SharedString::from(id))
        .px(logical_px(8.0))
        .py(logical_px(2.0))
        .rounded(logical_px(tokens::RADIUS_S))
        .border_1()
        .border_color(to_rgba(if selected {
            theme.brand_primary
        } else {
            theme.surface_border_subtle
        }))
        .bg(to_rgba(if selected {
            theme.brand_primary_subtle
        } else {
            theme.surface_surface
        }))
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .text_color(to_rgba(if disabled && !selected {
            theme.text_tertiary
        } else {
            theme.text_primary
        }))
        .when(!disabled, |d| {
            d.cursor_pointer().hover(move |s| s.bg(hover_bg))
        })
        .child(SharedString::from(label))
}

/// 頭脳の選択肢。見つからない CLI は、今選ばれている時だけ残す。
fn brain_choices(current: &BrainSpec, engines: &[FrontierEngine]) -> Vec<(BrainSpec, String)> {
    let local = match current {
        BrainSpec::Local { .. } => current.clone(),
        BrainSpec::Frontier { .. } => BrainSpec::default(),
    };
    let mut out = vec![(local, "Bokka ローカル".to_string())];
    for engine in FrontierEngine::ALL {
        let found = engines.contains(&engine);
        match current {
            BrainSpec::Frontier { engine: e, .. } if *e == engine => {
                let missing = if found { "" } else { "（未検出）" };
                out.push((current.clone(), format!("{}{missing}", engine.label())));
            }
            _ if found => out.push((
                BrainSpec::Frontier {
                    engine,
                    model: None,
                },
                engine.label().to_string(),
            )),
            _ => {}
        }
    }
    out
}

/// ローカルモデルの選択肢（`None` = 自動）。
fn local_model_choices(current: Option<&str>, detected: &[String]) -> Vec<Option<String>> {
    let mut out = vec![None];
    out.extend(detected.iter().cloned().map(Some));
    if let Some(m) = current
        && !detected.iter().any(|d| d == m)
    {
        out.push(Some(m.to_string()));
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn render_header(
    id: &str,
    view: &CompanionView,
    avatar: AnyElement,
    engines: &[FrontierEngine],
    local_models: &[String],
    confirming: bool,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let meta = &view.core.meta;
    let busy = view.core.is_generating();
    let row = || {
        div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(logical_px(tokens::SPACING_XS))
    };

    let mut brains = row().child(caption("頭脳", theme));
    for (i, (brain, label)) in brain_choices(&meta.brain, engines).into_iter().enumerate() {
        let selected = brain == meta.brain;
        let mut c = chip(format!("companion-brain-{i}"), label, selected, busy, theme);
        if !busy && !selected {
            let id = id.to_string();
            c = c.on_click(cx.listener(move |shell, _, _, cx| {
                shell.switch_companion_brain(&id, brain.clone(), cx);
            }));
        }
        brains = brains.child(c);
    }
    let mut models = None;
    if let BrainSpec::Local { model } = &meta.brain {
        let mut r = row().child(caption("モデル", theme));
        for (i, choice) in local_model_choices(model.as_deref(), local_models)
            .into_iter()
            .enumerate()
        {
            let selected = choice == *model;
            let label = choice.clone().unwrap_or_else(|| "自動".to_string());
            let mut c = chip(format!("companion-model-{i}"), label, selected, busy, theme);
            if !busy && !selected {
                let id = id.to_string();
                c = c.on_click(cx.listener(move |shell, _, _, cx| {
                    let brain = BrainSpec::Local {
                        model: choice.clone(),
                    };
                    shell.switch_companion_brain(&id, brain, cx);
                }));
            }
            r = r.child(c);
        }
        models = Some(r);
    }

    let mut title = row().child(avatar).child(
        div()
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_L))
            .font_weight(gpui::FontWeight::BOLD)
            .text_color(to_rgba(theme.text_primary))
            .child(SharedString::from(meta.name.clone())),
    );
    if !meta.enabled {
        title = title.child(
            CreoPill::new("休止中")
                .variant(CreoPillVariant::Neutral)
                .size(CreoPillSize::S),
        );
    }
    let warning = if view.core.has_unsaved() {
        "未保存の編集・役割・記憶・会話がすべて消えます"
    } else {
        "役割・記憶・会話がすべて消えます"
    };

    div()
        .w_full()
        .flex_shrink_0()
        .px(logical_px(tokens::SPACING_L))
        .pt(logical_px(tokens::SPACING_M))
        .pb(logical_px(tokens::SPACING_S))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(back_to_base(theme, cx))
        .child(
            row()
                .w_full()
                .justify_between()
                .child(title)
                .child(delete_controls(id, warning, confirming, theme, cx)),
        )
        .child(brains)
        .children(models)
        .into_any_element()
}

fn back_to_base(theme: &CreoTheme, cx: &mut Context<VpShell>) -> AnyElement {
    let hover = to_rgba(theme.text_primary);
    div()
        .id("companion-back")
        .flex()
        .items_center()
        .gap(logical_px(3.0))
        .cursor_pointer()
        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
        .text_color(to_rgba(theme.text_secondary))
        .hover(move |s| s.text_color(hover))
        .on_click(cx.listener(|shell, _, _, cx| {
            shell.select_world_target(WorldSelection::BokkaBase, cx);
        }))
        .child(
            CreoIcon::new(CreoIconName::ArrowLeft)
                .size(CreoIconSize::Xs)
                .color(to_hsla(theme.text_secondary)),
        )
        .child(BOKKA_NODE_LABEL)
        .into_any_element()
}

fn delete_controls(
    id: &str,
    warning: &'static str,
    confirming: bool,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let row = div()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(logical_px(tokens::SPACING_XS));
    let id = id.to_string();
    if !confirming {
        return row
            .child(
                CreoButton::new("companion-delete", "削除")
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _, _, cx| {
                        shell.bokka_companions.confirm_delete = Some(id.clone());
                        cx.notify();
                    })),
            )
            .into_any_element();
    }
    row.child(caption(warning, theme))
        .child(
            CreoButton::new("companion-delete-confirm", "削除する")
                .variant(CreoButtonVariant::Danger)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _, _, cx| {
                    shell.delete_companion_confirmed(&id, cx);
                })),
        )
        .child(
            CreoButton::new("companion-delete-cancel", "やめる")
                .variant(CreoButtonVariant::Ghost)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(|shell, _, _, cx| {
                    shell.bokka_companions.confirm_delete = None;
                    cx.notify();
                })),
        )
        .into_any_element()
}

/// 読めない companion の画面。直し方が分かるよう理由を出し、削除もできる。
fn render_unopened(
    id: &str,
    error: Option<String>,
    confirming: bool,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let error = error.unwrap_or_else(|| format!("Bokka '{id}' は見つかりません"));
    super::world_center::world_center_page_shell()
        .p(logical_px(tokens::SPACING_L))
        .gap(logical_px(tokens::SPACING_M))
        .child(back_to_base(theme, cx))
        .child(warning_line(error, theme))
        .child(delete_controls(
            id,
            "役割・記憶・会話がすべて消えます",
            confirming,
            theme,
            cx,
        ))
        .into_any_element()
}

fn render_timeline(
    id: &str,
    view: &CompanionView,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let messages = &view.core.chat.messages;
    if messages.is_empty() {
        return div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .p(logical_px(tokens::SPACING_XL))
            .child(
                caption(
                    format!(
                        "{} は生まれたばかりです。役割は決まっていません。話しながら育ててください。",
                        view.core.meta.name
                    ),
                    theme,
                )
                .whitespace_normal(),
            )
            .into_any_element();
    }
    let streaming = view.core.active.as_ref().map(|a| a.assistant_id);
    let items: Vec<AnyElement> = messages
        .iter()
        .map(|m| {
            let card = render_message(id, m, streaming == Some(m.id), view, theme, cx);
            super::bokka_models::bokka_scroll_child_wrapper(card).into_any_element()
        })
        .collect();
    CreoScrollList::new("companion-timeline")
        .gap(CreoListGap::S)
        .padding(SurfacePadding::L)
        .track_scroll(&view.scroll)
        .children(items)
        .into_any_element()
}

fn render_message(
    id: &str,
    m: &CompanionMessage,
    streaming: bool,
    view: &CompanionView,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let is_user = m.role == CompanionRole::User;
    let who = if is_user && m.schedule.is_some() {
        "予定".to_string()
    } else if is_user {
        "あなた".to_string()
    } else {
        view.core.meta.name.clone()
    };
    let mut head = div()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(to_rgba(theme.text_primary))
                .child(SharedString::from(who)),
        );
    if let Some(brain) = &m.brain {
        head = head.child(
            CreoPill::new(SharedString::from(brain.clone()))
                .variant(CreoPillVariant::Neutral)
                .size(CreoPillSize::S),
        );
    }
    if streaming {
        head = head.child(
            CreoPill::new("応答中…")
                .variant(CreoPillVariant::Info)
                .size(CreoPillSize::S),
        );
    } else if let Some(ms) = m.elapsed_ms {
        head = head.child(caption(format_elapsed_ms(ms), theme));
    }
    let mut card = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::M)
        .map_div(|d| {
            d.w_full()
                .min_w_0()
                .max_w(logical_px(760.0))
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
        })
        .child(head);
    if !m.content.is_empty() {
        card = card.child(
            div()
                .w_full()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                .text_color(to_rgba(theme.text_primary))
                .whitespace_normal()
                .child(SharedString::from(m.content.clone())),
        );
    } else if streaming {
        card = card.child(caption("応答を待っています…", theme));
    }
    if let Some(e) = &m.error {
        card = card.child(warning_line(e.clone(), theme));
    }
    for (index, record) in m.proposals.iter().enumerate() {
        card = card.child(render_proposal(id, m.id, index, record, theme, cx));
    }
    div()
        .w_full()
        .flex()
        .when(is_user, |d| d.justify_end())
        .child(card)
        .into_any_element()
}

fn render_proposal(
    id: &str,
    message_id: u64,
    index: usize,
    record: &ProposalRecord,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let p = &record.proposal;
    let title = match p.mode {
        ProposalMode::Append => format!("{} に追記する提案", p.target.file_name()),
        ProposalMode::Replace => format!(
            "{} を書き直す提案（今の全文と置き換え）",
            p.target.file_name()
        ),
    };
    let mut card = div()
        .w_full()
        .min_w_0()
        .p(logical_px(tokens::SPACING_S))
        .rounded(logical_px(tokens::RADIUS_S))
        .border_1()
        .border_color(to_rgba(theme.brand_primary))
        .bg(to_rgba(theme.surface_bg_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(to_rgba(theme.text_primary))
                .child(SharedString::from(title)),
        );
    if let Some(reason) = &p.reason {
        card = card.child(caption(reason.clone(), theme).whitespace_normal());
    }
    card = card.child(
        div()
            .w_full()
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
            .text_color(to_rgba(theme.text_primary))
            .whitespace_normal()
            .child(SharedString::from(p.content.trim().to_string())),
    );
    let footer = match record.status {
        ProposalStatus::Applied => caption("反映しました", theme).into_any_element(),
        ProposalStatus::Dismissed => caption("見送りました", theme).into_any_element(),
        ProposalStatus::Pending => {
            let button = |key: &str, label: &'static str, variant, accept: bool| {
                let id = id.to_string();
                CreoButton::new(
                    SharedString::from(format!("proposal-{key}-{message_id}-{index}")),
                    label,
                )
                .variant(variant)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(move |shell, _, _, cx| {
                    shell.decide_proposal(&id, message_id, index, accept, cx);
                }))
            };
            div()
                .flex()
                .gap(logical_px(tokens::SPACING_XS))
                .child(button("yes", "反映する", CreoButtonVariant::Primary, true))
                .child(button("no", "今はやめる", CreoButtonVariant::Ghost, false))
                .into_any_element()
        }
    };
    card.child(footer).into_any_element()
}

fn render_composer(
    id: &str,
    view: &CompanionView,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let busy = view.core.is_generating();
    let enabled = view.core.meta.enabled;
    let input = view.input.read(cx);
    let blocked = input.is_composing() || input.text().trim().is_empty() || !enabled;
    let hint = if !enabled {
        "休止中です（bokka.kdl の enabled を #true にすると話せます）".to_string()
    } else if busy {
        "応答を待っています… 停止ボタンで中断できます".to_string()
    } else {
        match &view.core.meta.brain {
            BrainSpec::Local { .. } => "Enter 送信 · この Mac / PC の中だけで動きます".to_string(),
            BrainSpec::Frontier { engine, .. } => format!(
                "Enter 送信 · 会話と CONTEXT.md / MEMORY.md が {} に送られます",
                engine.label()
            ),
        }
    };
    let id = id.to_string();
    let action = if busy {
        CreoButton::new("companion-stop", "停止")
            .variant(CreoButtonVariant::Secondary)
            .size(CreoButtonSize::S)
            .on_click(cx.listener(move |shell, _, _, cx| {
                shell.cancel_companion_turn(&id, cx);
            }))
    } else {
        CreoButton::new("companion-send", "送信")
            .variant(CreoButtonVariant::Primary)
            .size(CreoButtonSize::S)
            .disabled(blocked)
            .on_click(cx.listener(move |shell, _, window, cx| {
                shell.submit_companion_input(&id, window, cx);
            }))
    };
    div()
        .w_full()
        .flex_shrink_0()
        .px(logical_px(tokens::SPACING_L))
        .py(logical_px(tokens::SPACING_S))
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(view.input.clone())
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_S))
                .child(caption(hint, theme).flex_1().min_w_0().whitespace_normal())
                .child(action),
        )
        .into_any_element()
}

fn render_side(
    id: &str,
    view: &CompanionView,
    state: Option<&ScheduleState>,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let mut tabs = div().flex().flex_wrap().gap(logical_px(tokens::SPACING_XS));
    for tab in CompanionTab::ALL {
        let dirty = tab.doc().is_some_and(|k| view.core.doc(k).is_dirty());
        let label = format!("{}{}", tab.label(), if dirty { " ●" } else { "" });
        let key = format!("companion-tab-{}", tab.label());
        let id = id.to_string();
        tabs = tabs.child(
            chip(key, label, tab == view.tab, false, theme).on_click(cx.listener(
                move |shell, _, _, cx| {
                    if let Some(view) = shell.bokka_companions.views.get_mut(&id) {
                        view.tab = tab;
                    }
                    // 開いたまま外部で直されたファイルを、見る時に取り込む。
                    shell.open_companion(&id, cx);
                    cx.notify();
                },
            )),
        );
    }
    let body = match view.tab {
        CompanionTab::Context => render_doc_editor(id, view, CompanionDocKind::Context, theme, cx),
        CompanionTab::Memory => render_doc_editor(id, view, CompanionDocKind::Memory, theme, cx),
        CompanionTab::Schedules => render_schedules(id, view, state, theme, cx),
        CompanionTab::Mixins => render_mixins(&view.core.meta, theme),
    };
    div()
        .id("companion-side")
        .w(gpui::relative(0.4))
        .flex_shrink_0()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .border_l_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .p(logical_px(tokens::SPACING_M))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_S))
        .child(tabs)
        .child(body)
        .into_any_element()
}

fn render_doc_editor(
    id: &str,
    view: &CompanionView,
    kind: CompanionDocKind,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let doc = view.core.doc(kind);
    let button =
        |key: &'static str,
         label: &'static str,
         variant,
         disabled: bool,
         act: fn(&mut CompanionCore, &Path, CompanionDocKind) -> Result<(), String>| {
            let id = id.to_string();
            CreoButton::new(key, label)
                .variant(variant)
                .size(CreoButtonSize::S)
                .disabled(disabled)
                .on_click(cx.listener(move |shell, _, _, cx| {
                    shell.with_companion(&id, cx, |view, dir| act(&mut view.core, dir, kind));
                }))
        };
    let row = || {
        div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS))
    };
    let mut out = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS));
    if doc.conflict.is_some() {
        out = out
            .child(warning_line(
                format!("{} が編集中に外部で変更されました", kind.file_name()),
                theme,
            ))
            .child(
                row()
                    .child(button(
                        "companion-doc-theirs",
                        "外部の版を読み込む",
                        CreoButtonVariant::Secondary,
                        false,
                        |core, _, kind| {
                            core.doc_mut(kind).revert();
                            Ok(())
                        },
                    ))
                    .child(button(
                        "companion-doc-mine",
                        "自分の編集で上書き",
                        CreoButtonVariant::Danger,
                        false,
                        |core, dir, kind| {
                            core.doc_mut(kind).keep_mine();
                            core.save_draft(dir, kind)
                        },
                    )),
            );
    }
    let dirty = doc.is_dirty();
    let blocked = !dirty || doc.conflict.is_some();
    out.child(view.editor(kind).clone())
        .child(
            row()
                .child(button(
                    "companion-doc-save",
                    "保存",
                    CreoButtonVariant::Primary,
                    blocked,
                    CompanionCore::save_draft,
                ))
                .child(button(
                    "companion-doc-revert",
                    "元に戻す",
                    CreoButtonVariant::Ghost,
                    blocked,
                    |core, _, kind| {
                        core.doc_mut(kind).revert();
                        Ok(())
                    },
                ))
                .child(caption(
                    if dirty {
                        "未保存（保存するまで会話には使われません）"
                    } else {
                        "保存済み"
                    },
                    theme,
                )),
        )
        .into_any_element()
}

fn render_schedules(
    id: &str,
    view: &CompanionView,
    state: Option<&ScheduleState>,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let column = || {
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(logical_px(tokens::SPACING_XS))
    };
    let row = || {
        div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS))
    };
    let meta = &view.core.meta;
    let form = &view.schedule_form;
    let mut out = column().child(
        caption(
            "決めた時刻に daemon が話しかけ、返事をこの会話に足します。アプリを閉じていても動きます。",
            theme,
        )
        .whitespace_normal(),
    );
    if let Some(warning) = schedule_warning(&meta.brain) {
        out = out.child(warning_line(warning, theme));
    }
    if meta.schedules.is_empty() {
        out = out.child(caption("予定はまだありません", theme));
    }
    let now = Local::now();
    for s in &meta.schedules {
        let info = schedule_row(s, state, !meta.enabled, &now);
        let switch = {
            let (weak, id, sid) = (cx.weak_entity(), id.to_string(), s.id.clone());
            CreoSwitch::new(
                SharedString::from(format!("schedule-switch-{}", s.id)),
                s.enabled,
            )
            .size(CreoSwitchSize::S)
            .on_change(move |next, _, cx| {
                let next = *next;
                let _ = weak.update(cx, |shell, cx| {
                    shell.edit_schedules(&id, cx, |dir| {
                        set_schedule_enabled(dir, &id, &sid, next, &Local::now())
                    });
                });
            })
        };
        let button = |key: &str, label: &'static str, variant, disabled: bool| {
            CreoButton::new(
                SharedString::from(format!("schedule-{key}-{}", s.id)),
                label,
            )
            .variant(variant)
            .size(CreoButtonSize::S)
            .disabled(disabled)
        };
        let run_now = {
            let (id, sid) = (id.to_string(), s.id.clone());
            button(
                "run",
                "今すぐ実行",
                CreoButtonVariant::Secondary,
                info.busy || !meta.enabled,
            )
            .on_click(cx.listener(move |shell, _, _, cx| {
                shell.edit_schedules(&id, cx, |dir| request_run(dir, &id, &sid));
            }))
        };
        let confirming = form.confirm_delete.as_deref() == Some(s.id.as_str());
        let delete = {
            let (id, sid) = (id.to_string(), s.id.clone());
            let (label, variant) = if confirming {
                ("本当に削除", CreoButtonVariant::Danger)
            } else {
                ("削除", CreoButtonVariant::Ghost)
            };
            button("delete", label, variant, false).on_click(cx.listener(move |shell, _, _, cx| {
                if confirming {
                    shell.edit_schedules(&id, cx, |dir| delete_schedule(dir, &id, &sid));
                } else if let Some(view) = shell.bokka_companions.views.get_mut(&id) {
                    view.schedule_form.confirm_delete = Some(sid.clone());
                    cx.notify();
                }
            }))
        };
        let mut card = column()
            .p(logical_px(tokens::SPACING_S))
            .rounded(logical_px(tokens::RADIUS_S))
            .border_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .child(
                row()
                    .justify_between()
                    .child(
                        div()
                            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(to_rgba(theme.text_primary))
                            .child(SharedString::from(s.spec.label())),
                    )
                    .child(switch),
            )
            .child(
                div()
                    .w_full()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                    .text_color(to_rgba(theme.text_primary))
                    .whitespace_normal()
                    .child(SharedString::from(s.prompt.clone())),
            )
            .child(caption(info.status, theme));
        if let Some(last) = info.last {
            card = card.child(caption(last, theme));
        }
        if let Some(error) = info.error {
            card = card.child(warning_line(error, theme));
        }
        out = out.child(card.child(row().child(run_now).child(delete)));
    }

    let mut kinds = row().child(caption("新しい予定", theme));
    for kind in ScheduleKind::ALL {
        let id = id.to_string();
        kinds = kinds.child(
            chip(
                format!("schedule-kind-{}", kind.label()),
                kind.label().to_string(),
                kind == form.kind,
                false,
                theme,
            )
            .on_click(cx.listener(move |shell, _, _, cx| {
                if let Some(view) = shell.bokka_companions.views.get_mut(&id) {
                    view.schedule_form.kind = kind;
                    view.schedule_form.error = None;
                }
                cx.notify();
            })),
        );
    }
    let submit_id = id.to_string();
    out = out
        .child(kinds)
        .child(form.when().clone())
        .child(form.prompt.clone());
    if let Some(e) = &form.error {
        out = out.child(warning_line(e.clone(), theme));
    }
    let hint = match &meta.brain {
        BrainSpec::Local { .. } => "追加するとすぐ ON になります",
        BrainSpec::Frontier { .. } => "OFF で追加します。送ってよければ ON にしてください",
    };
    out.child(
        row()
            .child(
                CreoButton::new("schedule-add", "追加")
                    .variant(CreoButtonVariant::Primary)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _, window, cx| {
                        shell.submit_schedule_form(&submit_id, window, cx);
                    })),
            )
            .child(caption(hint, theme)),
    )
    .into_any_element()
}

fn render_mixins(meta: &CompanionMeta, theme: &CreoTheme) -> AnyElement {
    let mut out = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            caption(
                "Creo Memories の Atlas や repo の AGENTS.md を差し込む予約枠です。今は bokka.kdl の記述を表示するだけで、会話には使いません（Phase 2）。",
                theme,
            )
            .whitespace_normal(),
        );
    if meta.mixins.is_empty() {
        return out
            .child(caption("登録されている Mixin はありません", theme))
            .into_any_element();
    }
    for m in &meta.mixins {
        let label = match &m.source {
            Some(source) => format!("{} · {source}", m.kind),
            None => m.kind.clone(),
        };
        out = out.child(
            CreoPill::new(SharedString::from(label))
                .variant(CreoPillVariant::Neutral)
                .size(CreoPillSize::S),
        );
    }
    out.into_any_element()
}

/// World Peek の `+ Bokka` の下に開く作成フォーム。閉じている時は `None`。
pub(crate) fn render_create_form(
    shell: &VpShell,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let state = &shell.bokka_companions;
    let form = &state.form;
    if !form.open {
        return None;
    }
    let mut brains = div().flex().flex_wrap().gap(logical_px(tokens::SPACING_XS));
    for (i, (brain, label)) in brain_choices(&form.brain, &state.engines)
        .into_iter()
        .enumerate()
    {
        let selected = brain == form.brain;
        brains = brains.child(
            chip(
                format!("companion-form-brain-{i}"),
                label,
                selected,
                false,
                theme,
            )
            .on_click(cx.listener(move |shell, _, _, cx| {
                shell.bokka_companions.form.brain = brain.clone();
                cx.notify();
            })),
        );
    }
    let mut out = div()
        .w_full()
        .min_w_0()
        .p(logical_px(tokens::SPACING_S))
        .rounded(logical_px(tokens::RADIUS_S))
        .border_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
        .child(form.name.clone())
        .child(brains)
        .child(form.first_words.clone());
    if let Some(e) = &form.error {
        out = out.child(warning_line(e.clone(), theme));
    }
    Some(
        out.child(
            div()
                .flex()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    CreoButton::new("companion-form-create", "生やす")
                        .variant(CreoButtonVariant::Primary)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(|shell, _, window, cx| {
                            shell.submit_companion_form(window, cx);
                        })),
                )
                .child(
                    CreoButton::new("companion-form-cancel", "閉じる")
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .on_click(cx.listener(|shell, _, _, cx| {
                            shell.toggle_companion_form(cx);
                        })),
                ),
        )
        .into_any_element(),
    )
}

#[cfg(test)]
mod tests;
