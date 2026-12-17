//! `detached = true` の chain の worker を、呼び出し元（GUI / CLI / lane の Agent）から切り離して起こす。
//!
//! macOS では launchd の job にする（`app:swap:detached` が `/Applications/VantagePoint.app` と daemon を
//! 差し替えている間も、worker が道連れにならない）:
//!
//! 1. 実行中の `vp` を `<chains>/bin/vp-<tag>` に退避する（swap が `.app` の中の `vp` を消しても worker は壊れない）
//! 2. `<chains>/launchd/<label>.plist` を書く（`RunAtLoad` / `KeepAlive = false` / `AbandonProcessGroup`）
//! 3. `/usr/bin/env -i` で環境を空にしてから `/bin/zsh -lc` の login shell で `vp chain __worker` を exec する。
//!    lane の環境（`VP_LANE` / `VP_SESSION_KEY` …）は持ち込まず、[`CARRIED_ENV`] だけを引き継ぐ
//! 4. `launchctl bootstrap gui/<uid>` で起こす（[`crate::worker::WorkerLauncher`] の口。テストでは差し替える）
//! 5. worker は全 phase を進め、終わる時（成功・失敗・一時停止のどれでも）に自分の退避 binary と plist を消し、
//!    最後に自分の job を `launchctl bootout` する（[`release`]）
//!
//! plist は JSON で書き、登録の直前に `plutil -convert xml1` に XML へ変換させる（文字列の XML エスケープを
//! ここで書かない）。`<tag>` は run id（resume で起こし直した時は `<run_id>.<resumed_at_ms>`）で、
//! 前の job の後始末が新しい job の退避 binary を消さないように起こすたびに変える。
//!
//! - data: [`LaunchEnv`] / [`LaunchPlan`]
//! - calculations: [`launch_tag`] / [`label_for`] / [`plan`] / [`plist_json`]
//! - actions: [`stage`] / [`release`]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::run::{ChainRun, ChainStore, STATE_DIR_ENV};

/// launchd の job の label の接頭辞。
pub const LABEL_PREFIX: &str = "club.chronista.vantage-point.chain.";
/// worker に自分の job の label を伝える環境変数（[`release`] が自分の job だけを片付けるため）。
pub const LAUNCHD_LABEL_ENV: &str = "VP_CHAIN_LAUNCHD_LABEL";
/// login shell の前に置く PATH（`zsh -l` が開発の PATH を足す）。
pub const BASE_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
/// launchd の worker に引き継ぐ環境変数（設定されている時だけ）。lane の識別子は持ち込まない。
pub const CARRIED_ENV: &[&str] = &["TMPDIR", "VP_PROFILE", "VP_SWAP_RESTART_DAEMON"];

// ── data ─────────────────────────────────────────────────────────────────────────────────────

/// job に渡す環境（enqueue 時の呼び出し元から読む。テストでは組み立てる）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LaunchEnv {
    pub home: String,
    pub user: String,
    /// [`CARRIED_ENV`] のうち設定されていたもの（key 順）。
    pub carried: Vec<(String, String)>,
}

impl LaunchEnv {
    /// いまの process の環境から読む。
    #[must_use]
    pub fn current() -> Self {
        Self::from_vars(|k| std::env::var(k).ok())
    }

    /// 環境の読み口から作る（calculation）。読むのは `HOME` / `USER` と [`CARRIED_ENV`] だけ。
    /// lane の識別子（`VP_LANE` / `VP_SESSION_KEY` / `VP_REPO` …）はここを通らない。
    #[must_use]
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Self {
        let get = |k: &str| var(k).filter(|v| !v.is_empty() && !v.contains('\0'));
        Self {
            home: get("HOME").unwrap_or_default(),
            user: get("USER").unwrap_or_default(),
            carried: CARRIED_ENV
                .iter()
                .filter_map(|k| get(k).map(|v| ((*k).to_string(), v)))
                .collect(),
        }
    }
}

