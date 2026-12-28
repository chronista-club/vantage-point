use super::*;
use crate::companions::{
    CompanionRole, FrontierEngine, ProposalStatus, create_companion, load_chat, load_companion,
    save_chat, set_brain,
};
use chrono::{FixedOffset, Offset};

// ── 道具 ────────────────────────────────────────────────────────────────────────────────────

/// 2026-03-08 02:00 に 1 時間進み、2026-11-01 02:00 に 1 時間戻る土地（米国東部の規則）。
#[derive(Debug, Clone, Copy)]
struct Eastern;

const EST: i32 = -5 * 3600;
const EDT: i32 = -4 * 3600;

#[derive(Debug, Clone, Copy)]
struct Off(FixedOffset);

impl Offset for Off {
    fn fix(&self) -> FixedOffset {
        self.0
    }
}

fn off(secs: i32) -> Off {
    Off(FixedOffset::east_opt(secs).unwrap())
}

impl TimeZone for Eastern {
    type Offset = Off;
    fn from_offset(_: &Off) -> Self {
        Self
    }
    fn offset_from_local_date(&self, d: &NaiveDate) -> LocalResult<Off> {
        self.offset_from_local_datetime(&d.and_time(NaiveTime::MIN))
    }
    fn offset_from_local_datetime(&self, t: &NaiveDateTime) -> LocalResult<Off> {
        if *t >= dt("2026-03-08T02:00") && *t < dt("2026-03-08T03:00") {
            LocalResult::None
        } else if *t >= dt("2026-11-01T01:00") && *t < dt("2026-11-01T02:00") {
            LocalResult::Ambiguous(off(EDT), off(EST))
        } else if *t >= dt("2026-03-08T03:00") && *t < dt("2026-11-01T01:00") {
            LocalResult::Single(off(EDT))
        } else {
            LocalResult::Single(off(EST))
        }
    }
    fn offset_from_utc_date(&self, d: &NaiveDate) -> Off {
        self.offset_from_utc_datetime(&d.and_time(NaiveTime::MIN))
    }
    fn offset_from_utc_datetime(&self, t: &NaiveDateTime) -> Off {
        let summer = *t >= dt("2026-03-08T07:00") && *t < dt("2026-11-01T06:00");
        off(if summer { EDT } else { EST })
    }
}

fn dt(raw: &str) -> NaiveDateTime {
    parse_date_time(raw).unwrap()
}

fn jst(raw: &str) -> DateTime<FixedOffset> {
    FixedOffset::east_opt(9 * 3600)
        .unwrap()
        .from_local_datetime(&dt(raw))
        .unwrap()
}

fn utc(t: DateTime<impl TimeZone>) -> DateTime<Utc> {
    t.with_timezone(&Utc)
}

fn daily(at: &str) -> ScheduleSpec {
    ScheduleSpec::Daily {
        at: parse_time(at).unwrap(),
    }
}

const fn every(minutes: u32) -> ScheduleSpec {
    ScheduleSpec::Every { minutes }
}

fn once(at: &str) -> ScheduleSpec {
    ScheduleSpec::Once { at: dt(at) }
}

fn schedule(spec: ScheduleSpec) -> Schedule {
    Schedule {
        id: "s".into(),
        spec,
        enabled: true,
        prompt: "p".into(),
    }
}

fn frontier() -> BrainSpec {
    BrainSpec::Frontier {
        engine: FrontierEngine::Claude,
        model: None,
    }
}

struct Fx {
    dir: tempfile::TempDir,
    id: String,
}

impl Fx {
    fn new(brain: BrainSpec) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let id = create_companion(dir.path(), "Mina", brain).unwrap().id;
        Self { dir, id }
    }

    fn data(&self) -> &Path {
        self.dir.path()
    }

    fn home(&self) -> std::path::PathBuf {
        self.data().join("bokka/companions").join(&self.id)
    }

    fn add(&self, spec: ScheduleSpec, now: &str) -> String {
        add_schedule(self.data(), &self.id, spec, "おはよう", &jst(now))
            .unwrap()
            .id
    }

    fn enable(&self, sid: &str, on: bool, now: &str) -> Result<()> {
        set_schedule_enabled(self.data(), &self.id, sid, on, &jst(now))
    }

    fn claim(&self, now: &str) -> Option<Claim> {
        claim_next(self.data(), &self.id, &mut BTreeSet::new(), &jst(now)).unwrap()
    }

    fn finish(&self, claim: &Claim, outcome: std::result::Result<&str, &str>, now: &str) {
        let outcome = outcome
            .map(|reply| ScheduledExchange {
                schedule_id: claim.schedule.id.clone(),
                prompt: claim.schedule.prompt.clone(),
                reply: reply.into(),
                proposals: Vec::new(),
                brain: None,
                now_ms: u64::try_from(jst(now).timestamp_millis()).unwrap(),
                elapsed_ms: 1,
            })
            .map_err(str::to_string);
        finish_run(self.data(), claim, outcome, &jst(now)).unwrap();
    }

    fn state(&self) -> ScheduleState {
        read_schedule_state(self.data(), &self.id).unwrap()
    }

    fn run(&self, sid: &str) -> ScheduleRun {
        self.state().runs[sid].clone()
    }

    fn schedules(&self) -> Vec<Schedule> {
        load_companion(self.data(), &self.id)
            .unwrap()
            .meta
            .schedules
    }
}

