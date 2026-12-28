//! 育つ常駐 Bokka の予定 — `daily` / `every` / `once` の 3 種。GPUI 非依存。
//!
//! - 予定そのものは `bokka.kdl` の `schedule` ノード（人も書く）。
//! - 実行の記録は隣の `schedule-state.json`（VP だけが書く）。人の編集と衝突しない。
//! - 「次はいつか」は [`compute_next_run`] / [`next_slot`]（純粋計算）が決める。
//! - 実行権は [`claim_next`] が**走らせる前に**記録する。途中で落ちても同じ回をやり直さない。
//!
//! 逃した分の規則: 眠っている間に何回分過ぎていても、起きた後に走るのは 1 回だけ。
//! その次は、今より後の最初の時刻になる。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use chrono::{DateTime, Duration, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use club_kdl::{KdlDeserialize, KdlSerialize};
use serde::{Deserialize, Serialize};

use crate::chat::truncate_error_body;
use crate::companions::{
    BrainSpec, CompanionMeta, ScheduledExchange, append_scheduled_locked, companion_dir, io_err,
    read_capped, read_chat_locked, read_meta, update_meta_locked, validate_companion_id,
    write_capped, write_lock,
};
use crate::error::{BokkaError, Result};

pub const STATE_FILE: &str = "schedule-state.json";
/// 解析できなかった記録の退避先。
pub const CORRUPT_STATE_FILE: &str = "schedule-state.corrupt.json";
const MAX_STATE_BYTES: u64 = 256 * 1024;

pub const MAX_SCHEDULES: usize = 20;
pub const MAX_PROMPT_CHARS: usize = 2_000;
/// `every` の上限（1 週間）。
pub const MAX_EVERY_MINUTES: u32 = 7 * 24 * 60;
/// フロンティア頭脳の `every` の下限。
pub const MIN_FRONTIER_EVERY_MINUTES: u32 = 5;
/// フロンティア頭脳で自動実行できる回数（Bokka 1 体・1 日あたり、「今すぐ実行」を含む）。
pub const FRONTIER_DAILY_LIMIT: u32 = 24;

const AT_TIME: &str = "%H:%M";
const AT_DATE_TIME: &str = "%Y-%m-%dT%H:%M";
const INTERRUPTED: &str = "実行の途中で daemon が止まりました（この回はやり直しません）";

// ── 予定 ────────────────────────────────────────────────────────────────────────────────────

/// いつ走るか。時刻はすべてローカル時刻。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleSpec {
    Daily { at: NaiveTime },
    Every { minutes: u32 },
    Once { at: NaiveDateTime },
}

