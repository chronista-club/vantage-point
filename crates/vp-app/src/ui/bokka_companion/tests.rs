use super::*;
use vp_bokka::chat::{BokkaChatRole, EMPTY_RESPONSE_MSG};
use vp_bokka::companions::turn::{PROPOSAL_ONLY_TEXT, history_limit, prompt_turns};
use vp_bokka::companions::{ContextProposal, create_companion, save_context_md, save_memory_md};

const PROPOSAL: &str = "覚えておきますね。\n```bokka-proposal\n{\"target\":\"memory\",\"content\":\"- 締切は金曜\"}\n```\n";

struct Fixture {
    dir: tempfile::TempDir,
    id: String,
    core: CompanionCore,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let id = create_companion(dir.path(), "Mina", BrainSpec::default())
            .unwrap()
            .id;
        let core = open(dir.path(), &id);
        Self { dir, id, core }
    }

    fn disk(&self) -> Companion {
        load_companion(self.dir.path(), &self.id).unwrap()
    }

    fn begin(&mut self, prompt: &str) -> CompanionTicket {
        let saved = self.disk();
        self.core.begin_turn(prompt, &saved, 1_000).unwrap()
    }

    /// 1 往復して、返事の message id を返す。
    fn talk(&mut self, reply: &str) -> u64 {
        let t = self.begin("やあ");
        self.core.push_delta(t.generation, reply);
        assert!(self.core.finish_turn(t.generation, None, 1_500));
        self.core.chat.messages.last().unwrap().id
    }

    fn accept(&mut self, message: u64) -> Result<(), String> {
        let (dir, id) = (self.dir.path(), &self.id);
        self.core.accept_proposal(dir, message, 0, |chat| {
            save_chat(dir, id, chat).map_err(|e| e.to_string())
        })
    }

    fn status(&self) -> ProposalStatus {
        self.core.chat.messages.last().unwrap().proposals[0].status
    }
}

fn open(dir: &Path, id: &str) -> CompanionCore {
    CompanionCore::new(
        load_companion(dir, id).unwrap(),
        load_chat(dir, id).unwrap(),
    )
}

fn type_into(core: &mut CompanionCore, kind: CompanionDocKind, text: &str) {
    core.doc_mut(kind).editor_stale = false;
    assert!(core.doc_mut(kind).edit(text));
}

fn frontier(engine: FrontierEngine) -> BrainSpec {
    BrainSpec::Frontier {
        engine,
        model: None,
    }
}

// ── 提案 ────────────────────────────────────────────────────────────────────────────────────

#[test]
fn a_proposal_writes_only_after_accept_and_only_once() {
    let mut f = Fixture::new();
    let m = f.talk(PROPOSAL);
    let shown = &f.core.chat.messages.last().unwrap().content;
    assert_eq!(shown, "覚えておきますね。");
    assert_eq!(f.disk().memory.text, "", "押すまで書かない");

    f.accept(m).unwrap();
    f.accept(m).unwrap();
    assert_eq!(f.disk().memory.text, "- 締切は金曜\n", "二度押しで増えない");
    assert_eq!(f.status(), ProposalStatus::Applied);
    let doc = f.core.doc(CompanionDocKind::Memory);
    assert_eq!(doc.draft, "- 締切は金曜\n");
    assert!(!doc.is_dirty() && doc.editor_stale);
}

#[test]
fn a_dismissed_proposal_never_writes() {
    let mut f = Fixture::new();
    let m = f.talk(PROPOSAL);
    assert!(f.core.dismiss_proposal(m, 0));
    f.accept(m).unwrap();
    assert_eq!(f.disk().memory.text, "");
    assert_eq!(f.status(), ProposalStatus::Dismissed);
    assert!(!f.core.dismiss_proposal(m, 9));
}

#[test]
fn accepting_while_the_target_is_dirty_is_refused_and_stays_pending() {
    let mut f = Fixture::new();
    let m = f.talk(PROPOSAL);
    type_into(&mut f.core, CompanionDocKind::Memory, "書きかけ");
    assert!(f.accept(m).unwrap_err().contains("未保存"));
    assert_eq!(f.disk().memory.text, "");
    assert_eq!(f.status(), ProposalStatus::Pending);
    // もう 1 枚の下書きは妨げない
    f.core.doc_mut(CompanionDocKind::Memory).revert();
    type_into(&mut f.core, CompanionDocKind::Context, "別の下書き");
    f.accept(m).unwrap();
    assert_eq!(f.core.doc(CompanionDocKind::Context).draft, "別の下書き");
}

