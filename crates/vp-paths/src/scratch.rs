//! 揮発物（スクショ・検証ログ・一時メモ）の置き場と TTL 回収。
//!
//! repo の中（特に `.vp/`）に一時物を置かないため、VP が書く一時出力はすべて
//! `<state>/scratch/` の下へ寄せ、古いものは mtime で自動回収する。

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// 既定の保持日数。これより古い一時物は GC が消す。
pub const DEFAULT_SCRATCH_TTL_DAYS: u64 = 7;

/// `vp tidy --apply` が `.vp/` の規約外エントリを退避する先（`<repo>/legacy-vp/<timestamp>/`）。
///
/// 退避したファイルは元の mtime を持ったまま来るので、ファイル単位で期限を数えると
/// 退避した直後の GC で消えてしまう。この下だけは `<timestamp>` ディレクトリ単位で、
/// そのディレクトリの mtime（= 退避した時刻）から期限を数える。
pub const LEGACY_VP_DIR: &str = "legacy-vp";

pub fn vp_scratch_dir() -> PathBuf {
    crate::vp_state_dir().join("scratch")
}

pub fn vp_repo_scratch_dir(repo_name: &str) -> PathBuf {
    vp_scratch_dir().join(sanitize_scratch_segment(repo_name))
}

/// path の 1 区切りとして安全な名前にする。`/` や `..` で scratch の外へ出られないようにする。
pub fn sanitize_scratch_segment(name: &str) -> String {
    let mapped: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if mapped.is_empty() || mapped.chars().all(|c| c == '.') {
        format!("_{}", mapped.replace('.', "-"))
    } else {
        mapped
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ScratchGcReport {
    /// 期限切れのファイル（symlink 自体を含む）の数
    pub files: usize,
    /// 期限切れで消える（dry-run では消える予定の）ディレクトリの数
    pub dirs: usize,
    pub bytes: u64,
    pub errors: Vec<String>,
}

/// `root` の下の期限切れの一時物を数え、`apply` なら消す。`root` 自体は消さない。
///
/// - 期限は mtime 基準。未来の mtime は期限切れにしない
/// - symlink は辿らない（link 自体を 1 ファイルとして扱う）
/// - ディレクトリは、中身がすべて期限切れで消え、かつ自分の mtime も期限切れの時だけ消す
pub fn gc_scratch(root: &Path, ttl: Duration, now: SystemTime, apply: bool) -> ScratchGcReport {
    let mut report = ScratchGcReport::default();
    if !root.is_dir() {
        return report;
    }
    let gc = Gc { ttl, now, apply };
    gc.walk(root, &mut report);
    report
}

struct Gc {
    ttl: Duration,
    now: SystemTime,
    apply: bool,
}

impl Gc {
    fn expired(&self, mtime: std::io::Result<SystemTime>) -> bool {
        match mtime {
            Ok(t) => self.now.duration_since(t).is_ok_and(|age| age >= self.ttl),
            Err(_) => false,
        }
    }

    /// 戻り値: 走査後に `dir` が空になる（dry-run では「なる予定」）か。
    fn walk(&self, dir: &Path, report: &mut ScratchGcReport) -> bool {
        let entries = match std::fs::read_dir(dir) {
            Ok(it) => it,
            Err(e) => {
                report.errors.push(format!("{}: {e}", dir.display()));
                return false;
            }
        };
        let mut all_gone = true;
        for entry in entries.flatten() {
            let path = entry.path();
            let md = match std::fs::symlink_metadata(&path) {
                Ok(md) => md,
                Err(e) => {
                    report.errors.push(format!("{}: {e}", path.display()));
                    all_gone = false;
                    continue;
                }
            };
            let gone = if md.is_dir() {
                if entry.file_name() == LEGACY_VP_DIR {
                    self.walk_legacy(&path, md.modified(), report)
                } else {
                    self.walk_dir(&path, md.modified(), report)
                }
            } else {
                self.visit_file(&path, &md, report)
            };
            all_gone &= gone;
        }
        all_gone
    }

    fn visit_file(
        &self,
        path: &Path,
        md: &std::fs::Metadata,
        report: &mut ScratchGcReport,
    ) -> bool {
        if !self.expired(md.modified()) {
            return false;
        }
        if self.apply
            && let Err(e) = std::fs::remove_file(path)
        {
            report.errors.push(format!("{}: {e}", path.display()));
            return false;
        }
        report.files += 1;
        report.bytes += md.len();
        true
    }

    // 中のファイルを消すと dir の mtime が今に変わるので、自分の mtime は走査の前に読んだ値で見る。
    fn walk_dir(
        &self,
        path: &Path,
        mtime_before: std::io::Result<SystemTime>,
        report: &mut ScratchGcReport,
    ) -> bool {
        let empty = self.walk(path, report);
        if !(empty && self.expired(mtime_before)) {
            return false;
        }
        if self.apply
            && let Err(e) = std::fs::remove_dir(path)
        {
            report.errors.push(format!("{}: {e}", path.display()));
            return false;
        }
        report.dirs += 1;
        true
    }

    fn walk_legacy(
        &self,
        path: &Path,
        mtime_before: std::io::Result<SystemTime>,
        report: &mut ScratchGcReport,
    ) -> bool {
        let entries = match std::fs::read_dir(path) {
            Ok(it) => it,
            Err(e) => {
                report.errors.push(format!("{}: {e}", path.display()));
                return false;
            }
        };
        let mut all_gone = true;
        for entry in entries.flatten() {
            let unit = entry.path();
            let Ok(md) = std::fs::symlink_metadata(&unit) else {
                all_gone = false;
                continue;
            };
            if !self.expired(md.modified()) {
                all_gone = false;
                continue;
            }
            let (files, bytes) = measure(&unit);
            let removed = if !self.apply {
                Ok(())
            } else if md.is_dir() {
                // std の remove_dir_all は symlink を辿らない（link 自体だけを消す）。
                std::fs::remove_dir_all(&unit)
            } else {
                std::fs::remove_file(&unit)
            };
            match removed {
                Ok(()) => {
                    report.files += files;
                    report.bytes += bytes;
                    if md.is_dir() {
                        report.dirs += 1;
                    }
                }
                Err(e) => {
                    report.errors.push(format!("{}: {e}", unit.display()));
                    all_gone = false;
                }
            }
        }
        if !(all_gone && self.expired(mtime_before)) {
            return false;
        }
        if self.apply
            && let Err(e) = std::fs::remove_dir(path)
        {
            report.errors.push(format!("{}: {e}", path.display()));
            return false;
        }
        report.dirs += 1;
        true
    }
}

/// symlink を辿らずにファイル数とサイズを数える。
pub fn measure(path: &Path) -> (usize, u64) {
    let Ok(md) = std::fs::symlink_metadata(path) else {
        return (0, 0);
    };
    if !md.is_dir() {
        return (1, md.len());
    }
    let mut files = 0usize;
    let mut bytes = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let (f, b) = measure(&entry.path());
            files += f;
            bytes += b;
        }
    }
    (files, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File, FileTimes};

    const DAY: Duration = Duration::from_secs(86_400);

    fn set_mtime(path: &Path, t: SystemTime) {
        let f = File::options()
            .write(true)
            .open(path)
            .or_else(|_| File::open(path))
            .unwrap();
        f.set_times(FileTimes::new().set_modified(t)).unwrap();
    }

    fn write_aged(path: &Path, body: &str, t: SystemTime) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, body).unwrap();
        set_mtime(path, t);
    }

    #[test]
    fn scratch_dir_lives_under_state_dir() {
        assert_eq!(vp_scratch_dir(), crate::vp_state_dir().join("scratch"));
        assert_eq!(
            vp_repo_scratch_dir("vantage-point"),
            vp_scratch_dir().join("vantage-point")
        );
    }

    #[test]
    fn repo_scratch_dir_cannot_escape_scratch_root() {
        for evil in ["..", ".", "", "../../etc", "a/b", "/abs", "a\\b", "..\\x"] {
            let p = vp_repo_scratch_dir(evil);
            assert_eq!(
                p.parent(),
                Some(vp_scratch_dir().as_path()),
                "1 区切りに収まる: {evil:?} → {}",
                p.display()
            );
            let seg = p.file_name().unwrap().to_str().unwrap();
            assert!(
                seg != "." && seg != ".." && !seg.is_empty(),
                "特別な区切りにならない: {evil:?} → {seg:?}"
            );
        }
        assert_eq!(sanitize_scratch_segment("creo.memories"), "creo.memories");
        assert_eq!(sanitize_scratch_segment("日本語"), "---");
    }

    #[test]
    fn gc_removes_only_expired_files_and_keeps_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let now = SystemTime::now();
        write_aged(&root.join("old.png"), "12345", now - 8 * DAY);
        write_aged(&root.join("fresh.png"), "1", now - DAY);
        write_aged(&root.join("future.png"), "1", now + DAY);

        let dry = gc_scratch(root, 7 * DAY, now, false);
        assert_eq!((dry.files, dry.bytes), (1, 5), "dry-run は数えるだけ");
        assert!(root.join("old.png").exists(), "dry-run では消さない");

        let applied = gc_scratch(root, 7 * DAY, now, true);
        assert_eq!(applied.files, 1);
        assert!(!root.join("old.png").exists(), "期限切れは消える");
        assert!(root.join("fresh.png").exists(), "期限内は残る");
        assert!(
            root.join("future.png").exists(),
            "未来の mtime は期限切れにしない"
        );
        assert!(root.exists(), "root 自体は消さない");
        assert!(applied.errors.is_empty(), "{:?}", applied.errors);
    }

    #[test]
    fn gc_removes_dirs_that_become_empty_only_when_old() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let now = SystemTime::now();
        write_aged(&root.join("repo/shots/a.png"), "x", now - 9 * DAY);
        set_mtime(&root.join("repo/shots"), now - 9 * DAY);
        set_mtime(&root.join("repo"), now - 9 * DAY);
        fs::create_dir_all(root.join("new-empty")).unwrap();

        let dry = gc_scratch(root, 7 * DAY, now, false);
        assert_eq!((dry.files, dry.dirs), (1, 2), "空になる古い dir を予測する");

        let applied = gc_scratch(root, 7 * DAY, now, true);
        assert_eq!((applied.files, applied.dirs), (1, 2));
        assert!(!root.join("repo").exists(), "中身ごと古い dir は消える");
        assert!(
            root.join("new-empty").exists(),
            "作ったばかりの空 dir は消さない（書き込み直前の dir を奪わない）"
        );
    }

    #[cfg(unix)]
    #[test]
    fn gc_does_not_follow_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        write_aged(&outside.path().join("precious.txt"), "keep", now - 30 * DAY);
        let root = tmp.path();
        let link = root.join("link");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();

        // link 自体の mtime は作成時刻（新しい）なので、link も残る。
        let applied = gc_scratch(root, 7 * DAY, now, true);
        assert!(
            outside.path().join("precious.txt").exists(),
            "symlink の先は scratch の外 — 辿って消してはいけない"
        );
        assert!(link.symlink_metadata().is_ok(), "新しい link は残る");
        assert_eq!(applied.files, 0);

        // link が古くなれば link 自体だけを消す。
        let later = now + 30 * DAY;
        let applied = gc_scratch(root, 7 * DAY, later, true);
        assert_eq!(applied.files, 1, "link 自体を 1 件として数える");
        assert!(link.symlink_metadata().is_err(), "link は消える");
        assert!(outside.path().join("precious.txt").exists(), "先は残る");
    }

    #[cfg(unix)]
    #[test]
    fn gc_of_legacy_unit_does_not_follow_symlinks_inside() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        write_aged(&outside.path().join("precious.txt"), "keep", now);
        let unit = tmp
            .path()
            .join("r")
            .join(LEGACY_VP_DIR)
            .join("20261201-000000");
        fs::create_dir_all(&unit).unwrap();
        std::os::unix::fs::symlink(outside.path(), unit.join("link")).unwrap();
        set_mtime(&unit, now - 30 * DAY);

        gc_scratch(tmp.path(), 7 * DAY, now, true);
        assert!(!unit.exists(), "期限切れの単位は消える");
        assert!(
            outside.path().join("precious.txt").exists(),
            "単位の中の symlink の先は消さない（remove_dir_all は link を辿らない）"
        );
    }

    #[test]
    fn legacy_units_expire_by_evacuation_time_not_file_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let now = SystemTime::now();
        let unit = root.join("vp").join(LEGACY_VP_DIR).join("20261213-000000");
        // 退避したファイルは mtime が 100 日前のまま来る。
        write_aged(&unit.join("old.log"), "abc", now - 100 * DAY);
        set_mtime(&unit, now - DAY);

        let applied = gc_scratch(root, 7 * DAY, now, true);
        assert!(
            unit.join("old.log").exists(),
            "退避した直後の GC で消さない（期限は退避時刻から数える）"
        );
        assert_eq!(applied.files, 0);

        let later = now + 7 * DAY;
        let applied = gc_scratch(root, 7 * DAY, later, true);
        assert!(!unit.exists(), "退避から TTL を過ぎたら単位ごと消える");
        assert_eq!((applied.files, applied.bytes), (1, 3));
    }

    #[test]
    fn missing_root_is_empty_report() {
        let tmp = tempfile::tempdir().unwrap();
        let r = gc_scratch(&tmp.path().join("nope"), 7 * DAY, SystemTime::now(), true);
        assert_eq!(r, ScratchGcReport::default());
    }
}
