//! `agy conversations`（Antigravity CLI の保存済み会話）の点検と圧縮。
//!
//! 会話の置き場は機械に 1 つで、VP の profile や repo をまたいで共有される。agy の `STATUS` は
//! VP が ACP で動かしている会話も `idle` と出す（agy 1.6.4 の実測）ので、使用中かどうかは VP の側で確かめる。
//!
//! 圧縮（`compact --yes <id...>`）だけを行い、削除（`clean`）とバックアップの削除は呼ばない。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::TimeZone;
use serde::Serialize;

use super::external::{External, RawRun, run_tool};
use crate::host::liveness::Liveness;

/// 最後の更新からこの時間を過ぎた会話だけを圧縮する。VP の外の端末で開いている会話は台帳に無いので、時間でも守る。
pub(crate) const MIN_IDLE: Duration = Duration::from_secs(24 * 3600);

// 1 回に渡す件数。無い id が 1 つでもあると agy は全件を断るので、小さく分けて直前に確かめ直す。
const BATCH: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Conversation {
    pub id: String,
    pub bytes: u64,
    pub modified: String,
    pub status: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Listing {
    pub conversations: Vec<Conversation>,
    pub total_bytes: u64,
    pub backup_bytes: u64,
    pub backup_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub(crate) struct AgyConversations {
    pub total: usize,
    pub total_bytes: u64,
    /// 圧縮前の原本（agy が残すバックアップ）の大きさ。圧縮するとここが増える
    pub backup_bytes: u64,
    /// 使用状況が分からない時は何も圧縮しない
    pub held: Option<String>,
    /// 件数と大きさは圧縮の対象。どれだけ縮むかは agy が実行するまで分からない
    pub candidates: usize,
    pub candidate_bytes: u64,
    pub in_use: usize,
    pub compacted: Vec<String>,
    pub error: Option<String>,
}

/// 点検と圧縮。`in_use` は VP が持つ会話 id を今の状態から集める（圧縮の直前にも呼び直す）。
pub(crate) fn tidy_conversations(
    bin: Option<&Path>,
    apply: bool,
    liveness: &Liveness,
    now: SystemTime,
    in_use: &dyn Fn() -> Result<BTreeSet<String>, String>,
) -> External<AgyConversations> {
    let Some(bin) = bin else {
        return External::Skipped {
            reason: "agy が見つかりません".to_string(),
        };
    };
    let listing = match list(bin) {
        Ok(l) => l,
        Err(reason) => return External::Failed { reason },
    };
    let mut out = AgyConversations {
        total: listing.conversations.len(),
        total_bytes: listing.total_bytes,
        backup_bytes: listing.backup_bytes,
        ..Default::default()
    };
    let held = match liveness {
        Liveness::Unknown(reason) => Err(reason.clone()),
        Liveness::Known(_) => in_use(),
    };
    let held = match held {
        Ok(ids) => ids,
        Err(reason) => {
            out.held = Some(reason);
            return External::Ok { data: out };
        }
    };
    let backed_up = match backed_up_ids(&listing) {
        Ok(ids) => ids,
        Err(reason) => return External::Failed { reason },
    };
    out.in_use = listing
        .conversations
        .iter()
        .filter(|c| held.contains(&c.id))
        .count();
    let candidates = eligible(&listing.conversations, &held, &backed_up, now);
    out.candidates = candidates.len();
    out.candidate_bytes = candidates.iter().map(|c| c.bytes).sum();
    if apply {
        let ids: Vec<String> = candidates.iter().map(|c| c.id.clone()).collect();
        if let Err(e) = compact(bin, &ids, now, in_use, &mut out.compacted) {
            out.error = Some(e);
        }
        if let Ok(after) = list(bin) {
            out.total_bytes = after.total_bytes;
            out.backup_bytes = after.backup_bytes;
        }
    }
    External::Ok { data: out }
}

/// 点検から圧縮までの間に開かれた会話・消えた会話を外すため、束ごとに一覧と使用中の id を取り直す。
fn compact(
    bin: &Path,
    ids: &[String],
    now: SystemTime,
    in_use: &dyn Fn() -> Result<BTreeSet<String>, String>,
    compacted: &mut Vec<String>,
) -> Result<(), String> {
    for batch in ids.chunks(BATCH) {
        let listing = list(bin)?;
        let backed_up = backed_up_ids(&listing)?;
        let held = in_use()?;
        let still: Vec<&str> = eligible(&listing.conversations, &held, &backed_up, now)
            .into_iter()
            .map(|c| c.id.as_str())
            .filter(|id| batch.iter().any(|b| b == id))
            .collect();
        // id を 1 つも付けない `compact` は全件が対象になる。
        if still.is_empty() {
            continue;
        }
        let mut args = vec!["conversations", "compact", "--yes"];
        args.extend(&still);
        let run = run_tool(bin, &args, &std::env::temp_dir())?;
        compacted.extend(parse_compacted(&run.stdout));
        succeeded(&run)?;
    }
    Ok(())
}

fn list(bin: &Path) -> Result<Listing, String> {
    let run = run_tool(
        bin,
        &["conversations", "list", "--limit", "0"],
        &std::env::temp_dir(),
    )?;
    succeeded(&run)?;
    parse_list(&run.stdout)
}

fn succeeded(run: &RawRun) -> Result<(), String> {
    if run.success {
        return Ok(());
    }
    let line = run
        .stderr
        .lines()
        .chain(run.stdout.lines())
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("終了コードが 0 以外（出力なし）");
    Err(format!("agy conversations: {line}"))
}

pub(crate) fn eligible<'a>(
    conversations: &'a [Conversation],
    in_use: &BTreeSet<String>,
    backed_up: &BTreeSet<String>,
    now: SystemTime,
) -> Vec<&'a Conversation> {
    conversations
        .iter()
        .filter(|c| {
            c.status == "idle"
                && !in_use.contains(&c.id)
                && !backed_up.contains(&c.id)
                && modified_at(&c.modified)
                    .and_then(|at| now.duration_since(at).ok())
                    .is_some_and(|age| age >= MIN_IDLE)
        })
        .collect()
}