#[test]
fn a_rewrite_is_refused_after_the_file_moved_on() {
    let mut f = Fixture::new();
    let m = f.talk(
        "```bokka-proposal\n{\"target\":\"context\",\"mode\":\"replace\",\"content\":\"編集者\"}\n```",
    );
    assert_eq!(
        f.core.chat.messages.last().unwrap().content,
        PROPOSAL_ONLY_TEXT
    );
    save_context_md(f.dir.path(), &f.id, "人が書いた役割", None).unwrap();
    assert!(f.accept(m).is_err());
    assert_eq!(f.disk().context.text, "人が書いた役割");
    assert_eq!(f.status(), ProposalStatus::Pending);
}

#[test]
fn an_unrecorded_accept_writes_nothing_so_a_restart_cannot_double_it() {
    let mut f = Fixture::new();
    let m = f.talk(PROPOSAL);
    let refused = f
        .core
        .accept_proposal(f.dir.path(), m, 0, |_| Err("disk full".into()));
    assert!(refused.unwrap_err().contains("disk full"));
    assert_eq!(f.disk().memory.text, "");
    assert_eq!(f.status(), ProposalStatus::Pending);

    // 記録が確定した後なら、再起動しても復活しない
    f.accept(m).unwrap();
    f.core = open(f.dir.path(), &f.id);
    f.accept(m).unwrap();
    assert_eq!(f.disk().memory.text, "- 締切は金曜\n");
    assert_eq!(f.status(), ProposalStatus::Applied);
}

#[test]
fn a_brain_that_saw_only_part_of_the_file_cannot_rewrite_it() {
    let mut f = Fixture::new();
    let long = "古い記憶\n".repeat(2_000);
    save_memory_md(f.dir.path(), &f.id, &long, None).unwrap();
    let m = f.talk(
        "```bokka-proposal\n{\"target\":\"memory\",\"mode\":\"replace\",\"content\":\"要約\"}\n```",
    );
    assert!(f.accept(m).unwrap_err().contains("全文を読めていません"));
    assert_eq!(f.disk().memory.text, long);
    assert_eq!(f.status(), ProposalStatus::Pending);
    let on_disk = load_chat(f.dir.path(), &f.id).unwrap();
    assert_eq!(on_disk, f.core.chat, "断った提案は記録の上でも保留");
}

#[test]
fn opening_a_crlf_file_is_not_an_edit() {
    let mut f = Fixture::new();
    save_memory_md(f.dir.path(), &f.id, "一\r\n二\r\n", None).unwrap();
    f.core = open(f.dir.path(), &f.id);
    // editor は LF に揃えた本文を返してくる
    let doc = f.core.doc_mut(CompanionDocKind::Memory);
    doc.editor_stale = false;
    assert!(!doc.edit("一\n二\n"));
    assert!(!doc.is_dirty());
    save_memory_md(f.dir.path(), &f.id, "一\r\n二\r\n三\r\n", None).unwrap();
    let latest = f.disk();
    f.core.observe_disk(latest);
    let doc = f.core.doc(CompanionDocKind::Memory);
    assert!(doc.conflict.is_none());
    assert_eq!(doc.draft, "一\n二\n三\n");
    let m = f.talk(PROPOSAL);
    f.accept(m).unwrap();
    assert!(f.disk().memory.text.ends_with("- 締切は金曜\n"));
}

#[test]
fn proposals_survive_a_restart() {
    let mut f = Fixture::new();
    let m = f.talk(PROPOSAL);
    save_chat(f.dir.path(), &f.id, &f.core.chat).unwrap();
    f.core = open(f.dir.path(), &f.id);
    f.accept(m).unwrap();
    assert_eq!(f.disk().memory.text, "- 締切は金曜\n");
}

// ── 頭脳 ────────────────────────────────────────────────────────────────────────────────────