// ── bokka.kdl ───────────────────────────────────────────────────────────────────────────────

#[test]
fn schedules_roundtrip_and_old_files_still_read() {
    let old = CompanionMeta::parse_kdl("id \"mina\"\nname \"ミナ\"\n", "mina").unwrap();
    assert!(old.schedules.is_empty());

    let mut meta = old;
    for (id, spec, enabled) in [
        ("morning", daily("08:00"), true),
        ("water", every(5), false),
        ("party", once("2026-12-31T23:59"), true),
    ] {
        meta.schedules.push(Schedule {
            id: id.into(),
            spec,
            enabled,
            prompt: "一行目\n\"引用\" \\ と\t絵文字🎒".into(),
        });
    }
    let kdl = meta.to_kdl().unwrap();
    assert_eq!(
        CompanionMeta::parse_kdl(&kdl, "mina").unwrap(),
        meta,
        "{kdl}"
    );
}

#[test]
fn hand_written_schedules_get_a_safe_default() {
    let read = |brain: &str| {
        let kdl = format!("{brain}\nschedule \"m\" kind=\"daily\" at=\"08:00\" prompt=\"p\"");
        CompanionMeta::parse_kdl(&kdl, "mina").unwrap().schedules[0].enabled
    };
    assert!(read("brain \"local\""));
    assert!(!read("brain \"frontier\" engine=\"claude\""));
}

#[test]
fn invalid_schedules_are_refused_with_a_reason() {
    let long = "あ".repeat(MAX_PROMPT_CHARS + 1);
    let local = "brain \"local\"";
    let claude = "brain \"frontier\" engine=\"claude\"";
    let ok = "prompt=\"p\" enabled=#true";
    for (brain, body, why) in [
        (
            local,
            format!("\"a\" kind=\"daily\" at=\"24:00\" {ok}"),
            "HH:MM",
        ),
        (
            local,
            format!("\"a\" kind=\"daily\" at=\"8:00\" {ok}"),
            "HH:MM",
        ),
        (local, format!("\"a\" kind=\"daily\" {ok}"), "at だけ"),
        (
            local,
            format!("\"a\" kind=\"once\" at=\"2026-02-30T08:00\" {ok}"),
            "YYYY",
        ),
        (local, format!("\"a\" kind=\"every\" minutes=0 {ok}"), "1〜"),
        (
            local,
            format!("\"a\" kind=\"every\" minutes=10081 {ok}"),
            "1〜",
        ),
        (
            local,
            format!("\"a\" kind=\"every\" at=\"08:00\" minutes=5 {ok}"),
            "minutes だけ",
        ),
        (
            claude,
            format!("\"a\" kind=\"every\" minutes=4 {ok}"),
            "5 分以上",
        ),
        (
            local,
            format!("\"a\" kind=\"cron\" at=\"* * * * *\" {ok}"),
            "未知の kind",
        ),
        (
            local,
            format!("\"../a\" kind=\"every\" minutes=5 {ok}"),
            "a-z",
        ),
        (
            local,
            "\"a\" kind=\"every\" minutes=5 prompt=\" \"".into(),
            "文字",
        ),
        (
            local,
            format!("\"a\" kind=\"every\" minutes=5 prompt=\"{long}\""),
            "文字",
        ),
        (
            local,
            format!(
                "\"a\" kind=\"every\" minutes=5 {ok}\nschedule \"a\" kind=\"every\" minutes=6 {ok}"
            ),
            "重複",
        ),
    ] {
        let e = CompanionMeta::parse_kdl(&format!("{brain}\nschedule {body}"), "mina")
            .unwrap_err()
            .to_string();
        assert!(e.contains(why), "{body}: {e}");
    }
    let many: String = (0..=MAX_SCHEDULES)
        .map(|i| format!("schedule \"s{i}\" kind=\"every\" minutes=5 prompt=\"p\"\n"))
        .collect();
    assert!(CompanionMeta::parse_kdl(&many, "mina").is_err());
}