impl ScheduleSpec {
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Daily { .. } => "daily",
            Self::Every { .. } => "every",
            Self::Once { .. } => "once",
        }
    }

    /// 画面に出す周期。
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Daily { at } => format!("毎日 {}", at.format(AT_TIME)),
            Self::Every { minutes } => format!("{minutes} 分おき"),
            Self::Once { at } => format!("1 回だけ {}", at.format("%Y-%m-%d %H:%M")),
        }
    }

    /// 記録が今の内容のものかを見分ける鍵。`at` を書き換えたら、前の「実行済み」を引き継がない。
    fn key(&self) -> String {
        match self {
            Self::Daily { at } => format!("daily {}", at.format(AT_TIME)),
            Self::Every { minutes } => format!("every {minutes}"),
            Self::Once { at } => format!("once {}", at.format(AT_DATE_TIME)),
        }
    }

    fn id_base(&self) -> String {
        match self {
            Self::Daily { at } => format!("daily-{}", at.format("%H%M")),
            Self::Every { minutes } => format!("every-{minutes}m"),
            Self::Once { at } => format!("once-{}", at.format("%Y%m%d-%H%M")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    pub id: String,
    pub spec: ScheduleSpec,
    pub enabled: bool,
    pub prompt: String,
}

/// 外へ送る頭脳では、作っただけでは走らせない。
#[must_use]
pub const fn default_enabled(brain: &BrainSpec) -> bool {
    matches!(brain, BrainSpec::Local { .. })
}

fn invalid(id: &str, message: impl Into<String>) -> BokkaError {
    BokkaError::InvalidSchedule {
        id: id.to_string(),
        message: message.into(),
    }
}

/// `bokka.kdl` の `schedule` ノード。
#[derive(Debug, KdlDeserialize, KdlSerialize)]
#[kdl(name = "schedule")]
pub(crate) struct ScheduleNode {
    #[kdl(argument)]
    id: String,
    #[kdl(property)]
    kind: String,
    #[kdl(property)]
    at: Option<String>,
    #[kdl(property)]
    minutes: Option<u32>,
    #[kdl(property)]
    enabled: Option<bool>,
    #[kdl(property)]
    prompt: String,
}

impl From<&Schedule> for ScheduleNode {
    fn from(s: &Schedule) -> Self {
        let (at, minutes) = match &s.spec {
            ScheduleSpec::Daily { at } => (Some(at.format(AT_TIME).to_string()), None),
            ScheduleSpec::Every { minutes } => (None, Some(*minutes)),
            ScheduleSpec::Once { at } => (Some(at.format(AT_DATE_TIME).to_string()), None),
        };
        Self {
            id: s.id.clone(),
            kind: s.spec.kind().to_string(),
            at,
            minutes,
            enabled: Some(s.enabled),
            prompt: s.prompt.clone(),
        }
    }
}

impl ScheduleNode {
    pub(crate) fn into_schedule(self, brain: &BrainSpec) -> Result<Schedule> {
        let id = self.id;
        let at = self.at.as_deref();
        let spec = match (self.kind.as_str(), at, self.minutes) {
            ("daily", Some(raw), None) => ScheduleSpec::Daily {
                at: parse_time(raw).ok_or_else(|| {
                    invalid(&id, format!("at=\"{raw}\" は HH:MM で書いてください"))
                })?,
            },
            ("once", Some(raw), None) => ScheduleSpec::Once {
                at: parse_date_time(raw).ok_or_else(|| {
                    invalid(
                        &id,
                        format!("at=\"{raw}\" は YYYY-MM-DDTHH:MM で書いてください"),
                    )
                })?,
            },
            ("every", None, Some(minutes)) => ScheduleSpec::Every { minutes },
            ("daily" | "once", ..) => return Err(invalid(&id, "at だけを指定してください")),
            ("every", ..) => return Err(invalid(&id, "minutes だけを指定してください")),
            (other, ..) => return Err(invalid(&id, format!("未知の kind \"{other}\""))),
        };
        Ok(Schedule {
            id,
            spec,
            enabled: self.enabled.unwrap_or_else(|| default_enabled(brain)),
            prompt: self.prompt,
        })
    }
}

/// `HH:MM`（桁を省いた `8:00` は受けない）。
#[must_use]
pub fn parse_time(raw: &str) -> Option<NaiveTime> {
    let t = NaiveTime::parse_from_str(raw, AT_TIME).ok()?;
    (t.format(AT_TIME).to_string() == raw).then_some(t)
}

/// `YYYY-MM-DDTHH:MM`。
#[must_use]
pub fn parse_date_time(raw: &str) -> Option<NaiveDateTime> {
    let t = NaiveDateTime::parse_from_str(raw, AT_DATE_TIME).ok()?;
    (t.format(AT_DATE_TIME).to_string() == raw).then_some(t)
}

fn validate_one(brain: &BrainSpec, s: &Schedule) -> Result<()> {
    validate_companion_id(&s.id).map_err(|e| invalid(&s.id, e.to_string()))?;
    let chars = s.prompt.chars().count();
    if s.prompt.trim().is_empty() || chars > MAX_PROMPT_CHARS {
        return Err(invalid(
            &s.id,
            format!("内容は 1〜{MAX_PROMPT_CHARS} 文字で書いてください"),
        ));
    }
    if let ScheduleSpec::Every { minutes } = s.spec {
        if !(1..=MAX_EVERY_MINUTES).contains(&minutes) {
            return Err(invalid(
                &s.id,
                format!("間隔は 1〜{MAX_EVERY_MINUTES} 分で指定してください"),
            ));
        }
        // OFF の間は許す。ローカルで作った短い予定を、頭脳の切り替えで壊さないため。
        if s.enabled && is_too_frequent(brain, minutes) {
            return Err(invalid(
                &s.id,
                format!("外部の頭脳では {MIN_FRONTIER_EVERY_MINUTES} 分以上あけてください"),
            ));
        }
    }
    Ok(())
}

const fn is_too_frequent(brain: &BrainSpec, minutes: u32) -> bool {
    matches!(brain, BrainSpec::Frontier { .. }) && minutes < MIN_FRONTIER_EVERY_MINUTES
}

pub(crate) fn validate_schedules(brain: &BrainSpec, schedules: &[Schedule]) -> Result<()> {
    if schedules.len() > MAX_SCHEDULES {
        return Err(invalid(
            &schedules[MAX_SCHEDULES].id,
            format!("予定は {MAX_SCHEDULES} 件までです"),
        ));
    }
    let mut seen = BTreeSet::new();
    for s in schedules {
        validate_one(brain, s)?;
        if !seen.insert(s.id.as_str()) {
            return Err(invalid(&s.id, "ID が重複しています"));
        }
    }
    Ok(())
}

// ── 次はいつか（純粋計算） ──────────────────────────────────────────────────────────────────

/// ローカル時刻を瞬間に直す。夏時間で飛んだ時刻は直後の実在する時刻に、
/// 2 回ある時刻は早い方にする。
fn resolve_local<Tz: TimeZone>(tz: &Tz, at: NaiveDateTime) -> Option<DateTime<Utc>> {
    (0..=240).find_map(|m| {
        let t = at.checked_add_signed(Duration::minutes(m))?;
        match tz.from_local_datetime(&t) {
            LocalResult::Single(x) | LocalResult::Ambiguous(x, _) => Some(x.with_timezone(&Utc)),
            LocalResult::None => None,
        }
    })
}

/// 次に走る時刻。
///
/// - `daily`: `now` より後の、最初の `at`。
/// - `every`: 前回から `minutes` 後。それも過ぎていれば、今から `minutes` 後。
/// - `once`: `at`（過ぎていてもそのまま返す）。`at` 以降に走っていれば `None`。
/// - OFF なら `None`。
#[must_use]
pub fn compute_next_run<Tz: TimeZone>(
    schedule: &Schedule,
    now_local: &DateTime<Tz>,
    last_run_at: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    if !schedule.enabled {
        return None;
    }
    let (tz, now) = (now_local.timezone(), now_local.with_timezone(&Utc));
    match schedule.spec {
        ScheduleSpec::Daily { at } => {
            let mut day = now_local.date_naive();
            // 日付変更線をまたぐ等で 1 日まるごと無い土地があるので、数日先まで見る。
            for _ in 0..4 {
                if let Some(t) = resolve_local(&tz, day.and_time(at)).filter(|t| *t > now) {
                    return Some(t);
                }
                day = day.succ_opt()?;
            }
            None
        }
        ScheduleSpec::Every { minutes } => {
            let step = Duration::minutes(i64::from(minutes));
            let latest = now.checked_add_signed(step)?;
            // 時計が巻き戻ると前回が未来になる。1 周期より先には延ばさない。
            last_run_at
                .and_then(|l| l.checked_add_signed(step))
                .filter(|t| (now + Duration::nanoseconds(1)..=latest).contains(t))
                .or(Some(latest))
        }
        ScheduleSpec::Once { at } => {
            let at = resolve_local(&tz, at)?;
            // `at` より前の「今すぐ実行」は試し打ちなので、本番を消費しない。
            last_run_at.is_none_or(|l| l < at).then_some(at)
        }
    }
}

/// 記録してある `stored` を今の状況に合わせる。`now` 以前なら「期日が来ている」。
///
/// 過ぎた `stored` は、逃した 1 回分としてそのまま返す。何回分過ぎていても `stored` は 1 つなので、
/// まとめて連発しない。
fn next_slot<Tz: TimeZone>(
    s: &Schedule,
    now_local: &DateTime<Tz>,
    stored: Option<DateTime<Utc>>,
    last: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    let now = now_local.with_timezone(&Utc);
    let fresh = compute_next_run(s, now_local, last)?;
    match stored {
        Some(t) if t <= now => Some(t),
        // まだ 1 度も走っていない `every` を、見るたびに先送りしない。
        Some(t) if matches!(s.spec, ScheduleSpec::Every { .. }) => Some(t.min(fresh)),
        // `daily` / `once` は毎回計算し直す（端末のタイムゾーンが変わっても現地時刻で走る）。
        _ => Some(fresh),
    }
}

// ── 実行の記録 ──────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Running,
    Ok,
    Error,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScheduleRun {
    /// この記録を付けた時の予定の内容（[`ScheduleSpec::key`]）。
    pub spec_key: String,
    pub last_run_at: Option<DateTime<Utc>>,
    pub last_status: Option<RunStatus>,
    pub last_error: Option<String>,
    pub next_run_at: Option<DateTime<Utc>>,
    /// [`ScheduleState::day`] に走った回数。
    pub run_count_today: u32,
    /// GUI の「今すぐ実行」。daemon が拾って倒す。
    pub run_requested: bool,
}

/// `schedule-state.json` の中身。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScheduleState {
    pub runs: BTreeMap<String, ScheduleRun>,
    /// 予定が書いた、まだ見ていない返事がある。
    pub unread: bool,
    /// 予定が書いた最後の返事の ID。画面が取り込んだ所までだけを既読にするために使う。
    pub last_reply_id: Option<u64>,
    /// 回数を数えている日（ローカル）。
    pub day: Option<NaiveDate>,
    /// その日にフロンティア頭脳で走った回数。予定を消しても減らない。
    pub frontier_runs_today: u32,
}

impl ScheduleState {
    fn roll_day(&mut self, today: NaiveDate) {
        if self.day == Some(today) {
            return;
        }
        self.day = Some(today);
        self.frontier_runs_today = 0;
        for r in self.runs.values_mut() {
            r.run_count_today = 0;
        }
    }
}

fn parse_state(dir: &Path) -> Result<Option<ScheduleState>> {
    match read_capped(dir, STATE_FILE, MAX_STATE_BYTES) {
        Ok(None) => Ok(Some(ScheduleState::default())),
        Ok(Some(bytes)) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(BokkaError::CompanionFileTooLarge { .. }) => Ok(None),
        Err(e) => Err(e),
    }
}

/// 表示用に読む。壊れていれば空として返し、ファイルには触らない。
pub fn read_schedule_state(data_dir: &Path, id: &str) -> Result<ScheduleState> {
    Ok(parse_state(&companion_dir(data_dir, id)?)?.unwrap_or_default())
}

fn read_state_locked(dir: &Path, id: &str) -> Result<ScheduleState> {
    if let Some(state) = parse_state(dir)? {
        return Ok(state);
    }
    let from = dir.join(STATE_FILE);
    fs::rename(&from, dir.join(CORRUPT_STATE_FILE))
        .map_err(|e| io_err("壊れた予定の記録の退避", &from, e))?;
    tracing::warn!(id, "予定の記録を解析できないため退避しました");
    Ok(ScheduleState::default())
}

fn write_state_locked(dir: &Path, state: &ScheduleState) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(state).map_err(|e| BokkaError::Json {
        context: STATE_FILE.to_string(),
        source: e,
    })?;
    write_capped(dir, STATE_FILE, &bytes, MAX_STATE_BYTES)
}