#[test]
fn switching_brain_carries_role_memory_and_talk_over() {
    let mut f = Fixture::new();
    save_context_md(f.dir.path(), &f.id, "役割: 編集者", None).unwrap();
    save_memory_md(f.dir.path(), &f.id, "- 締切は金曜", None).unwrap();
    f.talk("こんにちは");
    type_into(&mut f.core, CompanionDocKind::Context, "書きかけ");
    for brain in [
        frontier(FrontierEngine::Claude),
        frontier(FrontierEngine::Codex),
        BrainSpec::default(),
    ] {
        f.core.switch_brain(f.dir.path(), brain.clone()).unwrap();
        assert_eq!(f.disk().meta.brain, brain);
        assert_eq!(f.core.doc(CompanionDocKind::Context).draft, "書きかけ");
        let t = f.begin("続き");
        assert_eq!(t.brain, brain);
        assert!(t.system_prompt.contains("役割: 編集者"));
        assert!(t.system_prompt.contains("- 締切は金曜"));
        assert!(!t.system_prompt.contains("書きかけ"), "未保存は使わない");
        let turns = prompt_turns(&t.brain, &t.history);
        assert_eq!(turns[0], (BokkaChatRole::User, "やあ".into()));
        assert_eq!(turns[1], (BokkaChatRole::Assistant, "こんにちは".into()));
        assert_eq!(turns.last(), Some(&(BokkaChatRole::User, "続き".into())));
        assert!(
            f.core
                .switch_brain(f.dir.path(), BrainSpec::default())
                .is_err(),
            "応答中は切り替えない"
        );
        f.core.cancel_turn(2_000);
    }
}

#[test]
fn a_long_paste_does_not_wipe_the_talk() {
    for brain in [BrainSpec::default(), frontier(FrontierEngine::Claude)] {
        let mut f = Fixture::new();
        f.core.switch_brain(f.dir.path(), brain.clone()).unwrap();
        let long = |head: &str| format!("{head}{}", "あ".repeat(100_000));
        let t = f.begin(&long("貼った資料"));
        f.core.push_delta(t.generation, &"い".repeat(40_000));
        f.core.finish_turn(t.generation, None, 1_100);
        let latest = long("次の資料");
        let t = f.begin(&latest);
        let turns = prompt_turns(&brain, &t.history);
        assert_eq!(turns.len(), 3, "直近の往復が残る");
        assert!(turns[0].1.starts_with("貼った資料"));
        assert!(turns[1].1.starts_with('い'));
        assert_eq!(turns[2].1, latest, "最新の発言は縮めない");
        let past: usize = turns[..2].iter().map(|(_, t)| t.chars().count()).sum();
        assert!(past <= history_limit(&brain));
    }
}

#[test]
fn a_missing_cli_is_offered_only_while_it_is_the_current_brain() {
    let labels = |current: &BrainSpec, engines: &[FrontierEngine]| {
        brain_choices(current, engines)
            .into_iter()
            .map(|(_, l)| l)
            .collect::<Vec<_>>()
    };
    let local = BrainSpec::default();
    assert_eq!(labels(&local, &[]), ["Bokka ローカル"]);
    assert_eq!(
        labels(&local, &[FrontierEngine::Codex]),
        ["Bokka ローカル", "Codex"]
    );
    let claude = frontier(FrontierEngine::Claude);
    assert_eq!(labels(&claude, &[]), ["Bokka ローカル", "Claude（未検出）"]);
    assert!(
        brain_choices(&claude, &[])
            .iter()
            .any(|(b, _)| *b == claude)
    );
}

#[test]
fn local_models_keep_an_unloaded_choice_visible() {
    let some = |s: &str| Some(s.to_string());
    let detected = ["a".to_string()];
    assert_eq!(local_model_choices(None, &detected), [None, some("a")]);
    assert_eq!(local_model_choices(Some("a"), &detected).len(), 2);
    assert_eq!(
        local_model_choices(Some("b"), &detected),
        [None, some("a"), some("b")]
    );
}

// ── 編集 ────────────────────────────────────────────────────────────────────────────────────