#[test]
fn a_full_set_of_long_schedules_fits_in_the_file() {
    let f = Fx::new(BrainSpec::default());
    let prompt = "🎒".repeat(MAX_PROMPT_CHARS);
    for _ in 0..MAX_SCHEDULES {
        add_schedule(f.data(), &f.id, every(5), &prompt, &jst("2026-12-26T08:00")).unwrap();
    }
    assert_eq!(f.schedules().len(), MAX_SCHEDULES);
    let e = add_schedule(f.data(), &f.id, every(5), "p", &jst("2026-12-26T08:00"));
    assert!(e.unwrap_err().to_string().contains("件まで"));
}

// ── compute_next_run ────────────────────────────────────────────────────────────────────────

#[test]
fn daily_is_the_first_matching_time_after_now() {
    let s = schedule(daily("08:00"));
    for (now, next) in [
        ("2026-12-26T07:59", "2026-12-26T08:00"),
        ("2026-12-26T08:00", "2026-12-27T08:00"),
        ("2026-12-31T08:01", "2027-01-01T08:00"),
        ("2028-02-28T09:00", "2028-02-29T08:00"),
    ] {
        // 前回が 3 日前でも、結果は未来の 1 回だけ
        for last in [None, Some(utc(jst(now)) - Duration::days(3))] {
            assert_eq!(compute_next_run(&s, &jst(now), last), Some(utc(jst(next))));
        }
    }
}

#[test]
fn every_counts_from_the_last_run_and_never_bunches_up() {
    let s = schedule(every(30));
    let now = jst("2026-12-26T12:00");
    let at = |raw| Some(utc(jst(raw)));
    let next = |last| compute_next_run(&s, &now, last);
    assert_eq!(next(None), at("2026-12-26T12:30"));
    assert_eq!(next(at("2026-12-26T11:50")), at("2026-12-26T12:20"));
    assert_eq!(next(at("2026-12-26T11:30")), at("2026-12-26T12:30"));
    assert_eq!(next(at("2026-12-20T00:00")), at("2026-12-26T12:30"));
    // 時計が巻き戻った
    assert_eq!(next(at("2027-12-26T12:00")), at("2026-12-26T12:30"));
}

#[test]
fn once_is_used_up_only_by_a_run_at_or_after_its_time() {
    let s = schedule(once("2026-12-26T12:00"));
    let at = |raw| Some(utc(jst(raw)));
    let next = |now, last| compute_next_run(&s, &jst(now), last);
    assert_eq!(next("2026-12-26T11:00", None), at("2026-12-26T12:00"));
    assert_eq!(
        next("2026-12-27T11:00", None),
        at("2026-12-26T12:00"),
        "逃した 1 回"
    );
    assert_eq!(next("2026-12-26T12:01", at("2026-12-26T12:00")), None);
    assert_eq!(
        next("2026-12-26T11:00", at("2026-12-26T10:59")),
        at("2026-12-26T12:00"),
        "前もっての試し打ちは本番を消費しない"
    );
}

#[test]
fn disabled_schedules_have_no_next_run() {
    for spec in [daily("08:00"), every(5), once("2027-01-01T00:00")] {
        let s = Schedule {
            enabled: false,
            ..schedule(spec)
        };
        assert_eq!(compute_next_run(&s, &jst("2026-12-26T07:00"), None), None);
    }
}

#[test]
fn daylight_saving_neither_skips_a_day_nor_runs_twice() {
    let s = schedule(daily("02:30"));
    let local = |raw: &str| Eastern.from_local_datetime(&dt(raw)).earliest().unwrap();
    // 02:30 が無い日は、直後の 03:00
    let gap = compute_next_run(&s, &local("2026-03-07T12:00"), None).unwrap();
    // 前日の 02:30 は過ぎているので、次は 3/8
    assert_eq!(gap, utc(local("2026-03-08T03:00")));
    let after = compute_next_run(&s, &gap.with_timezone(&Eastern), Some(gap)).unwrap();
    assert_eq!(after, utc(local("2026-03-09T02:30")));

    // 01:30 が 2 回ある日は、早い方だけ
    let s = schedule(daily("01:30"));
    let first = compute_next_run(&s, &local("2026-10-31T12:00"), None).unwrap();
    assert_eq!(first, utc(local("2026-11-01T01:30")));
    let later = (first + Duration::minutes(1)).with_timezone(&Eastern);
    assert_eq!(
        compute_next_run(&s, &later, Some(first)),
        Some(utc(local("2026-11-02T01:30")))
    );
}

// ── claim / finish ──────────────────────────────────────────────────────────────────────────

