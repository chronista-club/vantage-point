use super::*;

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn proposal(target: CompanionDocKind, mode: ProposalMode, content: &str) -> ContextProposal {
    ContextProposal {
        target,
        mode,
        content: content.to_string(),
        reason: None,
    }
}

fn message(id: u64, content: &str) -> CompanionMessage {
    CompanionMessage {
        id,
        role: CompanionRole::User,
        content: content.to_string(),
        created_at_ms: id,
        brain: None,
        elapsed_ms: None,
        error: None,
        proposals: Vec::new(),
        schedule: None,
    }
}

// ── ID ──────────────────────────────────────────────────────────────────────────────────────

#[test]
fn companion_id_accepts_only_the_safe_alphabet() {
    let max = "a".repeat(MAX_ID_LEN);
    for ok in ["a", "0", "mina", "mina-2", "a--b", max.as_str()] {
        assert!(validate_companion_id(ok).is_ok(), "{ok}");
    }
    let long = "a".repeat(MAX_ID_LEN + 1);
    for bad in [
        "",
        "-a",
        "Mina",
        "a_b",
        "a.b",
        "..",
        ".",
        "a/b",
        "a\\b",
        "../x",
        "a b",
        "ミナ",
        "a\0",
        "con",
        "com1",
        "lpt9",
        long.as_str(),
    ] {
        assert!(validate_companion_id(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn every_entry_point_rejects_traversal_ids() {
    let d = tmp();
    create_companion(d.path(), "Mina", BrainSpec::default()).unwrap();
    fs::write(d.path().join("CONTEXT.md"), "outside").unwrap();
    let p = proposal(CompanionDocKind::Context, ProposalMode::Append, "x");
    for id in ["..", "../..", "mina/..", "/tmp"] {
        assert!(load_companion(d.path(), id).is_err());
        assert!(save_context_md(d.path(), id, "x", None).is_err());
        assert!(save_memory_md(d.path(), id, "x", None).is_err());
        assert!(set_brain(d.path(), id, BrainSpec::default()).is_err());
        assert!(apply_proposal(d.path(), id, &p, None).is_err());
        assert!(load_chat(d.path(), id).is_err());
        assert!(save_chat(d.path(), id, &CompanionChat::default()).is_err());
        assert!(delete_companion(d.path(), id).is_err());
    }
    assert_eq!(
        fs::read_to_string(d.path().join("CONTEXT.md")).unwrap(),
        "outside"
    );
}

// ── CRUD ────────────────────────────────────────────────────────────────────────────────────

#[test]
fn a_name_is_enough_to_create_and_ids_never_collide() {
    let d = tmp();
    assert!(list_companions(d.path()).unwrap().is_empty());

    let ids: Vec<String> = ["Mina Bot", "mina bot", "ミナ", "そら", "con"]
        .iter()
        .map(|n| {
            create_companion(d.path(), n, BrainSpec::default())
                .unwrap()
                .id
        })
        .collect();
    assert_eq!(
        ids,
        ["mina-bot", "mina-bot-2", "bokka", "bokka-2", "bokka-3"]
    );

    let listed = list_companions(d.path()).unwrap();
    assert_eq!(listed.len(), 5);
    let c = load_companion(d.path(), "bokka").unwrap();
    assert_eq!(c.meta.name, "ミナ");
    assert!(c.meta.enabled);
    assert_eq!(c.context.text, "");
    assert_eq!(c.memory.text, "");
}

#[test]
fn an_id_still_open_elsewhere_is_not_reused() {
    let d = tmp();
    let brain = BrainSpec::default;
    let m = create_companion_avoiding(d.path(), "Mina", brain(), |id| id == "mina").unwrap();
    assert_eq!(m.id, "mina-2");
    assert!(!companions_root(d.path()).join("mina").exists());
}

#[test]
fn a_very_long_name_still_leaves_room_for_the_suffix() {
    let d = tmp();
    let name = "a".repeat(MAX_NAME_CHARS);
    for _ in 0..12 {
        let m = create_companion(d.path(), &name, BrainSpec::default()).unwrap();
        assert!(m.id.len() <= MAX_ID_LEN);
    }
}

#[test]
fn invalid_input_creates_nothing_on_disk() {
    let d = tmp();
    let too_long = "あ".repeat(MAX_NAME_CHARS + 1);
    for name in ["", "   ", "a\nb", too_long.as_str()] {
        assert!(create_companion(d.path(), name, BrainSpec::default()).is_err());
    }
    let flag_like = BrainSpec::Frontier {
        engine: FrontierEngine::Claude,
        model: Some("--dangerously-skip-permissions".into()),
    };
    assert!(create_companion(d.path(), "ok", flag_like).is_err());
    assert!(!companions_root(d.path()).exists());
}

#[test]
fn delete_removes_only_the_target_even_when_its_meta_is_broken() {
    let d = tmp();
    create_companion(d.path(), "a", BrainSpec::default()).unwrap();
    create_companion(d.path(), "b", BrainSpec::default()).unwrap();
    fs::write(companions_root(d.path()).join("a/bokka.kdl"), "{{{").unwrap();
    delete_companion(d.path(), "a").unwrap();
    assert!(matches!(
        delete_companion(d.path(), "a"),
        Err(BokkaError::CompanionNotFound { .. })
    ));
    assert!(load_companion(d.path(), "b").is_ok());
}

#[test]
fn saving_after_delete_does_not_resurrect_the_directory() {
    let d = tmp();
    create_companion(d.path(), "a", BrainSpec::default()).unwrap();
    delete_companion(d.path(), "a").unwrap();
    assert!(save_chat(d.path(), "a", &CompanionChat::default()).is_err());
    assert!(save_context_md(d.path(), "a", "x", None).is_err());
    assert!(!companions_root(d.path()).join("a").exists());
}

#[test]
fn writes_leave_no_temp_files() {
    let d = tmp();
    create_companion(d.path(), "a", BrainSpec::default()).unwrap();
    save_context_md(d.path(), "a", "役割", None).unwrap();
    save_chat(d.path(), "a", &CompanionChat::default()).unwrap();
    let mut names: Vec<String> = fs::read_dir(companions_root(d.path()).join("a"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["CONTEXT.md", "MEMORY.md", "bokka.kdl", "chat.json"]);
}

// ── bokka.kdl ───────────────────────────────────────────────────────────────────────────────

#[test]
fn meta_roundtrips_every_brain_and_the_mixin_slot() {
    let d = tmp();
    let mut meta = create_companion(d.path(), "Mina \"M\"", BrainSpec::default()).unwrap();
    meta.color = Some("#88aaff".into());
    meta.enabled = false;
    meta.mixins = vec![
        ContextMixinSpec {
            kind: "creo-atlas".into(),
            source: Some("vantage-point".into()),
        },
        ContextMixinSpec {
            kind: "agents-md".into(),
            source: None,
        },
    ];
    let mut brains = vec![
        BrainSpec::Local { model: None },
        BrainSpec::Local {
            model: Some("Unigohan/Way-sft-plamo-3-8b-chat-GGUF".into()),
        },
    ];
    for engine in FrontierEngine::ALL {
        for model in [None, Some("opus[1m]".to_string())] {
            brains.push(BrainSpec::Frontier { engine, model });
        }
    }
    for brain in brains {
        meta.brain = brain;
        save_meta(d.path(), &meta).unwrap();
        assert_eq!(load_companion(d.path(), &meta.id).unwrap().meta, meta);
    }
}

#[test]
fn switching_brain_keeps_role_memory_and_hand_edited_fields() {
    let d = tmp();
    let id = create_companion(d.path(), "a", BrainSpec::default())
        .unwrap()
        .id;
    save_context_md(d.path(), &id, "役割: 編集者", None).unwrap();
    save_memory_md(d.path(), &id, "- 月曜は休み", None).unwrap();
    // 開いている間に人が bokka.kdl を直していても、頭脳の切替で巻き戻さない。
    fs::write(
        companions_root(d.path()).join("a/bokka.kdl"),
        "id \"a\"\nname \"改名\"\nmixin \"creo-atlas\" source=\"x\"\n",
    )
    .unwrap();
    let brain = BrainSpec::Frontier {
        engine: FrontierEngine::Codex,
        model: None,
    };
    set_brain(d.path(), &id, brain.clone()).unwrap();
    let c = load_companion(d.path(), &id).unwrap();
    assert_eq!(c.meta.brain, brain);
    assert_eq!(c.meta.name, "改名");
    assert_eq!(c.meta.mixins.len(), 1);
    assert_eq!(c.context.text, "役割: 編集者");
    assert_eq!(c.memory.text, "- 月曜は休み");
}

#[test]
fn broken_meta_is_listed_with_a_reason() {
    let d = tmp();
    create_companion(d.path(), "ok", BrainSpec::default()).unwrap();
    for (id, kdl) in [
        ("x1", "name {{{"),
        ("x2", "id \"other\"\nname \"n\""),
        ("x3", "brain \"cloud\""),
        ("x4", "brain \"frontier\" engine=\"gpt\""),
        ("x5", "brain \"frontier\" engine=\"claude\" model=\"--x\""),
    ] {
        let dir = companions_root(d.path()).join(id);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(META_FILE), kdl).unwrap();
    }
    fs::create_dir(companions_root(d.path()).join("empty")).unwrap();
    fs::write(companions_root(d.path()).join("file"), "").unwrap();
    let listed = list_companions(d.path()).unwrap();
    let broken: Vec<&str> = listed
        .iter()
        .filter(|e| e.meta.is_err())
        .map(|e| e.id.as_str())
        .collect();
    assert_eq!(broken, ["empty", "x1", "x2", "x3", "x4", "x5"]);
    assert_eq!(listed.len(), 7);
}

#[test]
fn minimal_hand_written_meta_gets_defaults() {
    let m = CompanionMeta::parse_kdl("", "mina").unwrap();
    assert_eq!(m.name, "mina");
    assert_eq!(m.brain, BrainSpec::Local { model: None });
    assert!(m.enabled);
}

// ── symlink ─────────────────────────────────────────────────────────────────────────────────

#[cfg(unix)]
#[test]
fn symlinks_are_refused_at_every_level() {
    use std::os::unix::fs::symlink;
    let outside = tmp();
    fs::write(outside.path().join("secret"), "secret").unwrap();

    // ファイル
    let d = tmp();
    create_companion(d.path(), "a", BrainSpec::default()).unwrap();
    let dir = companions_root(d.path()).join("a");
    for file in [CONTEXT_FILE, MEMORY_FILE, CHAT_FILE] {
        let _ = fs::remove_file(dir.join(file));
        symlink(outside.path().join("secret"), dir.join(file)).unwrap();
    }
    assert!(load_companion(d.path(), "a").is_err());
    assert!(save_context_md(d.path(), "a", "x", None).is_err());
    assert!(save_memory_md(d.path(), "a", "x", None).is_err());
    assert!(load_chat(d.path(), "a").is_err());
    assert!(save_chat(d.path(), "a", &CompanionChat::default()).is_err());

    // 保存用の一時ファイル（名前は pid と連番で予測できる）
    fs::remove_file(dir.join(CONTEXT_FILE)).unwrap();
    let next: u64 = {
        let probe = dir.join("probe");
        atomic_write_bytes(&probe, b"").unwrap();
        fs::remove_file(probe).unwrap();
        crate::store::next_tmp_seq()
    };
    let planted: Vec<_> = (next..next + 4)
        .map(|n| dir.join(format!(".{CONTEXT_FILE}.{}.{n}.tmp", std::process::id())))
        .collect();
    for at in &planted {
        symlink(outside.path().join("secret"), at).unwrap();
    }
    save_context_md(d.path(), "a", "役割", None).unwrap();
    assert_eq!(fs::read_to_string(dir.join(CONTEXT_FILE)).unwrap(), "役割");
    assert!(
        planted.iter().all(|p| p.is_symlink()),
        "他人の物には触らない"
    );

    // companion ディレクトリ
    symlink(outside.path(), companions_root(d.path()).join("link")).unwrap();
    assert!(load_companion(d.path(), "link").is_err());
    assert!(delete_companion(d.path(), "link").is_err());
    assert!(
        list_companions(d.path())
            .unwrap()
            .iter()
            .all(|e| e.id != "link")
    );

    // 中に外向きリンクを持つ companion を消しても、リンク先は残る
    delete_companion(d.path(), "a").unwrap();
    assert_eq!(
        fs::read_to_string(outside.path().join("secret")).unwrap(),
        "secret"
    );

    // companions root と bokka
    for link in ["bokka", "bokka/companions"] {
        let d = tmp();
        let at = d.path().join(link);
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        symlink(outside.path(), &at).unwrap();
        assert!(
            create_companion(d.path(), "a", BrainSpec::default()).is_err(),
            "{link}"
        );
        assert!(list_companions(d.path()).is_err(), "{link}");
    }
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);

    // data_dir 自体の symlink はユーザーの置き方なので使える
    let real = tmp();
    let holder = tmp();
    symlink(real.path(), holder.path().join("data")).unwrap();
    let data = holder.path().join("data");
    create_companion(&data, "a", BrainSpec::default()).unwrap();
    assert!(load_companion(&data, "a").is_ok());
}

// ── CONTEXT.md / MEMORY.md ──────────────────────────────────────────────────────────────────

#[test]
fn a_stale_save_is_refused_and_keeps_the_external_edit() {
    let d = tmp();
    create_companion(d.path(), "a", BrainSpec::default()).unwrap();
    let read = load_companion(d.path(), "a").unwrap().context;
    let path = companions_root(d.path()).join("a/CONTEXT.md");
    fs::write(&path, "外部の編集").unwrap();
    assert!(matches!(
        save_context_md(d.path(), "a", "自分の編集", Some(&read.revision)),
        Err(BokkaError::CompanionConflict { .. })
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), "外部の編集");

    let latest = load_doc(d.path(), "a", CompanionDocKind::Context).unwrap();
    let saved = save_context_md(d.path(), "a", "自分の編集", Some(&latest.revision)).unwrap();
    assert_eq!(
        load_doc(d.path(), "a", CompanionDocKind::Context).unwrap(),
        saved
    );
}

#[test]
fn oversized_and_non_utf8_docs_are_errors_not_silent_loss() {
    let d = tmp();
    create_companion(d.path(), "a", BrainSpec::default()).unwrap();
    let max = usize::try_from(MAX_DOC_BYTES).unwrap();
    assert!(save_context_md(d.path(), "a", &"a".repeat(max), None).is_ok());
    assert!(save_context_md(d.path(), "a", &"a".repeat(max + 1), None).is_err());
    let path = companions_root(d.path()).join("a/MEMORY.md");
    fs::write(&path, vec![b'a'; max + 1]).unwrap();
    assert!(load_companion(d.path(), "a").is_err());
    fs::write(&path, [0xff, 0xfe]).unwrap();
    assert!(load_companion(d.path(), "a").is_err());
}

// ── 提案の反映 ──────────────────────────────────────────────────────────────────────────────

#[test]
fn append_lands_after_the_latest_text_and_replace_needs_the_base() {
    let d = tmp();
    create_companion(d.path(), "a", BrainSpec::default()).unwrap();
    let base = load_companion(d.path(), "a").unwrap().memory.revision;
    let p = proposal(CompanionDocKind::Memory, ProposalMode::Append, "- 1 つ目\n");
    assert_eq!(
        apply_proposal(d.path(), "a", &p, Some(&base)).unwrap().text,
        "- 1 つ目\n"
    );
    // 提案が出た後に人が編集していても、追記は編集を残して足す。
    save_memory_md(d.path(), "a", "人の編集\n\n\n", None).unwrap();
    let p = proposal(CompanionDocKind::Memory, ProposalMode::Append, "- 2 つ目");
    assert_eq!(
        apply_proposal(d.path(), "a", &p, Some(&base)).unwrap().text,
        "人の編集\n\n- 2 つ目\n"
    );
    assert_eq!(
        load_companion(d.path(), "a").unwrap().context.text,
        "",
        "もう 1 枚には触らない"
    );

    let p = proposal(CompanionDocKind::Memory, ProposalMode::Replace, "書き直し");
    assert!(matches!(
        apply_proposal(d.path(), "a", &p, Some(&base)),
        Err(BokkaError::CompanionConflict { .. })
    ));
    let now = load_companion(d.path(), "a").unwrap().memory.revision;
    assert_eq!(
        apply_proposal(d.path(), "a", &p, Some(&now)).unwrap().text,
        "書き直し\n"
    );
}

#[test]
fn a_rewrite_by_a_brain_that_read_only_part_is_refused() {
    let d = tmp();
    create_companion(d.path(), "a", BrainSpec::default()).unwrap();
    save_memory_md(d.path(), "a", "古い記憶", None).unwrap();
    let p = proposal(CompanionDocKind::Memory, ProposalMode::Replace, "x");
    assert!(matches!(
        apply_proposal(d.path(), "a", &p, None),
        Err(BokkaError::CompanionPartialRead { .. })
    ));
    let p = proposal(CompanionDocKind::Memory, ProposalMode::Append, "x");
    assert!(apply_proposal(d.path(), "a", &p, None).is_ok());
}

#[test]
fn fits_in_prompt_agrees_with_the_built_prompt() {
    for brain in [
        BrainSpec::default(),
        BrainSpec::Frontier {
            engine: FrontierEngine::Agy,
            model: None,
        },
    ] {
        let limit = prompt_doc_limit(&brain);
        for (len, fits) in [(limit, true), (limit + 1, false)] {
            let text = format!("{}\n", "あ".repeat(len));
            assert_eq!(fits_in_prompt(&brain, &text), fits);
            let p = build_companion_system_prompt(&meta(brain.clone()), "", &text);
            assert!(!p.contains(&"あ".repeat(limit + 1)));
            assert_eq!(p.contains(&format!("{OMITTED}\nあ")), !fits);
        }
    }
}

#[test]
fn a_proposal_that_overflows_the_file_is_refused() {
    let d = tmp();
    create_companion(d.path(), "a", BrainSpec::default()).unwrap();
    let full = "a".repeat(usize::try_from(MAX_DOC_BYTES).unwrap());
    save_memory_md(d.path(), "a", &full, None).unwrap();
    let p = proposal(CompanionDocKind::Memory, ProposalMode::Append, "x");
    assert!(apply_proposal(d.path(), "a", &p, None).is_err());
    assert_eq!(load_companion(d.path(), "a").unwrap().memory.text, full);
}

// ── 提案パーサー ────────────────────────────────────────────────────────────────────────────

fn block(json: &str) -> String {
    format!("```bokka-proposal\n{json}\n```")
}

#[test]
fn valid_blocks_are_lifted_out_of_the_text() {
    let text = format!(
        "了解です。\n\n{}\n\n続きも話しましょう。\n{}\n",
        block(r#"{"target":"memory","content":"- 締切は金曜\n- 会議は 10 時","reason":" 約束 "}"#),
        block(r#"{"target":"context","mode":"replace","content":"編集者"}"#),
    );
    let (clean, got) = parse_proposals(&text);
    assert_eq!(clean, "了解です。\n\n\n続きも話しましょう。");
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].target, CompanionDocKind::Memory);
    assert_eq!(got[0].mode, ProposalMode::Append, "mode 省略は追記");
    assert_eq!(got[0].content, "- 締切は金曜\n- 会議は 10 時");
    assert_eq!(got[0].reason.as_deref(), Some("約束"));
    assert_eq!(got[1].mode, ProposalMode::Replace);
}

#[test]
fn crlf_and_missing_final_newline_are_accepted() {
    let (clean, got) = parse_proposals(
        "はい\r\n```bokka-proposal\r\n{\"target\":\"memory\",\"content\":\"x\"}\r\n```",
    );
    assert_eq!((clean.as_str(), got.len()), ("はい", 1));
}

#[test]
fn unusable_blocks_leave_the_text_byte_for_byte() {
    let huge = "あ".repeat(MAX_PROPOSAL_CHARS + 1);
    let cases = [
        String::new(),
        "  普通の返事 \n".to_string(),
        block("not json"),
        block(r#"{"target":"AGENTS.md","content":"x"}"#),
        block(r#"{"target":"../../etc/passwd","content":"x"}"#),
        block(r#"{"target":"memory","mode":"delete","content":"x"}"#),
        block(r#"{"target":"memory"}"#),
        block(r#"{"target":"memory","content":"  \n "}"#),
        block(r#"{"target":"memory","content":42}"#),
        block(r#"[{"target":"memory","content":"x"}]"#),
        block(&format!(r#"{{"target":"memory","content":"{huge}"}}"#)),
        block(&" ".repeat(200_000)),
        "```bokka-proposal\n{\"target\":\"memory\",\"content\":\"x\"}\n".to_string(),
        "```bokka-proposal".to_string(),
        "```bokka-proposals\n{\"target\":\"memory\",\"content\":\"x\"}\n```".to_string(),
        "    ```bokka-proposal\n    {\"target\":\"memory\",\"content\":\"x\"}\n    ```".to_string(),
    ];
    for text in cases {
        let (clean, got) = parse_proposals(&text);
        let head: String = text.chars().take(80).collect();
        assert!(got.is_empty(), "{head}");
        assert_eq!(clean, text, "{head}");
    }
}

#[test]
fn a_bad_block_does_not_hide_a_good_one() {
    let bad = block("oops");
    let good = block(r#"{"target":"memory","content":"x"}"#);
    let (clean, got) = parse_proposals(&format!("{bad}\n{good}"));
    assert_eq!((clean, got.len()), (bad, 1));
}

#[test]
fn an_example_inside_another_fence_is_not_a_proposal() {
    let inner = block(r#"{"target":"memory","content":"x"}"#);
    for text in [
        format!("````md\n{inner}\n````"),
        format!("~~~\n{inner}\n~~~"),
    ] {
        assert_eq!(parse_proposals(&text), (text.clone(), Vec::new()));
    }
}

#[test]
fn content_at_the_limit_passes_and_extra_proposals_stay_in_the_text() {
    let max = "あ".repeat(MAX_PROPOSAL_CHARS);
    let (_, got) = parse_proposals(&block(&format!(
        r#"{{"target":"memory","content":"{max}"}}"#
    )));
    assert_eq!(got.len(), 1);

    let one = block(r#"{"target":"memory","content":"x"}"#);
    let many = vec![one.clone(); MAX_PROPOSALS + 1].join("\n");
    let (clean, got) = parse_proposals(&many);
    assert_eq!(got.len(), MAX_PROPOSALS);
    assert_eq!(clean, one);
}

#[test]
fn streaming_view_never_flashes_half_written_json() {
    let full = format!(
        "覚えておきますか？\n{}\nどうでしょう",
        block(r#"{"target":"memory","content":"x"}"#)
    );
    for (i, _) in full.char_indices() {
        let shown = visible_streaming_text(&full[..i]);
        assert!(!shown.contains("target"), "{shown:?}");
    }
    assert_eq!(
        visible_streaming_text(&full),
        "覚えておきますか？\nどうでしょう"
    );
}

// ── 会話履歴 ────────────────────────────────────────────────────────────────────────────────

#[test]
fn chat_roundtrips_with_proposal_state() {
    let d = tmp();
    create_companion(d.path(), "a", BrainSpec::default()).unwrap();
    assert_eq!(load_chat(d.path(), "a").unwrap(), CompanionChat::default());
    let mut m = message(1, "はい");
    m.role = CompanionRole::Assistant;
    m.brain = Some("Claude".into());
    m.proposals = vec![ProposalRecord {
        proposal: proposal(CompanionDocKind::Context, ProposalMode::Replace, "x"),
        status: ProposalStatus::Dismissed,
        base_revision: Some("rev".into()),
    }];
    let chat = CompanionChat { messages: vec![m] };
    save_chat(d.path(), "a", &chat).unwrap();
    assert_eq!(load_chat(d.path(), "a").unwrap(), chat);
}

#[test]
fn corrupt_or_huge_chat_starts_empty_but_is_kept_aside() {
    let d = tmp();
    create_companion(d.path(), "a", BrainSpec::default()).unwrap();
    let dir = companions_root(d.path()).join("a");
    let huge = vec![b' '; usize::try_from(MAX_CHAT_BYTES).unwrap() + 1];
    for bytes in [b"{ broken".to_vec(), huge] {
        fs::write(dir.join(CHAT_FILE), &bytes).unwrap();
        assert!(load_chat(d.path(), "a").unwrap().messages.is_empty());
        assert_eq!(fs::read(dir.join(CORRUPT_CHAT_FILE)).unwrap(), bytes);
        assert!(!dir.join(CHAT_FILE).exists());
    }
}

#[test]
fn chat_drops_the_oldest_messages_to_fit() {
    let chat = CompanionChat {
        messages: (0..10).map(|i| message(i, &"x".repeat(100))).collect(),
    };
    let decode = |b: Vec<u8>| {
        serde_json::from_slice::<CompanionChat>(&b)
            .unwrap()
            .messages
    };
    let by_count = decode(encode_chat_within(&chat, 3, 1 << 20).unwrap());
    assert_eq!(by_count.iter().map(|m| m.id).collect::<Vec<_>>(), [7, 8, 9]);
    let by_size = decode(encode_chat_within(&chat, 100, 800).unwrap());
    assert!(!by_size.is_empty() && by_size.len() < 10);
    assert_eq!(by_size.last().unwrap().id, 9, "最新は残る");
    assert!(encode_chat_within(&chat, 100, 50).is_err());
}

// ── system prompt ───────────────────────────────────────────────────────────────────────────

fn meta(brain: BrainSpec) -> CompanionMeta {
    CompanionMeta {
        id: "mina".into(),
        name: "ミナ".into(),
        brain,
        color: None,
        enabled: true,
        mixins: Vec::new(),
        schedules: Vec::new(),
    }
}

#[test]
fn prompt_carries_role_memory_and_a_parsable_example() {
    for brain in [
        BrainSpec::default(),
        BrainSpec::Frontier {
            engine: FrontierEngine::Claude,
            model: None,
        },
    ] {
        let p = build_companion_system_prompt(&meta(brain), "役割: 編集者", "- 締切は金曜");
        for needle in ["ミナ", "役割: 編集者", "- 締切は金曜"] {
            assert!(p.contains(needle), "{needle}");
        }
        assert_eq!(parse_proposals(&p).1.len(), 1, "案内した書式は自分で読める");
    }
    let empty = build_companion_system_prompt(&meta(BrainSpec::default()), " \n", "");
    assert!(empty.contains("まだ決まっていません") && empty.contains("まだありません"));
}

#[test]
fn prompt_is_bounded_keeping_role_head_and_recent_memory() {
    let long = |a: &str, b: &str| format!("{a}{}{b}", "あ".repeat(100_000));
    let local = BrainSpec::default();
    let p = build_companion_system_prompt(
        &meta(local.clone()),
        &long("役割の頭", "役割の尾"),
        &long("古い記憶", "新しい記憶"),
    );
    assert!(p.contains("役割の頭") && !p.contains("役割の尾"));
    assert!(p.contains("新しい記憶") && !p.contains("古い記憶"));
    assert!(p.chars().count() < prompt_doc_limit(&local) * 2 + 1_500);
}