#[test]
fn an_external_edit_is_taken_in_only_when_nothing_is_unsaved() {
    let mut f = Fixture::new();
    save_context_md(f.dir.path(), &f.id, "外部 1", None).unwrap();
    let latest = f.disk();
    f.core.observe_disk(latest);
    assert_eq!(f.core.doc(CompanionDocKind::Context).draft, "外部 1");

    type_into(&mut f.core, CompanionDocKind::Context, "自分の編集");
    save_context_md(f.dir.path(), &f.id, "外部 2", None).unwrap();
    // 保存を押しても、外部の版を黙って潰さない
    f.core
        .save_draft(f.dir.path(), CompanionDocKind::Context)
        .unwrap();
    assert_eq!(f.disk().context.text, "外部 2");
    let doc = f.core.doc_mut(CompanionDocKind::Context);
    assert_eq!(doc.draft, "自分の編集");
    assert!(doc.conflict.is_some());

    let mut theirs = doc.clone();
    theirs.revert();
    assert_eq!(theirs.draft, "外部 2");
    assert!(!theirs.is_dirty() && theirs.conflict.is_none());

    doc.keep_mine();
    f.core
        .save_draft(f.dir.path(), CompanionDocKind::Context)
        .unwrap();
    assert_eq!(f.disk().context.text, "自分の編集");
    assert!(!f.core.has_unsaved());
}

#[test]
fn a_late_editor_notification_does_not_undo_a_reload() {
    let mut doc = DocState::new(CompanionDoc::new("古い".into()));
    doc.editor_stale = false;
    doc.observe_disk(CompanionDoc::new("新しい".into()));
    assert!(
        !doc.edit("古い"),
        "差し替え前の editor の内容は編集ではない"
    );
    assert_eq!(doc.draft, "新しい");
    assert!(!doc.is_dirty());
}

#[test]
fn a_failed_save_keeps_the_draft() {
    let mut f = Fixture::new();
    type_into(&mut f.core, CompanionDocKind::Memory, "大事な下書き");
    delete_companion(f.dir.path(), &f.id).unwrap();
    assert!(
        f.core
            .save_draft(f.dir.path(), CompanionDocKind::Memory)
            .is_err()
    );
    assert_eq!(f.core.doc(CompanionDocKind::Memory).draft, "大事な下書き");
    assert!(f.core.has_unsaved());
}

// ── 会話 ────────────────────────────────────────────────────────────────────────────────────

#[test]
fn late_events_from_a_stopped_turn_are_ignored() {
    let mut f = Fixture::new();
    let t = f.begin("やあ");
    let saved = f.disk();
    assert!(
        f.core.begin_turn("二重", &saved, 1).is_none(),
        "応答中は送れない"
    );
    f.core.push_delta(t.generation, PROPOSAL);
    assert!(f.core.cancel_turn(1_200));
    let last = f.core.chat.messages.last().unwrap().clone();
    assert_eq!(last.error.as_deref(), Some(STOPPED_RESPONSE_MSG));
    assert!(
        last.proposals.is_empty(),
        "途中で止めた返事の提案は拾わない"
    );
    assert_eq!(last.content, PROPOSAL, "届いた分は本文に残す");

    assert!(!f.core.push_delta(t.generation, "遅刻"));
    assert!(!f.core.finish_turn(t.generation, None, 1_300));
    assert_eq!(f.core.chat.messages.last(), Some(&last));
    let next = f.begin("次");
    assert!(!f.core.finish_turn(t.generation, None, 1_400));
    assert!(f.core.is_generating());
    assert_ne!(next.generation, t.generation);
}

#[test]
fn blank_prompts_and_paused_companions_send_nothing() {
    let mut f = Fixture::new();
    let saved = f.disk();
    assert!(f.core.begin_turn(" \n", &saved, 1).is_none());
    f.core.meta.enabled = false;
    assert!(f.core.begin_turn("やあ", &saved, 1).is_none());
    assert!(f.core.chat.messages.is_empty());
}

#[test]
fn thinking_is_hidden_and_an_empty_reply_is_an_error() {
    let mut f = Fixture::new();
    f.talk("<think>内緒</think>はい");
    assert_eq!(f.core.chat.messages.last().unwrap().content, "はい");
    f.talk("<think>内緒</think>");
    let last = f.core.chat.messages.last().unwrap();
    assert_eq!(last.error.as_deref(), Some(EMPTY_RESPONSE_MSG));
    // フロンティアが `<think>` について話す時は本文
    f.core
        .switch_brain(f.dir.path(), frontier(FrontierEngine::Claude))
        .unwrap();
    let reply = "<think> は思考の区切りです";
    f.talk(reply);
    let last = f.core.chat.messages.last().unwrap();
    assert_eq!((last.content.as_str(), &last.error), (reply, &None));
}