#[test]
fn a_new_daily_waits_for_its_time_and_runs_once_a_day() {
    let f = Fx::new(BrainSpec::default());
    let sid = f.add(daily("08:00"), "2026-12-26T10:00");
    assert_eq!(sid, "daily-0800");
    assert!(
        f.claim("2026-12-26T10:00").is_none(),
        "作った日の 8 時は過ぎている"
    );
    assert!(f.claim("2026-12-27T07:59").is_none());
    let c = f.claim("2026-12-27T08:00").unwrap();
    assert_eq!(f.run(&sid).last_status, Some(RunStatus::Running));
    f.finish(&c, Ok("おはよう！"), "2026-12-27T08:01");
    assert!(f.claim("2026-12-27T08:02").is_none());
    let run = f.run(&sid);
    assert_eq!(run.last_status, Some(RunStatus::Ok));
    assert_eq!(run.next_run_at, Some(utc(jst("2026-12-28T08:00"))));
    assert!(f.state().unread);
}

#[test]
fn waking_after_days_runs_each_schedule_only_once() {
    let f = Fx::new(BrainSpec::default());
    f.add(daily("08:00"), "2026-12-20T07:00");
    f.add(every(5), "2026-12-20T07:00");
    assert!(f.claim("2026-12-20T07:00").is_none());

    let now = "2026-12-26T12:00";
    let mut tried = BTreeSet::new();
    let mut ran = Vec::new();
    while let Some(c) = claim_next(f.data(), &f.id, &mut tried, &jst(now)).unwrap() {
        f.finish(&c, Ok("はい"), now);
        ran.push(c.schedule.id);
    }
    assert_eq!(ran, ["daily-0800", "every-5m"]);
    assert!(f.claim(now).is_none(), "逃した分をまとめて走らせない");
    assert!(f.claim("2026-12-26T12:05").is_some());
}

#[test]
fn every_first_run_is_not_pushed_back_by_each_look() {
    let f = Fx::new(BrainSpec::default());
    f.add(every(5), "2026-12-26T12:00");
    for m in 0..5 {
        assert!(f.claim(&format!("2026-12-26T12:0{m}")).is_none());
    }
    assert!(f.claim("2026-12-26T12:05").is_some());
}

#[test]
fn a_run_longer_than_its_period_does_not_chain() {
    let f = Fx::new(BrainSpec::default());
    let sid = f.add(every(1), "2026-12-26T12:00");
    f.claim("2026-12-26T12:00");
    let c = f.claim("2026-12-26T12:01").unwrap();
    f.finish(&c, Ok("はい"), "2026-12-26T12:09");
    assert_eq!(f.run(&sid).next_run_at, Some(utc(jst("2026-12-26T12:10"))));
}

#[test]
fn a_failure_is_recorded_and_waits_for_the_next_period() {
    let f = Fx::new(BrainSpec::default());
    let sid = f.add(every(5), "2026-12-26T12:00");
    f.claim("2026-12-26T12:00");
    let c = f.claim("2026-12-26T12:05").unwrap();
    f.finish(&c, Err("接続できません"), "2026-12-26T12:05");
    let run = f.run(&sid);
    assert_eq!(run.last_status, Some(RunStatus::Error));
    assert_eq!(run.last_error.as_deref(), Some("接続できません"));
    assert!(!f.state().unread);
    assert!(load_chat(f.data(), &f.id).unwrap().messages.is_empty());
    assert!(
        f.claim("2026-12-26T12:09").is_none(),
        "すぐにはやり直さない"
    );
    assert!(f.claim("2026-12-26T12:10").is_some());
}

#[test]
fn once_turns_itself_off_even_after_a_crash_or_failure() {
    for crash in [false, true] {
        let f = Fx::new(BrainSpec::default());
        let sid = f.add(once("2026-12-26T12:00"), "2026-12-26T10:00");
        assert!(f.claim("2026-12-26T11:59").is_none());
        // 眠っていて過ぎても 1 回は走る
        let c = f.claim("2026-12-26T15:00").unwrap();
        if !crash {
            f.finish(&c, Err("だめ"), "2026-12-26T15:00");
        }
        assert!(f.claim("2026-12-26T15:01").is_none(), "やり直さない");
        assert!(!f.schedules()[0].enabled);
        assert_eq!(f.run(&sid).last_status, Some(RunStatus::Error));
        let e = f.enable(&sid, true, "2026-12-26T15:02").unwrap_err();
        assert!(e.to_string().contains("実行済み"), "{e}");
    }
}

#[test]
fn a_past_once_is_refused_up_front() {
    let f = Fx::new(BrainSpec::default());
    let add = |at| add_schedule(f.data(), &f.id, once(at), "p", &jst("2026-12-26T12:00"));
    assert!(add("2026-12-26T12:00").is_err());
    assert!(add("2026-12-26T12:01").is_ok());
}