/// 待っている「今すぐ実行」をすべて取り消す。呼び出し側が [`write_lock`] を持っていること。
pub(crate) fn withdraw_requests_locked(dir: &Path, id: &str) -> Result<()> {
    let mut state = read_state_locked(dir, id)?;
    let mut changed = false;
    for run in state.runs.values_mut() {
        changed |= std::mem::take(&mut run.run_requested);
    }
    if changed {
        write_state_locked(dir, &state)?;
    }
    Ok(())
}

/// `seen`（画面が取り込んだ最後の返事の ID）まで既読にし、未読が残っていなければ `true`。
/// 画面が読んだ後に届いた返事があれば、未読のまま残す。
pub fn clear_unread(data_dir: &Path, id: &str, seen: u64) -> Result<bool> {
    let _guard = write_lock(data_dir)?;
    let dir = companion_dir(data_dir, id)?;
    let mut state = read_state_locked(&dir, id)?;
    if !state.unread {
        return Ok(true);
    }
    // 会話が作り直されて、その返事がもう無い時は、見ようがないので消す。
    if let Some(latest) = state.last_reply_id.filter(|latest| *latest > seen)
        && read_chat_locked(&dir, id)?
            .messages
            .iter()
            .any(|m| m.id == latest)
    {
        return Ok(false);
    }
    state.unread = false;
    write_state_locked(&dir, &state)?;
    Ok(true)
}