#[test]
fn a_reply_cut_off_by_a_quit_is_marked_on_reopen() {
    let mut f = Fixture::new();
    f.begin("やあ");
    save_chat(f.dir.path(), &f.id, &f.core.chat).unwrap();
    let core = open(f.dir.path(), &f.id);
    assert!(!core.is_generating());
    assert_eq!(
        core.chat.messages.last().unwrap().error.as_deref(),
        Some(INTERRUPTED_ON_RESTART_MSG)
    );
}

// ── World Peek の行 ─────────────────────────────────────────────────────────────────────────

#[test]
fn rows_show_brain_badge_and_readiness() {
    let meta = |brain, enabled| CompanionEntry {
        id: "mina".into(),
        meta: Ok(CompanionMeta {
            id: "mina".into(),
            name: "ミナ".into(),
            brain,
            color: None,
            enabled,
            mixins: Vec::new(),
            schedules: Vec::new(),
        }),
    };
    let row = |e: &CompanionEntry, generating| {
        let r = companion_row(
            e,
            None,
            generating,
            &[FrontierEngine::Claude],
            PresenceState::Grace,
        );
        (r.label, r.badge, r.presence)
    };
    let name = || "ミナ".to_string();
    use PresenceState::{Grace, Offline, Online, Reconnecting};
    let local = meta(BrainSpec::default(), true);
    assert_eq!(row(&local, false), (name(), "local", Grace));
    assert_eq!(row(&local, true), (name(), "local", Reconnecting));
    let claude = meta(frontier(FrontierEngine::Claude), true);
    assert_eq!(row(&claude, false), (name(), "frontier", Online));
    let missing = meta(frontier(FrontierEngine::Agy), true);
    assert_eq!(row(&missing, false), (name(), "frontier", Offline));
    let paused = meta(BrainSpec::default(), false);
    assert_eq!(row(&paused, false), (name(), "local", Offline));
    let broken = CompanionEntry {
        id: "mina".into(),
        meta: Err("理由".into()),
    };
    assert_eq!(row(&broken, false), ("mina".into(), "破損", Offline));
}

#[test]
fn proposal_record_targets_the_revision_the_brain_read() {
    let mut f = Fixture::new();
    save_memory_md(f.dir.path(), &f.id, "既にある記憶", None).unwrap();
    let read = f.disk().memory.revision;
    f.talk(PROPOSAL);
    let record = f.core.chat.messages.last().unwrap().proposals[0].clone();
    assert_eq!(record.base_revision, Some(read));
    assert_eq!(
        record.proposal,
        ContextProposal {
            target: CompanionDocKind::Memory,
            mode: ProposalMode::Append,
            content: "- 締切は金曜".into(),
            reason: None,
        }
    );
}

// ── 予定 ────────────────────────────────────────────────────────────────────────────────────

/// 予定を 1 つ足し、daemon 役として 1 回走らせる。
fn run_schedule(f: &Fixture, reply: &str) {
    use vp_bokka::schedule::{claim_next, finish_run};
    let now = Local::now();
    let spec = ScheduleSpec::Every { minutes: 30 };
    let sid = add_schedule(f.dir.path(), &f.id, spec, "進み具合は？", &now)
        .unwrap()
        .id;
    request_run(f.dir.path(), &f.id, &sid).unwrap();
    let mut tried = std::collections::BTreeSet::new();
    let claim = claim_next(f.dir.path(), &f.id, &mut tried, &now)
        .unwrap()
        .unwrap();
    let (reply, proposals) = finalize_reply(reply, &ReadRevisions::default()).unwrap();
    let exchange = vp_bokka::companions::ScheduledExchange {
        schedule_id: sid,
        prompt: "進み具合は？".into(),
        reply,
        proposals,
        brain: Some("Claude".into()),
        now_ms: now_epoch_ms(),
        elapsed_ms: 10,
    };
    finish_run(f.dir.path(), &claim, Ok(exchange), &now).unwrap();
}