#[test]
fn time_spent_switched_off_is_not_caught_up() {
    let f = Fx::new(BrainSpec::default());
    let sid = f.add(daily("08:00"), "2026-12-26T07:00");
    f.claim("2026-12-26T07:00");
    // 見回りの間に OFF → ON しても、古い「次回」は残らない
    f.enable(&sid, false, "2026-12-26T07:30").unwrap();
    f.enable(&sid, true, "2026-12-26T09:00").unwrap();
    assert!(f.claim("2026-12-26T09:00").is_none());

    // 休止中の Bokka も同じ
    let kdl = f.home().join("bokka.kdl");
    let on = fs::read_to_string(&kdl).unwrap();
    fs::write(&kdl, on.replacen("enabled #true", "enabled #false", 1)).unwrap();
    assert!(f.claim("2026-12-28T09:00").is_none());
    assert!(request_run(f.data(), &f.id, &sid).is_err());
    fs::write(&kdl, on).unwrap();
    assert!(f.claim("2026-12-28T09:01").is_none());
}

#[test]
fn a_rewritten_time_starts_over() {
    let f = Fx::new(BrainSpec::default());
    f.add(once("2026-12-26T12:00"), "2026-12-26T10:00");
    let c = f.claim("2026-12-26T12:00").unwrap();
    f.finish(&c, Ok("はい"), "2026-12-26T12:00");
    let kdl = f.home().join("bokka.kdl");
    let text = fs::read_to_string(&kdl).unwrap();
    let text = text
        .replace("T12:00", "T18:00")
        .lines()
        .map(|l| {
            if l.starts_with("schedule") {
                l.replace("enabled=#false", "enabled=#true")
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&kdl, text).unwrap();
    assert!(f.claim("2026-12-26T17:59").is_none());
    assert!(f.claim("2026-12-26T18:00").is_some());
}

#[test]
fn run_now_works_for_a_disabled_schedule_and_keeps_it_disabled() {
    let f = Fx::new(BrainSpec::default());
    let sid = f.add(daily("08:00"), "2026-12-26T10:00");
    f.enable(&sid, false, "2026-12-26T10:00").unwrap();
    request_run(f.data(), &f.id, &sid).unwrap();
    let c = f.claim("2026-12-26T10:01").unwrap();
    f.finish(&c, Ok("はい"), "2026-12-26T10:01");
    assert!(f.claim("2026-12-26T10:02").is_none(), "頼んだのは 1 回");
    assert!(!f.schedules()[0].enabled);
    assert_eq!(f.run(&sid).next_run_at, None);
    assert!(request_run(f.data(), &f.id, "nope").is_err());
}

#[test]
fn a_manual_run_crossing_the_time_does_not_eat_the_daily_run() {
    let f = Fx::new(BrainSpec::default());
    let sid = f.add(daily("08:00"), "2026-12-26T07:00");
    request_run(f.data(), &f.id, &sid).unwrap();
    let c = f.claim("2026-12-26T07:59").unwrap();
    f.finish(&c, Ok("試し"), "2026-12-26T08:01");
    assert!(f.claim("2026-12-26T08:01").is_some());
}

#[test]
fn a_once_moved_during_its_run_stays_on() {
    let f = Fx::new(BrainSpec::default());
    f.add(once("2026-12-26T12:00"), "2026-12-26T10:00");
    let c = f.claim("2026-12-26T12:00").unwrap();
    let kdl = f.home().join("bokka.kdl");
    let text = fs::read_to_string(&kdl).unwrap();
    fs::write(&kdl, text.replace("T12:00", "T18:00")).unwrap();
    f.finish(&c, Ok("はい"), "2026-12-26T12:01");
    assert!(f.schedules()[0].enabled);
    assert!(f.claim("2026-12-26T18:00").is_some());
}

#[test]
fn deleting_during_a_run_leaves_no_ghost() {
    let f = Fx::new(BrainSpec::default());
    let sid = f.add(every(5), "2026-12-26T12:00");
    request_run(f.data(), &f.id, &sid).unwrap();
    let c = f.claim("2026-12-26T12:00").unwrap();
    delete_schedule(f.data(), &f.id, &sid).unwrap();
    f.finish(&c, Ok("消した予定の返事"), "2026-12-26T12:01");
    assert!(f.state().runs.is_empty() && !f.state().unread);
    assert!(f.schedules().is_empty());
    assert!(load_chat(f.data(), &f.id).unwrap().messages.is_empty());
}

/// 画面からではなく `bokka.kdl` を直して消した時も、実行の記録は残っているが返事は捨てる。
#[test]
fn a_schedule_removed_by_hand_during_its_run_drops_the_reply() {
    let f = Fx::new(BrainSpec::default());
    f.add(every(5), "2026-12-26T12:00");
    let c = f.claim("2026-12-26T12:05").unwrap();
    let kdl = f.home().join("bokka.kdl");
    let text = fs::read_to_string(&kdl).unwrap();
    let kept: Vec<&str> = text
        .lines()
        .filter(|l| !l.starts_with("schedule"))
        .collect();
    fs::write(&kdl, kept.join("\n")).unwrap();
    assert!(f.schedules().is_empty());
    f.finish(&c, Ok("消した予定の返事"), "2026-12-26T12:06");
    assert!(load_chat(f.data(), &f.id).unwrap().messages.is_empty());
    assert!(!f.state().unread);
}

#[test]
fn a_reply_never_lands_in_a_new_companion_with_the_same_id() {
    let f = Fx::new(BrainSpec::default());
    let sid = f.add(every(5), "2026-12-26T12:00");
    request_run(f.data(), &f.id, &sid).unwrap();
    let c = f.claim("2026-12-26T12:00").unwrap();
    crate::companions::delete_companion(f.data(), &f.id).unwrap();
    let again = create_companion(f.data(), "Mina", BrainSpec::default()).unwrap();
    assert_eq!(again.id, f.id);
    f.add(every(5), "2026-12-26T12:00");
    f.finish(&c, Ok("前の Mina の返事"), "2026-12-26T12:01");
    assert!(load_chat(f.data(), &f.id).unwrap().messages.is_empty());
    assert!(!f.state().unread);
}

#[test]
fn the_first_time_is_kept_even_if_the_daemon_looks_late() {
    let f = Fx::new(BrainSpec::default());
    let sid = f.add(daily("08:00"), "2026-12-26T07:59");
    // 登録した直後に眠り、時刻を過ぎてから初めて見回りが来る
    let c = f.claim("2026-12-26T08:01").unwrap();
    f.finish(&c, Ok("はい"), "2026-12-26T08:01");
    f.enable(&sid, false, "2026-12-26T09:00").unwrap();
    f.enable(&sid, true, "2026-12-27T07:59").unwrap();
    assert!(f.claim("2026-12-27T08:01").is_some());
}

// ── フロンティア ────────────────────────────────────────────────────────────────────────────

#[test]
fn frontier_schedules_start_off_and_stop_at_the_daily_limit() {
    let f = Fx::new(frontier());
    let now = "2026-12-26T00:00";
    assert!(add_schedule(f.data(), &f.id, every(4), "p", &jst(now)).is_err());
    let sid = f.add(every(5), now);
    assert!(!f.schedules()[0].enabled, "作っただけでは送らない");
    assert!(f.claim("2026-12-26T00:30").is_none());
    f.enable(&sid, true, now).unwrap();

    let mut ran = 0;
    for m in (0..24 * 60).step_by(5) {
        let at = format!("2026-12-26T{:02}:{:02}", m / 60, m % 60);
        if let Some(c) = f.claim(&at) {
            f.finish(&c, Ok("はい"), &at);
            ran += 1;
        }
    }
    assert_eq!(ran, FRONTIER_DAILY_LIMIT);
    let run = f.run(&sid);
    assert_eq!(run.last_status, Some(RunStatus::Error));
    assert!(run.last_error.unwrap().contains("上限"));
    // 消して作り直しても、手で頼んでも、その日の枠は戻らない
    delete_schedule(f.data(), &f.id, &sid).unwrap();
    let sid = f.add(every(5), "2026-12-26T23:58");
    request_run(f.data(), &f.id, &sid).unwrap();
    assert!(f.claim("2026-12-26T23:59").is_none());
    request_run(f.data(), &f.id, &sid).unwrap();
    assert!(f.claim("2026-12-27T00:00").is_some(), "翌日は戻る");
}

#[test]
fn switching_to_an_outside_brain_turns_schedules_off() {
    let f = Fx::new(BrainSpec::default());
    f.add(every(1), "2026-12-26T12:00");
    let on = || f.schedules()[0].enabled;
    let codex = BrainSpec::Frontier {
        engine: FrontierEngine::Codex,
        model: None,
    };
    assert!(on());
    set_brain(f.data(), &f.id, frontier()).unwrap();
    assert!(!on(), "無人のまま外へ送り始めない");
    let sid = &f.schedules()[0].id;
    assert!(
        f.enable(sid, true, "2026-12-26T12:00").is_err(),
        "1 分おきは外部では ON にできない"
    );
    set_brain(f.data(), &f.id, BrainSpec::default()).unwrap();
    f.enable(sid, true, "2026-12-26T12:00").unwrap();
    // 待っている「今すぐ実行」も、切り替えた先へは送らない
    request_run(f.data(), &f.id, sid).unwrap();
    set_brain(f.data(), &f.id, codex).unwrap();
    assert!(!on());
    assert!(f.claim("2026-12-26T12:01").is_none());
}

#[test]
fn switching_off_withdraws_a_waiting_request() {
    let f = Fx::new(BrainSpec::default());
    let sid = f.add(every(5), "2026-12-26T12:00");
    request_run(f.data(), &f.id, &sid).unwrap();
    f.enable(&sid, false, "2026-12-26T12:00").unwrap();
    assert!(f.claim("2026-12-26T12:01").is_none());
}

// ── ファイル ────────────────────────────────────────────────────────────────────────────────

#[test]
fn a_broken_state_file_is_set_aside() {
    let f = Fx::new(BrainSpec::default());
    f.add(daily("08:00"), "2026-12-26T07:00");
    fs::write(f.home().join(STATE_FILE), "{{{").unwrap();
    assert_eq!(f.state(), ScheduleState::default());
    assert!(f.claim("2026-12-26T09:00").is_none());
    assert_eq!(
        fs::read_to_string(f.home().join(CORRUPT_STATE_FILE)).unwrap(),
        "{{{"
    );
    assert!(f.claim("2026-12-27T08:00").is_some());
}

#[test]
fn state_writes_are_atomic_and_unread_clears_once() {
    let f = Fx::new(BrainSpec::default());
    let sid = f.add(every(5), "2026-12-26T12:00");
    request_run(f.data(), &f.id, &sid).unwrap();
    let c = f.claim("2026-12-26T12:00").unwrap();
    f.finish(&c, Ok("はい"), "2026-12-26T12:00");
    assert!(f.state().unread);
    let seen = load_chat(f.data(), &f.id).unwrap().last_scheduled_id();
    // 画面が読んだ後に、もう 1 件届く
    request_run(f.data(), &f.id, &sid).unwrap();
    let c = f.claim("2026-12-26T12:01").unwrap();
    f.finish(&c, Ok("もう 1 件"), "2026-12-26T12:01");
    assert!(!clear_unread(f.data(), &f.id, seen).unwrap());
    assert!(f.state().unread, "見ていない返事の印は残す");
    let seen = load_chat(f.data(), &f.id).unwrap().last_scheduled_id();
    assert!(clear_unread(f.data(), &f.id, seen).unwrap());
    assert!(!f.state().unread);
    assert_eq!(f.run(&sid).last_status, Some(RunStatus::Ok));
    let leftovers = fs::read_dir(f.home())
        .unwrap()
        .filter(|e| {
            let name = e.as_ref().unwrap().file_name();
            name.to_string_lossy().ends_with(".tmp")
        })
        .count();
    assert_eq!(leftovers, 0);
}

#[cfg(unix)]
#[test]
fn a_symlinked_state_or_lock_file_is_refused() {
    use std::os::unix::fs::symlink;
    let f = Fx::new(BrainSpec::default());
    let sid = f.add(every(5), "2026-12-26T12:00");
    let secret = f.data().join("secret");
    fs::write(&secret, "{}").unwrap();
    fs::remove_file(f.home().join(STATE_FILE)).unwrap();
    symlink(&secret, f.home().join(STATE_FILE)).unwrap();
    assert!(read_schedule_state(f.data(), &f.id).is_err());
    assert!(request_run(f.data(), &f.id, &sid).is_err());
    let now = jst("2026-12-27T12:00");
    assert!(claim_next(f.data(), &f.id, &mut BTreeSet::new(), &now).is_err());
    assert_eq!(fs::read_to_string(&secret).unwrap(), "{}");

    fs::remove_file(f.home().join(STATE_FILE)).unwrap();
    let lock = f.data().join("bokka/companions.lock");
    fs::remove_file(&lock).unwrap();
    symlink(&secret, &lock).unwrap();
    assert!(load_chat(f.data(), &f.id).is_err());
}

// ── 会話への合流 ────────────────────────────────────────────────────────────────────────────

#[test]
fn a_stale_gui_save_keeps_what_the_schedule_wrote() {
    let f = Fx::new(BrainSpec::default());
    let sid = f.add(every(5), "2026-12-26T12:00");
    // GUI が会話を開いたまま
    let mut gui = load_chat(f.data(), &f.id).unwrap();
    for at in ["2026-12-26T12:00", "2026-12-26T12:01"] {
        request_run(f.data(), &f.id, &sid).unwrap();
        let c = f.claim(at).unwrap();
        f.finish(&c, Ok("予定の返事"), at);
    }
    // 保存前の GUI の発言が、同じ頃に番号を取る
    let id = gui.next_message_id();
    assert_eq!(id, 1);
    let mut mine = load_chat(f.data(), &f.id).unwrap().messages[0].clone();
    (mine.id, mine.schedule, mine.content) = (id, None, "人の発言".into());
    gui.messages.push(mine);
    save_chat(f.data(), &f.id, &gui).unwrap();
    save_chat(f.data(), &f.id, &gui).unwrap();

    let disk = load_chat(f.data(), &f.id).unwrap();
    assert_eq!(disk.messages.len(), 5, "消えも増えもしない");
    let ids: BTreeSet<u64> = disk.messages.iter().map(|m| m.id).collect();
    assert_eq!(ids.len(), 5, "番号は重ならない");
    assert!(gui.absorb_scheduled(&disk));
    assert!(!gui.absorb_scheduled(&disk));
    assert_eq!(gui, disk);
    assert_eq!(gui.next_message_id(), 2);
}

/// 別プロセスを模して、複数スレッドから GUI の保存と予定の追記を同時に行う。
#[test]
fn concurrent_saves_and_appends_lose_nothing() {
    let f = Fx::new(BrainSpec::default());
    let dir = f.home();
    std::thread::scope(|s| {
        s.spawn(|| {
            for n in 0..40u64 {
                let _guard = write_lock(f.data()).unwrap();
                append_scheduled_locked(
                    &dir,
                    &f.id,
                    ScheduledExchange {
                        schedule_id: "s".into(),
                        prompt: "p".into(),
                        reply: n.to_string(),
                        proposals: Vec::new(),
                        brain: None,
                        now_ms: 1_000,
                        elapsed_ms: 1,
                    },
                )
                .unwrap();
            }
        });
        s.spawn(|| {
            let gui = crate::companions::CompanionChat::default();
            for _ in 0..40 {
                save_chat(f.data(), &f.id, &gui).unwrap();
            }
        });
    });
    let chat = load_chat(f.data(), &f.id).unwrap();
    let replies: Vec<String> = chat
        .messages
        .iter()
        .filter(|m| m.role == CompanionRole::Assistant)
        .map(|m| m.content.clone())
        .collect();
    assert_eq!(replies, (0..40).map(|n| n.to_string()).collect::<Vec<_>>());
}

/// 会話が作り直されて、未読の返事がもう無い時に、印だけが残り続けない。
#[test]
fn unread_does_not_outlive_its_message() {
    let f = Fx::new(BrainSpec::default());
    let sid = f.add(every(5), "2026-12-26T12:00");
    request_run(f.data(), &f.id, &sid).unwrap();
    let c = f.claim("2026-12-26T12:00").unwrap();
    f.finish(&c, Ok("はい"), "2026-12-26T12:00");
    fs::remove_file(f.home().join("chat.json")).unwrap();
    assert!(clear_unread(f.data(), &f.id, 0).unwrap());
    assert!(!f.state().unread);
}

/// プロセス間のロックは、同じファイルを別に開いた相手にも効く。
#[test]
fn the_lock_excludes_another_process() {
    let f = Fx::new(BrainSpec::default());
    let other = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(f.data().join("bokka/companions.lock"))
        .unwrap();
    let guard = write_lock(f.data()).unwrap();
    assert!(other.try_lock().is_err());
    drop(guard);
    assert!(other.try_lock().is_ok());
}

#[test]
fn proposals_from_a_schedule_stay_pending() {
    use crate::companions::turn::{ReadRevisions, finalize_reply};
    let f = Fx::new(BrainSpec::default());
    let sid = f.add(every(5), "2026-12-26T12:00");
    request_run(f.data(), &f.id, &sid).unwrap();
    let c = f.claim("2026-12-26T12:00").unwrap();
    let raw = "どうぞ\n```bokka-proposal\n{\"target\":\"memory\",\"content\":\"- 覚える\"}\n```";
    let (reply, proposals) = finalize_reply(raw, &ReadRevisions::default()).unwrap();
    let exchange = ScheduledExchange {
        schedule_id: sid,
        prompt: "p".into(),
        reply,
        proposals,
        brain: None,
        now_ms: 1,
        elapsed_ms: 1,
    };
    finish_run(f.data(), &c, Ok(exchange), &jst("2026-12-26T12:00")).unwrap();
    let last = load_chat(f.data(), &f.id).unwrap().messages.pop().unwrap();
    assert_eq!(last.content, "どうぞ");
    assert_eq!(last.proposals[0].status, ProposalStatus::Pending);
    let c = load_companion(f.data(), &f.id).unwrap();
    assert_eq!(
        (c.memory.text, c.context.text),
        (String::new(), String::new())
    );
}