// ── 人の操作 ────────────────────────────────────────────────────────────────────────────────

fn find_mut<'a>(meta: &'a mut CompanionMeta, id: &str) -> Result<&'a mut Schedule> {
    meta.schedules
        .iter_mut()
        .find(|s| s.id == id)
        .ok_or_else(|| BokkaError::ScheduleNotFound { id: id.to_string() })
}

/// `once` がもう走らない理由（まだ走るなら `None`）。
fn once_is_over<Tz: TimeZone>(
    s: &Schedule,
    now: &DateTime<Tz>,
    last: Option<DateTime<Utc>>,
) -> Option<&'static str> {
    let ScheduleSpec::Once { at } = s.spec else {
        return None;
    };
    let at = resolve_local(&now.timezone(), at)?;
    if last.is_some_and(|l| l >= at) {
        Some("実行済みです。もう一度使う時は新しく作ってください")
    } else if at <= now.with_timezone(&Utc) {
        Some("時刻を過ぎています。これから来る日時を指定してください")
    } else {
        None
    }
}

/// 予定を足す。ID は内容から作る。
pub fn add_schedule<Tz: TimeZone>(
    data_dir: &Path,
    companion_id: &str,
    spec: ScheduleSpec,
    prompt: &str,
    now: &DateTime<Tz>,
) -> Result<Schedule> {
    let _guard = write_lock(data_dir)?;
    let dir = companion_dir(data_dir, companion_id)?;
    let mut state = read_state_locked(&dir, companion_id)?;
    let mut added = None;
    update_meta_locked(&dir, companion_id, |meta| {
        let base = spec.id_base();
        let id = (1..)
            .map(|n| match n {
                1 => base.clone(),
                n => format!("{base}-{n}"),
            })
            .find(|id| meta.schedules.iter().all(|s| s.id != *id))
            .unwrap_or(base);
        let schedule = Schedule {
            id,
            spec,
            enabled: default_enabled(&meta.brain),
            prompt: prompt.trim().to_string(),
        };
        if let Some(reason) = once_is_over(&schedule, now, None) {
            return Err(invalid(&schedule.id, reason));
        }
        // OFF で作るとしても、この頭脳では ON にできない予定は最初から断る。
        validate_one(
            &meta.brain,
            &Schedule {
                enabled: true,
                ..schedule.clone()
            },
        )?;
        meta.schedules.push(schedule.clone());
        added = Some(schedule);
        Ok(())
    })?;
    let schedule = added.ok_or_else(|| BokkaError::ScheduleNotFound { id: String::new() })?;
    // 見回りが来る前に眠っても、最初の回を取りこぼさない。
    state.runs.insert(
        schedule.id.clone(),
        ScheduleRun {
            spec_key: schedule.spec.key(),
            next_run_at: compute_next_run(&schedule, now, None),
            ..ScheduleRun::default()
        },
    );
    write_state_locked(&dir, &state)?;
    Ok(schedule)
}