#[test]
fn a_scheduled_reply_joins_without_touching_drafts_or_the_running_turn() {
    let mut f = Fixture::new();
    type_into(&mut f.core, CompanionDocKind::Context, "書きかけの役割");
    let t = f.begin("話している途中");
    f.core.push_delta(t.generation, "答えの");
    run_schedule(&f, PROPOSAL);

    let disk = load_chat(f.dir.path(), &f.id).unwrap();
    assert!(f.core.absorb_scheduled(&disk));
    assert!(!f.core.absorb_scheduled(&disk), "二度は足さない");
    assert!(f.core.is_generating());
    f.core.push_delta(t.generation, "続き");
    assert!(f.core.finish_turn(t.generation, None, 2_000));
    assert_eq!(
        f.core.doc(CompanionDocKind::Context).draft,
        "書きかけの役割"
    );

    save_chat(f.dir.path(), &f.id, &f.core.chat).unwrap();
    let texts: Vec<String> = load_chat(f.dir.path(), &f.id)
        .unwrap()
        .messages
        .into_iter()
        .map(|m| m.content)
        .collect();
    assert_eq!(
        texts,
        [
            "話している途中",
            "答えの続き",
            "進み具合は？",
            "覚えておきますね。"
        ]
    );

    // 提案カードは人が押すまで何も書かない
    assert_eq!(f.status(), ProposalStatus::Pending);
    assert_eq!(f.disk().memory.text, "");
    let m = f.core.chat.messages.last().unwrap().id;
    f.accept(m).unwrap();
    assert_eq!(f.disk().memory.text, "- 締切は金曜\n");
    // 次の発言は、予定の番号帯に入らない
    f.begin("次");
    let ids: std::collections::BTreeSet<u64> = f.core.chat.messages.iter().map(|m| m.id).collect();
    assert_eq!(ids.len(), f.core.chat.messages.len());
}

#[test]
fn a_snapshot_reads_only_chats_that_changed() {
    let f = Fixture::new();
    let read = |seen| read_snapshot(0, f.dir.path(), &[(f.id.clone(), seen)]).unwrap();
    assert!(read(None).chats.is_empty(), "まだ会話が無い");
    run_schedule(&f, "順調です");
    let snap = read(None);
    assert!(snap.states[&f.id].unread);
    let (_, stamp, chat) = &snap.chats[0];
    assert_eq!(chat.messages.len(), 2);
    assert!(read(*stamp).chats.is_empty());
}

#[test]
fn a_snapshot_from_before_an_operation_is_dropped_whole() {
    let f = Fixture::new();
    run_schedule(&f, "前の Mina の返事");
    let read = || read_snapshot(3, f.dir.path(), &[(f.id.clone(), None)]).unwrap();
    assert_eq!(read().chats.len(), 1);
    assert!(read().if_current(3).is_some());
    assert!(
        read().if_current(4).is_none(),
        "削除や作り直しをまたいだ会話は使わない"
    );
}

#[test]
fn rows_carry_unread_and_a_quiet_schedule_mark() {
    let f = Fixture::new();
    let row = || {
        let snap = read_snapshot(0, f.dir.path(), &[]).unwrap();
        let state = snap.states.get(&f.id);
        let r = companion_row(&snap.entries[0], state, false, &[], PresenceState::Online);
        (r.unread, r.schedule)
    };
    assert_eq!(row(), (false, None));
    run_schedule(&f, "順調です");
    assert_eq!(row(), (true, Some("予定")));
    let seen = load_chat(f.dir.path(), &f.id).unwrap().last_scheduled_id();
    assert!(clear_unread(f.dir.path(), &f.id, seen).unwrap());
    assert_eq!(row(), (false, Some("予定")));
    let sid = f.disk().meta.schedules[0].id.clone();
    set_schedule_enabled(f.dir.path(), &f.id, &sid, false, &Local::now()).unwrap();
    assert_eq!(row(), (false, None));

    let mut state = ScheduleState::default();
    state.runs.entry(sid).or_default().last_status = Some(RunStatus::Error);
    let mut meta = f.disk().meta;
    assert_eq!(schedule_mark(&meta, Some(&state)), None);
    meta.schedules[0].enabled = true;
    assert_eq!(schedule_mark(&meta, Some(&state)), Some("予定失敗"));
    // 失敗した once は、自動で OFF になった後も気づける
    meta.schedules[0].enabled = false;
    meta.schedules[0].spec = ScheduleKind::Once.parse("2027-01-01 08:00").unwrap();
    assert_eq!(schedule_mark(&meta, Some(&state)), Some("予定失敗"));
    meta.enabled = false;
    assert_eq!(schedule_mark(&meta, Some(&state)), None);
}