/// launchd に登録する job の計画（calculation の結果。書くのは [`stage`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    pub label: String,
    /// 退避した `vp`。
    pub staged_bin: PathBuf,
    pub plist_path: PathBuf,
    pub log_path: PathBuf,
    pub working_dir: PathBuf,
    /// `ProgramArguments`。
    pub args: Vec<String>,
}

// ── calculations ─────────────────────────────────────────────────────────────────────────────

/// 起こすたびに変わる job の識別子（初回は run id、resume 後は `<run_id>.<resumed_at_ms>`）。
#[must_use]
pub fn launch_tag(run: &ChainRun) -> String {
    match run.resumed_at_ms {
        None => run.run_id.clone(),
        Some(t) => format!("{}.{t}", run.run_id),
    }
}

#[must_use]
pub fn label_for(tag: &str) -> String {
    format!("{LABEL_PREFIX}{tag}")
}

/// label から tag を取り出す（この crate が作った形だけを受け付ける。path に使うので厳しく見る）。
#[must_use]
pub fn tag_of_label(label: &str) -> Option<&str> {
    let tag = label.strip_prefix(LABEL_PREFIX)?;
    let ok = !tag.is_empty()
        && tag.len() <= 96
        && !tag.starts_with('.')
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
    ok.then_some(tag)
}

/// `label` が `run_id` の job の label か（tag が `<run_id>` か `<run_id>.<n>`）。
#[must_use]
pub fn label_belongs_to(label: &str, run_id: &str) -> bool {
    tag_of_label(label).is_some_and(|tag| {
        tag == run_id
            || tag
                .strip_prefix(run_id)
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

/// `exe` が `chains_root` に退避した worker の binary（`<chains_root>/bin/vp-<tag>`）か（calculation）。
/// `~/.cargo/bin/vp-app` のような「`bin` の中の `vp-` で始まる別の binary」を取り違えない。
#[must_use]
pub fn is_staged_binary(exe: &Path, chains_root: &Path) -> bool {
    exe.parent() == Some(chains_root.join("bin").as_path())
        && exe
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix("vp-"))
            .is_some_and(|tag| tag_of_label(&label_for(tag)).is_some())
}

fn bin_path(store: &ChainStore, tag: &str) -> PathBuf {
    store.root().join("bin").join(format!("vp-{tag}"))
}

fn plist_path(store: &ChainStore, label: &str) -> PathBuf {
    store.root().join("launchd").join(format!("{label}.plist"))
}

/// job の計画を立てる（calculation）。
pub fn plan(store: &ChainStore, run: &ChainRun, env: &LaunchEnv) -> Result<LaunchPlan, String> {
    let tag = launch_tag(run);
    let label = label_for(&tag);
    if tag_of_label(&label).is_none() {
        return Err(format!(
            "launchd の label にできない run id: {}",
            run.run_id
        ));
    }
    let staged_bin = bin_path(store, &tag);
    let utf8 = |p: &Path, what: &str| {
        p.to_str()
            .map(str::to_string)
            .ok_or_else(|| format!("{what} の path が UTF-8 でない: {}", p.display()))
    };
    let mut args = vec![
        "/usr/bin/env".to_string(),
        "-i".to_string(),
        format!("HOME={}", env.home),
        format!("USER={}", env.user),
        format!("PATH={BASE_PATH}"),
    ];
    args.extend(env.carried.iter().map(|(k, v)| format!("{k}={v}")));
    args.push(format!(
        "{STATE_DIR_ENV}={}",
        utf8(store.root(), "chains の置き場")?
    ));
    args.push(format!("{LAUNCHD_LABEL_ENV}={label}"));
    // 退避した vp と run id は位置引数（$0 / $1）で渡す。shell の文字列に埋め込まないので引用を書かない
    args.extend([
        "/bin/zsh".to_string(),
        "-lc".to_string(),
        "exec \"$0\" chain __worker --run-id \"$1\"".to_string(),
        utf8(&staged_bin, "退避した vp")?,
        run.run_id.clone(),
    ]);
    Ok(LaunchPlan {
        plist_path: plist_path(store, &label),
        log_path: store
            .default_log_path(&run.run_id)
            .map_err(|e| e.to_string())?,
        working_dir: run.repo_root.clone(),
        label,
        staged_bin,
        args,
    })
}

/// plist の中身（JSON。`plutil -convert xml1` で XML にしてから launchd に渡す）。
#[must_use]
pub fn plist_json(plan: &LaunchPlan) -> serde_json::Value {
    serde_json::json!({
        "Label": plan.label,
        "ProgramArguments": plan.args,
        "WorkingDirectory": plan.working_dir,
        "RunAtLoad": true,
        "KeepAlive": false,
        "AbandonProcessGroup": true,
        "StandardOutPath": plan.log_path,
        "StandardErrorPath": plan.log_path,
    })
}

// ── actions ──────────────────────────────────────────────────────────────────────────────────

/// `vp` を退避し、plist（JSON）を書く。
pub fn stage(plan: &LaunchPlan, source_bin: &Path) -> io::Result<()> {
    for p in [&plan.staged_bin, &plan.plist_path, &plan.log_path] {
        if let Some(dir) = p.parent() {
            fs::create_dir_all(dir)?;
        }
    }
    fs::copy(source_bin, &plan.staged_bin)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&plan.staged_bin, fs::Permissions::from_mode(0o755))?;
    }
    let text = serde_json::to_string_pretty(&plist_json(plan)).map_err(io::Error::other)?;
    fs::write(&plan.plist_path, text)
}