/// ON / OFF を切り替える。OFF の間に過ぎた分は、ON に戻しても走らない。
/// OFF にすると、待っている「今すぐ実行」も取り消す。
pub fn set_schedule_enabled<Tz: TimeZone>(
    data_dir: &Path,
    companion_id: &str,
    schedule_id: &str,
    enabled: bool,
    now: &DateTime<Tz>,
) -> Result<()> {
    let _guard = write_lock(data_dir)?;
    let dir = companion_dir(data_dir, companion_id)?;
    let mut state = read_state_locked(&dir, companion_id)?;
    let before = state.clone();
    update_meta_locked(&dir, companion_id, |meta| {
        let s = find_mut(meta, schedule_id)?;
        let run = run_for(&mut state.runs, s);
        let last = run.last_run_at;
        if enabled && let Some(reason) = once_is_over(s, now, last) {
            return Err(invalid(schedule_id, reason));
        }
        s.enabled = enabled;
        run.run_requested &= enabled;
        run.next_run_at = compute_next_run(s, now, last);
        Ok(())
    })?;
    if state != before {
        write_state_locked(&dir, &state)?;
    }
    Ok(())
}

/// 予定の記録を出す。内容（周期・時刻）が変わっていたら、その日の回数だけ残して作り直す。
fn run_for<'a>(runs: &'a mut BTreeMap<String, ScheduleRun>, s: &Schedule) -> &'a mut ScheduleRun {
    let run = runs.entry(s.id.clone()).or_default();
    let key = s.spec.key();
    if run.spec_key != key {
        *run = ScheduleRun {
            spec_key: key,
            run_count_today: run.run_count_today,
            ..ScheduleRun::default()
        };
    }
    run
}