// 一覧の時刻は地方時で、秒は切り捨てられている。その分の終わりに更新されたものとして数え、夏時間の切り替わりで
// 2 通りに読める時も新しい方を取る（どちらも圧縮を見送る側へ倒す）。
fn modified_at(text: &str) -> Option<SystemTime> {
    let naive = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M").ok()?;
    chrono::Local
        .from_local_datetime(&naive)
        .latest()
        .map(|at| SystemTime::from(at) + Duration::from_secs(60))
}

/// 表の形が変わった agy で対象を取り違えないよう、見出しの件数と読めた行数が合わなければ失敗にする。
pub(crate) fn parse_list(text: &str) -> Result<Listing, String> {
    if text.trim() == "No saved conversations found." {
        return Ok(Listing::default());
    }
    let unreadable = |what: &str| format!("agy conversations list の出力を読めません（{what}）");
    let (count, total) = text
        .lines()
        .find_map(|l| l.strip_prefix("Saved conversations: "))
        .and_then(|l| l.trim().strip_suffix(')')?.split_once(" (total "))
        .ok_or_else(|| unreadable("見出し"))?;
    let count: usize = count.parse().map_err(|_| unreadable("件数"))?;
    let total_bytes = parse_size(total).ok_or_else(|| unreadable("合計"))?;

    let is_row = |l: &str| l.split_whitespace().next().is_some_and(is_uuid);
    let mut conversations = Vec::new();
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().take(6).collect();
        if !is_row(line) {
            continue;
        }
        let [id, size, unit, date, time, status] = cols[..] else {
            return Err(unreadable(line));
        };
        conversations.push(Conversation {
            id: id.to_string(),
            bytes: parse_size(&format!("{size} {unit}")).ok_or_else(|| unreadable(line))?,
            modified: format!("{date} {time}"),
            status: status.to_string(),
        });
    }
    if conversations.len() != count {
        return Err(unreadable(&format!(
            "見出しは {count} 件、読めた行は {} 件",
            conversations.len()
        )));
    }

    let (mut backup_bytes, mut backup_dir) = (0, None);
    // 会話の題に同じ文が入っていても取り違えないよう、会話の行は除いて探す。
    if let Some(line) = text
        .lines()
        .find(|l| l.contains(" pre-compact backup(s) ") && !is_row(l))
    {
        let (size, dir) = line
            .split_once(" use ")
            .and_then(|(_, rest)| rest.trim_end().strip_suffix('.')?.split_once(" in "))
            .ok_or_else(|| unreadable(line))?;
        backup_bytes = parse_size(size).ok_or_else(|| unreadable(line))?;
        backup_dir = Some(PathBuf::from(dir));
    }
    Ok(Listing {
        conversations,
        total_bytes,
        backup_bytes,
        backup_dir,
    })
}

