use super::*;

const LIVE: &str = "947e7d15-cdd2-46af-a692-7cf87a17d18f";
const OLD: &str = "5cb4de2f-fda5-426f-86ef-f792db2fa474";
const DONE: &str = "536d89df-cb62-46dd-bcf9-a2eec44915c8";
const FRESH: &str = "f59d82f3-7904-448e-aa08-4af64805e061";
const ACTIVE: &str = "9534ef60-9501-497e-b45a-70679dd97e7e";

fn ids(list: &[&str]) -> BTreeSet<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn local(text: &str) -> SystemTime {
    let naive = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").unwrap();
    chrono::Local.from_local_datetime(&naive).unwrap().into()
}

// agy 1.6.4 の `conversations list --limit 0` が実際に出す形（題と id は差し替え）。
fn listing_text(backup_dir: &str) -> String {
    format!(
        "Saved conversations: 5 (total 3.89 GB)\n\n\
ID                                    SIZE      MODIFIED          STATUS  TITLE\n\
{LIVE}  129.9 MB  2026-12-01 23:52  idle    Leadの引き継ぎ\n\
{OLD}  22.2 MB   2026-12-01 00:00  idle    (untitled)\n\
{DONE}  384.0 KB  2026-12-01 00:00  idle    9 pre-compact backup(s) x\n\
{FRESH}  384.0 KB  2026-12-24 12:00  idle    \n\
{ACTIVE}  384.0 KB  2026-12-01 00:00  active  x\n\n\
1 pre-compact backup(s) use 22.2 MB in {backup_dir}.\n\
Undo:           agy conversations compact --undo <id>\n\
Delete backups: agy conversations compact --delete-backups\n"
    )
}

#[test]
fn list_output_is_read_as_agy_prints_it() {
    let got = parse_list(&listing_text("/h/conversations_precompact")).unwrap();
    assert_eq!(got.conversations.len(), 5);
    assert_eq!(got.total_bytes, (3.89 * (1u64 << 30) as f64) as u64);
    assert_eq!(got.conversations[0].id, LIVE);
    assert_eq!(got.conversations[2].bytes, 384 * 1024);
    assert_eq!(got.conversations[3].modified, "2026-12-24 12:00");
    assert_eq!(got.conversations[4].status, "active");
    assert_eq!(
        got.backup_dir,
        Some(PathBuf::from("/h/conversations_precompact"))
    );
    assert_eq!(
        parse_list("No saved conversations found.\n").unwrap(),
        Listing::default()
    );
}

#[test]
fn unknown_list_shapes_are_errors_not_empty() {
    assert!(parse_list("").is_err());
    assert!(parse_list("Conversations\n").is_err());
    let missing_row = listing_text("/h").replace("conversations: 5", "conversations: 6");
    assert!(
        parse_list(&missing_row).is_err(),
        "件数が合わなければ読まない"
    );
    let short_row = format!("Saved conversations: 1 (total 1 MB)\n{OLD}  1 MB\n");
    assert!(parse_list(&short_row).is_err());
}

#[test]
fn eligible_needs_idle_not_in_use_not_backed_up_and_a_day_old() {
    let l = parse_list(&listing_text("/h")).unwrap();
    let pick = |now: &str| -> Vec<String> {
        eligible(&l.conversations, &ids(&[LIVE]), &ids(&[DONE]), local(now))
            .into_iter()
            .map(|c| c.id.clone())
            .collect()
    };
    assert_eq!(
        pick("2026-12-25 12:00:59"),
        vec![OLD],
        "12:00:59 に更新されたかもしれない"
    );
    assert_eq!(pick("2026-12-25 12:01:00"), vec![OLD, FRESH]);
    assert!(
        pick("2026-11-01 00:00:00").is_empty(),
        "未来の更新時刻（時計のずれ）は触らない"
    );
}