/// 予定を消す。会話に残った返事はそのまま。
pub fn delete_schedule(data_dir: &Path, companion_id: &str, schedule_id: &str) -> Result<()> {
    let _guard = write_lock(data_dir)?;
    let dir = companion_dir(data_dir, companion_id)?;
    update_meta_locked(&dir, companion_id, |meta| {
        find_mut(meta, schedule_id)?;
        meta.schedules.retain(|s| s.id != schedule_id);
        Ok(())
    })?;
    let mut state = read_state_locked(&dir, companion_id)?;
    if state.runs.remove(schedule_id).is_some() {
        write_state_locked(&dir, &state)?;
    }
    Ok(())
}

/// 「今すぐ実行」を頼む。走らせるのは daemon なので、他の予定と重ならない。OFF の予定にも頼める。
pub fn request_run(data_dir: &Path, companion_id: &str, schedule_id: &str) -> Result<()> {
    let _guard = write_lock(data_dir)?;
    let dir = companion_dir(data_dir, companion_id)?;
    let mut meta = read_meta(&dir, companion_id)?;
    let schedule = find_mut(&mut meta, schedule_id)?.clone();
    if !meta.enabled {
        return Err(invalid(schedule_id, "休止中の Bokka では実行できません"));
    }
    let mut state = read_state_locked(&dir, companion_id)?;
    run_for(&mut state.runs, &schedule).run_requested = true;
    write_state_locked(&dir, &state)
}

// ── daemon の実行権 ─────────────────────────────────────────────────────────────────────────

/// 走らせると決めた 1 回。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    pub companion_id: String,
    pub schedule: Schedule,
    /// 実行権を取った時の頭脳。走らせる直前に変わっていたら、送らずにやめる。
    pub brain: BrainSpec,
    pub claimed_at: DateTime<Utc>,
}

/// 期日が来た予定を 1 つ選び、「走った」と記録してから返す。
///
/// supervisor のロックを持つ 1 本だけが呼ぶ。`tried` は今回の見回りで扱った予定で、
/// 二度は選ばない（短い `every` が他の予定を待たせ続けないため）。
pub fn claim_next<Tz: TimeZone>(
    data_dir: &Path,
    companion_id: &str,
    tried: &mut BTreeSet<String>,
    now_local: &DateTime<Tz>,
) -> Result<Option<Claim>> {
    let _guard = write_lock(data_dir)?;
    let dir = companion_dir(data_dir, companion_id)?;
    let meta = read_meta(&dir, companion_id)?;
    let before = read_state_locked(&dir, companion_id)?;
    let mut state = before.clone();
    let now = now_local.with_timezone(&Utc);
    let is_frontier = matches!(meta.brain, BrainSpec::Frontier { .. });

    if !meta.schedules.is_empty() {
        state.roll_day(now_local.date_naive());
    }
    state
        .runs
        .retain(|id, _| meta.schedules.iter().any(|s| s.id == *id));
    let mut finished_once = Vec::new();
    let mut claim = None;

    for s in &meta.schedules {
        let run = run_for(&mut state.runs, s);
        // 走らせるのは自分だけなので、ここに残っている「実行中」は前の daemon の置き土産。
        if run.last_status == Some(RunStatus::Running) {
            run.last_status = Some(RunStatus::Error);
            run.last_error = Some(INTERRUPTED.to_string());
        }
        if !meta.enabled {
            run.next_run_at = None;
            run.run_requested = false;
            continue;
        }
        run.next_run_at = next_slot(s, now_local, run.next_run_at, run.last_run_at);
        if s.enabled && run.next_run_at.is_none() && matches!(s.spec, ScheduleSpec::Once { .. }) {
            finished_once.push(s.clone());
        }
        let due = run.next_run_at.is_some_and(|t| t <= now);
        if !(due || run.run_requested) || claim.is_some() || !tried.insert(s.id.clone()) {
            continue;
        }
        run.run_requested = false;
        run.last_run_at = Some(now);
        run.next_run_at = compute_next_run(s, now_local, run.last_run_at);
        if is_frontier && state.frontier_runs_today >= FRONTIER_DAILY_LIMIT {
            run.last_status = Some(RunStatus::Error);
            run.last_error = Some(format!(
                "外部の頭脳での自動実行が 1 日の上限（{FRONTIER_DAILY_LIMIT} 回）に達したため、見送りました"
            ));
            continue;
        }
        state.frontier_runs_today += u32::from(is_frontier);
        run.run_count_today = run.run_count_today.saturating_add(1);
        run.last_status = Some(RunStatus::Running);
        run.last_error = None;
        claim = Some(Claim {
            companion_id: companion_id.to_string(),
            schedule: s.clone(),
            brain: meta.brain.clone(),
            claimed_at: now,
        });
    }

    if state != before {
        write_state_locked(&dir, &state)?;
    }
    if !finished_once.is_empty() {
        disable_locked(&dir, companion_id, &finished_once)?;
    }
    Ok(claim)
}