#[test]
fn schedule_rows_tell_what_happens_next() {
    let f = Fixture::new();
    let now = Local::now();
    let spec = ScheduleSpec::Every { minutes: 30 };
    let s = add_schedule(f.dir.path(), &f.id, spec, "p", &now).unwrap();
    // daemon がまだ見ていなくても、次回は出せる
    let row = schedule_row(&s, None, false, &now);
    assert!(row.status.starts_with("次回 ") && !row.busy && row.last.is_none());
    assert_eq!(schedule_row(&s, None, true, &now).status, "休止中");

    request_run(f.dir.path(), &f.id, &s.id).unwrap();
    let mut state = read_schedule_state(f.dir.path(), &f.id).unwrap();
    let row = schedule_row(&s, Some(&state), false, &now);
    assert!(row.busy && row.status.contains("順番待ち"));

    let run = state.runs.get_mut(&s.id).unwrap();
    run.run_requested = false;
    run.last_status = Some(RunStatus::Error);
    run.last_error = Some("接続できません".into());
    run.last_run_at = Some(now.with_timezone(&chrono::Utc));
    run.run_count_today = 3;
    state.day = Some(now.date_naive());
    let row = schedule_row(&s, Some(&state), false, &now);
    let last = row.last.unwrap();
    assert!(
        last.contains("失敗") && last.contains("今日 3 回"),
        "{last}"
    );
    assert_eq!(row.error.as_deref(), Some("接続できません"));
    // 日付が変わったら、昨日の回数は出さない
    let tomorrow = now + chrono::Duration::days(1);
    let row = schedule_row(&s, Some(&state), false, &tomorrow);
    assert!(row.last.unwrap().contains("今日 0 回"));

    let off = Schedule {
        enabled: false,
        ..s
    };
    assert_eq!(schedule_row(&off, Some(&state), false, &now).status, "OFF");
}

#[test]
fn the_form_accepts_everyday_writing() {
    let at = |h, m| NaiveTime::from_hms_opt(h, m, 0).unwrap();
    for raw in ["08:00", "8:00", " ８：００ "] {
        let spec = ScheduleSpec::Daily { at: at(8, 0) };
        assert_eq!(ScheduleKind::Daily.parse(raw), Ok(spec), "{raw}");
    }
    for raw in ["5", "５分", "5 分"] {
        let spec = ScheduleSpec::Every { minutes: 5 };
        assert_eq!(ScheduleKind::Every.parse(raw), Ok(spec), "{raw}");
    }
    let day = chrono::NaiveDate::from_ymd_opt(2027, 1, 2).unwrap();
    for raw in ["2027-01-02 08:30", "2027-01-02T08:30", "2027/1/2 8:30"] {
        let spec = ScheduleSpec::Once {
            at: day.and_time(at(8, 30)),
        };
        assert_eq!(ScheduleKind::Once.parse(raw), Ok(spec), "{raw}");
    }
    for (kind, raw) in [
        (ScheduleKind::Daily, "25:00"),
        (ScheduleKind::Daily, ""),
        (ScheduleKind::Every, "-5"),
        (ScheduleKind::Once, "2027-02-30 08:00"),
    ] {
        assert!(kind.parse(raw).is_err(), "{raw}");
    }
}

#[test]
fn only_outside_brains_warn_about_sending_and_cost() {
    assert_eq!(schedule_warning(&BrainSpec::default()), None);
    let w = schedule_warning(&frontier(FrontierEngine::Codex)).unwrap();
    for needle in ["Codex", "MEMORY.md", "料金", "24 回"] {
        assert!(w.contains(needle), "{needle}");
    }
}