// 圧縮済みの会話は agy が飛ばす。一覧には印が無いので、原本の置き場の名前で見分けて候補の数から外す。
fn backed_up_ids(listing: &Listing) -> Result<BTreeSet<String>, String> {
    let Some(dir) = &listing.backup_dir else {
        return Ok(BTreeSet::new());
    };
    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("agy のバックアップを読めません（{}）: {e}", dir.display()))?;
    Ok(entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.strip_suffix(".db").map(str::to_string)
        })
        .collect())
}

fn parse_compacted(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .filter(|l| l.contains(" -> "))
        .filter_map(|l| l.split_whitespace().next())
        .filter(|id| is_uuid(id))
        .map(str::to_string)
        .collect()
}

fn parse_size(text: &str) -> Option<u64> {
    let (n, unit) = text.trim().split_once(' ')?;
    let scale: u64 = match unit {
        "B" => 1,
        "KB" => 1 << 10,
        "MB" => 1 << 20,
        "GB" => 1 << 30,
        "TB" => 1 << 40,
        _ => return None,
    };
    let n: f64 = n.parse().ok()?;
    (n.is_finite() && n >= 0.0).then_some((n * scale as f64) as u64)
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36 && uuid::Uuid::try_parse(s).is_ok()
}

/// VP が持つ会話 id。daemon の snapshot と、session の台帳（止まっている repo の会話も次に開くと続きから使う）を合わせる。
pub(crate) fn ids_held_by_vp(
    snapshot: &serde_json::Value,
    state_dirs: &[PathBuf],
) -> Result<BTreeSet<String>, String> {
    if !snapshot.get("repos").is_some_and(|r| r.is_array()) {
        return Err("daemon の lane 一覧を読めません".to_string());
    }
    let mut ids = BTreeSet::new();
    collect_uuids(&snapshot.to_string(), &mut ids);
    for dir in state_dirs {
        let dir = dir.join("conversation_sessions");
        let unreadable =
            |e: std::io::Error| format!("session の台帳を読めません（{}）: {e}", dir.display());
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(unreadable(e)),
        };
        for entry in entries {
            let path = entry.map_err(unreadable)?.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            match std::fs::read(&path) {
                Ok(raw) => collect_uuids(&String::from_utf8_lossy(&raw), &mut ids),
                // lane の削除と重なった。消えた台帳は何も持っていない。
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(unreadable(e)),
            }
        }
    }
    Ok(ids)
}

/// 会話の置き場は profile をまたいで共有なので、本番と dev の両方の台帳を見る。
pub(crate) fn state_dirs_of_all_profiles() -> Vec<PathBuf> {
    state_dirs_beside(crate::config::vp_state_dir())
}

fn state_dirs_beside(own: PathBuf) -> Vec<PathBuf> {
    let mut dirs = vec![own.clone()];
    if let Some(parent) = own.parent() {
        for name in ["vp", "vp-dev"] {
            let dir = parent.join(name);
            if dir != own {
                dirs.push(dir);
            }
        }
    }
    dirs
}

// 会話 id の入る欄は engine と世代で違う（`engine_session_id`、`sessions[].conversation`、`last_response` …）。
// 欄の名前で拾うと増えた時に漏れるので、UUID の形をしたものを全部拾う。拾いすぎても圧縮を見送るだけ。
fn collect_uuids(text: &str, out: &mut BTreeSet<String>) {
    out.extend(
        text.split(|c: char| !(c.is_ascii_hexdigit() || c == '-'))
            .filter(|t| is_uuid(t))
            .map(str::to_ascii_lowercase),
    );
}

#[cfg(test)]
#[path = "agy_tests.rs"]
pub(crate) mod tests;