/// 終わった `once` を OFF にする。その間に人が時刻を書き換えていたら触らない。
fn disable_locked(dir: &Path, companion_id: &str, done: &[Schedule]) -> Result<()> {
    update_meta_locked(dir, companion_id, |meta| {
        for s in &mut meta.schedules {
            s.enabled &= !done.iter().any(|d| d.id == s.id && d.spec == s.spec);
        }
        Ok(())
    })?;
    Ok(())
}

/// 結果を記録する。成功なら会話に足して未読にし、失敗なら理由だけを残す（会話は汚さない）。
///
/// 走っている間に予定や Bokka が消されていたら、結果ごと捨てる。同じ ID で作り直された
/// 別の Bokka に、前の Bokka の返事を混ぜないため。
pub fn finish_run<Tz: TimeZone>(
    data_dir: &Path,
    claim: &Claim,
    outcome: std::result::Result<ScheduledExchange, String>,
    now_local: &DateTime<Tz>,
) -> Result<()> {
    let _guard = write_lock(data_dir)?;
    let id = claim.companion_id.as_str();
    let dir = companion_dir(data_dir, id)?;
    let mut state = read_state_locked(&dir, id)?;
    // 正本は `bokka.kdl`。手で消された予定は記録が残っているので、記録だけでは気づけない。
    // 書きかけなどで読めない時は、消されたとは見なさない。
    let is_deleted = read_meta(&dir, id)
        .is_ok_and(|meta| meta.schedules.iter().all(|s| s.id != claim.schedule.id));
    let is_mine = |r: &&mut ScheduleRun| r.last_run_at == Some(claim.claimed_at);
    if is_deleted
        || state
            .runs
            .get_mut(&claim.schedule.id)
            .filter(is_mine)
            .is_none()
    {
        return Ok(());
    }
    let outcome = outcome.and_then(|exchange| {
        append_scheduled_locked(&dir, id, exchange)
            .map_err(|e| format!("返事を会話に保存できません: {e}"))
    });
    if let Ok(reply_id) = &outcome {
        state.unread = true;
        state.last_reply_id = Some(*reply_id);
    }
    if let Some(run) = state.runs.get_mut(&claim.schedule.id) {
        run.last_status = Some(if outcome.is_ok() {
            RunStatus::Ok
        } else {
            RunStatus::Error
        });
        run.last_error = outcome.err().map(|e| truncate_error_body(&e));
        // 周期より長くかかった `every` が、終わった直後にまた走らないようにする。
        // `daily` は、直前の「今すぐ実行」がその時刻をまたいでも、本来の回を残す。
        if matches!(claim.schedule.spec, ScheduleSpec::Every { .. })
            && run
                .next_run_at
                .is_some_and(|t| t <= now_local.with_timezone(&Utc))
        {
            run.next_run_at = compute_next_run(&claim.schedule, now_local, run.last_run_at);
        }
    }
    write_state_locked(&dir, &state)?;
    let is_done_once = matches!(claim.schedule.spec, ScheduleSpec::Once { .. })
        && compute_next_run(&claim.schedule, now_local, Some(claim.claimed_at)).is_none();
    if is_done_once && claim.schedule.enabled {
        disable_locked(&dir, id, std::slice::from_ref(&claim.schedule))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