/// 自分の job の退避 binary と plist を消す（best-effort）。消した後に呼び出し元が bootout する。
pub fn release(store: &ChainStore, label: &str) -> bool {
    let Some(tag) = tag_of_label(label) else {
        return false;
    };
    let _ = fs::remove_file(bin_path(store, tag));
    let _ = fs::remove_file(plist_path(store, label));
    true
}

fn base_run_id_of_tag(tag: &str) -> &str {
    tag.split('.').next().unwrap_or(tag)
}

/// `run_id` に属する退避 binary と plist（初回 `<run_id>` と resume 後 `<run_id>.<ts>` の両方）をすべて消す。
pub fn release_for_run(store: &ChainStore, run_id: &str) {
    if let Ok(rd) = fs::read_dir(store.root().join("bin")) {
        for entry in rd.flatten() {
            let path = entry.path();
            if is_staged_binary(&path, store.root())
                && let Some(tag) = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_prefix("vp-"))
                && label_belongs_to(&label_for(tag), run_id)
            {
                let _ = fs::remove_file(path);
            }
        }
    }
    if let Ok(rd) = fs::read_dir(store.root().join("launchd")) {
        for entry in rd.flatten() {
            let path = entry.path();
            if let Some(label) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".plist"))
                && label_belongs_to(label, run_id)
            {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// 対応する run 状態ファイルが存在しない孤立した detached 退避 binary / plist を掃除する。
pub fn prune_orphaned_staging(store: &ChainStore, has_run: impl Fn(&str) -> bool) {
    if let Ok(rd) = fs::read_dir(store.root().join("bin")) {
        for entry in rd.flatten() {
            let path = entry.path();
            if is_staged_binary(&path, store.root())
                && let Some(tag) = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_prefix("vp-"))
            {
                let run_id = base_run_id_of_tag(tag);
                if !crate::run::valid_run_id(run_id) || !has_run(run_id) {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }
    if let Ok(rd) = fs::read_dir(store.root().join("launchd")) {
        for entry in rd.flatten() {
            let path = entry.path();
            if let Some(label) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".plist"))
                && let Some(tag) = tag_of_label(label)
            {
                let run_id = base_run_id_of_tag(tag);
                if !crate::run::valid_run_id(run_id) || !has_run(run_id) {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::new_run;
    use crate::spec::{ChainPhaseSpec, ChainSpec};

    fn run(id: &str) -> ChainRun {
        let spec = ChainSpec {
            id: "app:swap:detached".into(),
            label: "App Swap".into(),
            description: None,
            slot: "app-swap".into(),
            detached: true,
            phases: vec![ChainPhaseSpec::new("p", "P", vec!["true".into()])],
            links: vec![],
        };
        new_run(id.into(), Path::new("/repo/root"), &spec, 1)
    }

    #[test]
    fn plan_scrubs_the_environment_and_passes_paths_positionally() {
        let store = ChainStore::at("/state/vp/chains");
        let env = LaunchEnv {
            home: "/Users/me".into(),
            user: "me".into(),
            carried: vec![
                ("VP_PROFILE".into(), "dev".into()),
                ("VP_SWAP_RESTART_DAEMON".into(), "1".into()),
            ],
        };
        let p = plan(&store, &run("0000000000001-aaaaaaaa"), &env).unwrap();
        assert_eq!(
            p.label,
            "club.chronista.vantage-point.chain.0000000000001-aaaaaaaa"
        );
        assert_eq!(
            p.staged_bin,
            PathBuf::from("/state/vp/chains/bin/vp-0000000000001-aaaaaaaa")
        );
        assert_eq!(
            p.plist_path,
            PathBuf::from(format!("/state/vp/chains/launchd/{}.plist", p.label))
        );
        assert_eq!(
            p.args,
            vec![
                "/usr/bin/env",
                "-i",
                "HOME=/Users/me",
                "USER=me",
                &format!("PATH={BASE_PATH}"),
                "VP_PROFILE=dev",
                "VP_SWAP_RESTART_DAEMON=1",
                "VP_CHAIN_STATE_DIR=/state/vp/chains",
                &format!("VP_CHAIN_LAUNCHD_LABEL={}", p.label),
                "/bin/zsh",
                "-lc",
                "exec \"$0\" chain __worker --run-id \"$1\"",
                "/state/vp/chains/bin/vp-0000000000001-aaaaaaaa",
                "0000000000001-aaaaaaaa",
            ]
        );
        // lane の識別子は持ち込まない（引き継ぐのは CARRIED_ENV と chains の置き場・自分の label だけ）
        for leaked in ["VP_LANE", "VP_SESSION_KEY", "VP_REPO"] {
            assert!(!p.args.iter().any(|a| a.starts_with(leaked)), "{leaked}");
        }
        let j = plist_json(&p);
        assert_eq!(j["RunAtLoad"], true);
        assert_eq!(j["KeepAlive"], false);
        assert_eq!(j["AbandonProcessGroup"], true);
        assert_eq!(j["WorkingDirectory"], "/repo/root");
        assert_eq!(
            j["StandardOutPath"],
            "/state/vp/chains/logs/0000000000001-aaaaaaaa.log"
        );
        assert_eq!(j["StandardErrorPath"], j["StandardOutPath"]);
    }

    #[test]
    fn launch_env_reads_only_home_user_and_the_carried_keys() {
        let vars = std::collections::HashMap::from([
            ("HOME", "/Users/me"),
            ("USER", "me"),
            ("VP_LANE", "chains-nostos"),
            ("VP_SESSION_KEY", "42"),
            ("VP_REPO", "vantage-point"),
            ("VP_PROFILE", "dev"),
            ("VP_SWAP_RESTART_DAEMON", "1"),
            ("TMPDIR", ""),
        ]);
        let env = LaunchEnv::from_vars(|k| vars.get(k).map(|v| (*v).to_string()));
        assert_eq!(env.home, "/Users/me");
        assert_eq!(env.user, "me");
        assert_eq!(
            env.carried,
            vec![
                ("VP_PROFILE".to_string(), "dev".to_string()),
                ("VP_SWAP_RESTART_DAEMON".to_string(), "1".to_string()),
            ],
            "lane の識別子と空の値は持ち込まない"
        );
    }

    #[test]
    fn staged_binaries_and_label_ownership_are_recognised_strictly() {
        let root = Path::new("/state/vp/chains");
        assert!(is_staged_binary(
            Path::new("/state/vp/chains/bin/vp-0000000000001-aaaaaaaa"),
            root
        ));
        assert!(is_staged_binary(
            Path::new("/state/vp/chains/bin/vp-0000000000001-aaaaaaaa.42"),
            root
        ));
        for other in [
            "/Users/me/.cargo/bin/vp-app",
            "/Users/me/.local/opt/vp-dev/bin/vp-app",
            "/state/vp/chains/bin/vp",
            "/state/vp/chains/bin/vp-",
            "/state/vp/chains/other/vp-0000000000001-aaaaaaaa",
        ] {
            assert!(!is_staged_binary(Path::new(other), root), "{other}");
        }
        let label = label_for("0000000000001-aaaaaaaa.42");
        assert!(label_belongs_to(&label, "0000000000001-aaaaaaaa"));
        assert!(label_belongs_to(
            &label_for("0000000000001-aaaaaaaa"),
            "0000000000001-aaaaaaaa"
        ));
        assert!(!label_belongs_to(&label, "0000000000001-aaaaaaa"));
        assert!(!label_belongs_to(&label, "0000000000002-bbbbbbbb"));
    }

    #[test]
    fn removing_a_settled_run_cleans_what_its_job_left_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path().join("chains"));
        let src = tmp.path().join("vp");
        fs::write(&src, b"x").unwrap();
        // job は登録されたが worker が起きずに終わった（後始末をする者がいない）run
        let mut r = run("0000000000001-aaaaaaaa");
        let p = plan(&store, &r, &LaunchEnv::default()).unwrap();
        stage(&p, &src).unwrap();
        r.launchd_label = Some(p.label.clone());
        r.finish(
            crate::run::ChainRunState::Failed {
                phase_index: None,
                round: None,
                exit_code: None,
                error: crate::run::WORKER_EXITED_ERROR.into(),
            },
            2,
        );
        store.save(&r).unwrap();
        store.remove(&r.run_id).unwrap();
        assert!(!p.staged_bin.exists() && !p.plist_path.exists());
    }

    #[test]
    fn resumed_runs_get_a_fresh_tag_and_labels_are_checked() {
        let mut r = run("0000000000001-aaaaaaaa");
        assert_eq!(launch_tag(&r), "0000000000001-aaaaaaaa");
        r.resumed_at_ms = Some(42);
        assert_eq!(launch_tag(&r), "0000000000001-aaaaaaaa.42");
        assert_eq!(
            tag_of_label("club.chronista.vantage-point.chain.x.42"),
            Some("x.42")
        );
        for bad in [
            "club.chronista.vantage-point.swap.x",
            "club.chronista.vantage-point.chain.",
            "club.chronista.vantage-point.chain.../x",
            "club.chronista.vantage-point.chain.a/b",
        ] {
            assert_eq!(tag_of_label(bad), None, "{bad}");
        }
    }

    #[test]
    fn stage_copies_the_binary_executable_and_release_removes_only_its_own_files() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ChainStore::at(tmp.path().join("chains"));
        let src = tmp.path().join("vp");
        fs::write(&src, b"#!/bin/sh\n").unwrap();
        let mut first = run("0000000000001-aaaaaaaa");
        let p1 = plan(&store, &first, &LaunchEnv::default()).unwrap();
        stage(&p1, &src).unwrap();
        first.resumed_at_ms = Some(7);
        let p2 = plan(&store, &first, &LaunchEnv::default()).unwrap();
        stage(&p2, &src).unwrap();
        assert!(p1.staged_bin.is_file() && p2.staged_bin.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&p1.staged_bin).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
        let written: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&p1.plist_path).unwrap()).unwrap();
        assert_eq!(written["Label"], p1.label);
        // 前の job の後始末は、resume で起こし直した job の退避 binary を消さない
        assert!(release(&store, &p1.label));
        assert!(!p1.staged_bin.exists() && !p1.plist_path.exists());
        assert!(p2.staged_bin.is_file() && p2.plist_path.is_file());
        assert!(!release(&store, "com.example.other"));
    }
}