#[test]
fn held_ids_come_from_every_field_of_the_snapshot_and_every_profile_registry() {
    let tmp = tempfile::tempdir().unwrap();
    let (vp, dev) = (tmp.path().join("vp"), tmp.path().join("vp-dev"));
    for (dir, file, body) in [
        (
            &vp,
            "stopped__lead.json",
            format!(r#"{{"conversation":"{OLD}"}}"#),
        ),
        // 書きかけで壊れた台帳からも拾う
        (
            &dev,
            "x__lead.json",
            format!(r#"{{"conversation":"{DONE}","#),
        ),
        (&dev, "x__lead.json.tmp", format!(r#""{FRESH}""#)),
    ] {
        let dir = dir.join("conversation_sessions");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(file), body).unwrap();
    }
    let snapshot = serde_json::json!({"repos": [{"lanes": [{
        "engine_session_id": LIVE,
        "sessions": {"sessions": [{"conversation": ACTIVE.to_uppercase()}]},
    }]}]});
    let held = ids_held_by_vp(&snapshot, &[vp, dev, tmp.path().join("none")]).unwrap();
    assert_eq!(held, ids(&[LIVE, ACTIVE, OLD, DONE]));
}

#[test]
fn both_profiles_are_searched_from_either_one() {
    for own in ["vp", "vp-dev"] {
        let mut dirs = state_dirs_beside(PathBuf::from("/state").join(own));
        dirs.sort();
        assert_eq!(
            dirs,
            vec![PathBuf::from("/state/vp"), PathBuf::from("/state/vp-dev")]
        );
    }
}

#[test]
fn unreadable_sources_are_errors_not_empty() {
    assert!(ids_held_by_vp(&serde_json::json!({}), &[]).is_err());
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("conversation_sessions"), "file").unwrap();
    let empty = serde_json::json!({"repos": []});
    assert!(ids_held_by_vp(&empty, &[tmp.path().to_path_buf()]).is_err());
}

#[test]
fn missing_agy_is_skipped() {
    let got = tidy_conversations(
        None,
        true,
        &Liveness::Known(vec![]),
        SystemTime::now(),
        &|| panic!("agy が無ければ使用中の id も集めない"),
    );
    assert!(matches!(got, External::Skipped { .. }));
}

// --- 偽の agy（本物の会話の置き場には触らない） ---

#[cfg(unix)]
pub(crate) struct FakeAgy {
    pub(crate) dir: tempfile::TempDir,
}

#[cfg(unix)]
impl FakeAgy {
    fn new(listing: &str, compact: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("list.txt"), listing).unwrap();
        let bin = dir.path().join("agy");
        let root = dir.path().display();
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{root}/log'\ncase \"$2\" in\n  list) cat '{root}/list.txt' ;;\n  compact) {compact} ;;\n  *) exit 9 ;;\nesac\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }

    pub(crate) fn with_backups(compact: &str) -> Self {
        let fake = Self::new("", compact);
        let backups = fake.dir.path().join("conversations_precompact");
        std::fs::create_dir_all(&backups).unwrap();
        std::fs::write(backups.join(format!("{DONE}.db")), "").unwrap();
        std::fs::write(
            fake.dir.path().join("list.txt"),
            listing_text(&backups.display().to_string()),
        )
        .unwrap();
        fake
    }

    fn run(
        &self,
        apply: bool,
        liveness: Liveness,
        in_use: &dyn Fn() -> Result<BTreeSet<String>, String>,
    ) -> AgyConversations {
        let got = tidy_conversations(
            Some(&self.dir.path().join("agy")),
            apply,
            &liveness,
            local("2026-12-25 00:00:00"),
            in_use,
        );
        match got {
            External::Ok { data } => data,
            other => panic!("{other:?}"),
        }
    }

    pub(crate) fn changes(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("log"))
            .unwrap()
            .lines()
            .filter(|l| *l != "conversations list --limit 0")
            .map(str::to_string)
            .collect()
    }
}

#[cfg(unix)]
#[test]
fn dry_run_counts_candidates_and_only_lists() {
    let agy = FakeAgy::with_backups("exit 9");
    let got = agy.run(false, Liveness::Known(vec![]), &|| Ok(ids(&[LIVE])));
    assert_eq!((got.total, got.in_use, got.candidates), (5, 1, 1));
    assert_eq!(got.candidate_bytes, (22.2 * (1u64 << 20) as f64) as u64);
    assert!(agy.changes().is_empty());
}

#[cfg(unix)]
#[test]
fn apply_compacts_only_named_candidates() {
    let agy = FakeAgy::with_backups(&format!(
        "echo '  {OLD}  22.2 MB -> 19.1 MB'; echo 'Compacted 1 conversation(s)'"
    ));
    let got = agy.run(true, Liveness::Known(vec![]), &|| Ok(ids(&[LIVE])));
    assert_eq!(got.compacted, vec![OLD]);
    assert_eq!(got.error, None);
    assert_eq!(
        agy.changes(),
        vec![format!("conversations compact --yes {OLD}")]
    );
}

#[cfg(unix)]
#[test]
fn apply_holds_everything_when_usage_is_unknown() {
    let agy = FakeAgy::with_backups("exit 9");
    let got = agy.run(true, Liveness::Unknown("daemon 不達".into()), &|| {
        Ok(BTreeSet::new())
    });
    assert_eq!(got.held.as_deref(), Some("daemon 不達"));
    let got = agy.run(true, Liveness::Known(vec![]), &|| Err("台帳".into()));
    assert_eq!(got.held.as_deref(), Some("台帳"));
    assert!(agy.changes().is_empty());
}

#[cfg(unix)]
#[test]
fn conversation_opened_after_the_survey_is_left_alone_and_never_becomes_a_bare_compact() {
    let agy = FakeAgy::with_backups("exit 9");
    let calls = std::cell::Cell::new(0);
    let got = agy.run(true, Liveness::Known(vec![]), &|| {
        calls.set(calls.get() + 1);
        Ok(if calls.get() == 1 {
            ids(&[LIVE])
        } else {
            ids(&[LIVE, OLD])
        })
    });
    assert_eq!(got.candidates, 1);
    assert!(got.compacted.is_empty() && got.error.is_none());
    assert!(
        agy.changes().is_empty(),
        "id なしの compact は全件が対象になる"
    );
}

#[cfg(unix)]
#[test]
fn compact_failure_is_reported() {
    let agy = FakeAgy::with_backups("echo 'Error: conversation \"x\" not found' >&2; exit 1");
    let got = agy.run(true, Liveness::Known(vec![]), &|| Ok(ids(&[LIVE])));
    assert!(got.error.unwrap().contains("not found"));
}

#[cfg(unix)]
#[test]
fn unreadable_list_never_compacts() {
    let agy = FakeAgy::new("new format\n", "exit 9");
    let got = tidy_conversations(
        Some(&agy.dir.path().join("agy")),
        true,
        &Liveness::Known(vec![]),
        SystemTime::now(),
        &|| Ok(BTreeSet::new()),
    );
    assert!(matches!(got, External::Failed { .. }));
    assert!(agy.changes().is_empty());
}

#[cfg(unix)]
#[test]
fn batches_are_split_and_a_later_failure_keeps_what_was_done() {
    let id = |n: usize| format!("00000000-0000-4000-8000-{n:012}");
    let rows: String = (0..BATCH + 1)
        .map(|n| format!("{}  1.0 MB  2026-12-01 00:00  idle  x\n", id(n)))
        .collect();
    let listing = format!(
        "Saved conversations: {} (total 51.0 MB)\n\n{rows}",
        BATCH + 1
    );
    let last = id(BATCH);
    let agy = FakeAgy::new(
        &listing,
        &format!(
            "case \"$*\" in *{last}*) echo 'Error: disk full' >&2; exit 1 ;; *) echo '  {}  1.0 MB -> 0.5 MB' ;; esac",
            id(0)
        ),
    );
    let got = agy.run(true, Liveness::Known(vec![]), &|| Ok(BTreeSet::new()));
    let sizes: Vec<usize> = agy
        .changes()
        .iter()
        .map(|c| c.split_whitespace().count() - 3)
        .collect();
    assert_eq!(sizes, vec![BATCH, 1]);
    assert_eq!(got.compacted, vec![id(0)]);
    assert!(got.error.unwrap().contains("disk full"));
}
