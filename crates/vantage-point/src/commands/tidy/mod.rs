//! `vp tidy` — 登録 repo を横断して整理整頓の状況を描き、`--apply` の時だけ回収する。
//!
//! 責務の境界（設計裁定 mem_1Chw6agX3xjHVDdRndQ7Lm）:
//! - chronista-style の規則（衛生診断・branch の出口）は plugin の `repo-hygiene` / `git-sweep` を呼んで描くだけ
//! - VP が所有するもの（`.vp/` の純化・`.vp/lanes/` の回収・孤児 worktree・scratch の TTL GC）は VP が回収する
//!
//! 既定は読むだけ。消す・動かすのは `--apply` の時だけで、稼働中の lane は壊さない。

pub(crate) mod agy;
pub(crate) mod external;
pub(crate) mod vp_dir;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::Serialize;

use crate::host::liveness::Liveness;
use external::{External, HygieneReport, SweepReport};

#[derive(Debug, Clone, clap::Args)]
pub struct TidyArgs {
    /// 対象の repo 名（登録名、または未登録の cwd repo の dir 名。省略時は登録 repo すべて + 未登録の cwd repo）
    #[arg(long)]
    pub repo: Option<String>,
    /// 回収を実行する（省略時は読むだけの dry-run）
    #[arg(long)]
    pub apply: bool,
    /// JSON で出力する
    #[arg(long)]
    pub json: bool,
    /// `git sweep` に渡す spike の保持日数
    #[arg(long, default_value_t = 30)]
    pub days: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    pub name: String,
    pub root: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct TidyReport {
    pub apply: bool,
    pub repos: Vec<RepoTidy>,
    pub agy_conversations: External<agy::AgyConversations>,
    pub scratch: ScratchSection,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RepoTidy {
    pub name: String,
    pub root: String,
    pub vp_dir: VpDirSection,
    pub prunable_worktrees: PrunableSection,
    pub lanes: LanesSection,
    pub sweep: External<SweepReport>,
    pub hygiene: External<HygieneReport>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct VpDirSection {
    pub entries: Vec<vp_dir::VpEntry>,
    pub evacuation: Option<vp_dir::Evacuation>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct PrunableSection {
    pub worktrees: Vec<String>,
    pub pruned: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct LaneLine {
    pub name: String,
    pub verdict: &'static str,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct LanesSection {
    /// 稼働状況が分からない時は何も消さない（`vp lane cleanup` と同じ規則）
    pub held: Option<String>,
    pub lanes: Vec<LaneLine>,
    pub removed: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ScratchSection {
    pub root: String,
    pub ttl_days: u64,
    pub expired_files: usize,
    pub expired_dirs: usize,
    pub expired_bytes: u64,
    pub applied: bool,
    pub errors: Vec<String>,
}

/// 外から与える事実（daemon・plugin・時計・置き場）。test では差し替える。
pub(crate) struct TidyEnv<'a> {
    pub apply: bool,
    pub sweep_days: u64,
    pub liveness: Liveness,
    pub repo_hygiene: Option<PathBuf>,
    pub git_sweep: Option<PathBuf>,
    pub scratch_root: PathBuf,
    pub scratch_ttl: Duration,
    pub now: SystemTime,
    pub snapshot: Option<&'a serde_json::Value>,
    pub resolve_origin: &'a dyn Fn(&Path) -> String,
    pub ledger: &'a mut dyn crate::lane::commands::FarewellLedger,
    pub agy: Option<PathBuf>,
    /// VP が持つ会話 id。呼ぶたびに今の状態から集める
    pub conversations_in_use: &'a dyn Fn() -> Result<BTreeSet<String>, String>,
}

pub fn execute(args: TidyArgs, config: &crate::config::Config) -> anyhow::Result<()> {
    let targets = resolve_targets(
        &config.repos,
        args.repo.as_deref(),
        crate::lane::config::find_repo_root().ok(),
    )
    .map_err(anyhow::Error::msg)?;

    let snapshot =
        crate::commands::process_client::daemon_lanes_snapshot_blocking(crate::cli::daemon_port());
    let (snapshot, liveness) = match snapshot {
        Ok(v) => (Some(v), Liveness::Known(Vec::new())),
        Err(e) => (None, Liveness::Unknown(e.to_string())),
    };
    let home = dirs::home_dir();
    let path_var = std::env::var_os("PATH");
    let mut ledger = crate::lane::commands::DaemonFarewellLedger;
    let resolve_origin = |root: &Path| crate::lane::commands::origin_for_cleanup(root);
    let conversations_in_use = || {
        let snapshot = crate::commands::process_client::daemon_lanes_snapshot_blocking(
            crate::cli::daemon_port(),
        )
        .map_err(|e| e.to_string())?;
        agy::ids_held_by_vp(&snapshot, &agy::state_dirs_of_all_profiles())
    };
    let mut env = TidyEnv {
        apply: args.apply,
        sweep_days: args.days,
        liveness,
        repo_hygiene: external::resolve_tool(
            external::REPO_HYGIENE,
            path_var.as_deref(),
            home.as_deref(),
        ),
        git_sweep: external::resolve_tool(
            external::GIT_SWEEP,
            path_var.as_deref(),
            home.as_deref(),
        ),
        scratch_root: vp_paths::vp_scratch_dir(),
        scratch_ttl: crate::daemon::scratch_gc::ttl(),
        now: SystemTime::now(),
        snapshot: snapshot.as_ref(),
        resolve_origin: &resolve_origin,
        ledger: &mut ledger,
        agy: external::resolve_tool(
            &format!("agy{}", std::env::consts::EXE_SUFFIX),
            path_var.as_deref(),
            None,
        ),
        conversations_in_use: &conversations_in_use,
    };
    let report = run(&targets, &mut env);
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render_text(&report));
    }
    Ok(())
}

/// `--repo` があればその登録 repo だけ。無ければ登録 repo すべて（dir が実在するもの）と、
/// cwd の repo が未登録ならそれも加える。
pub(crate) fn resolve_targets(
    repos: &[crate::config::RepoConfig],
    only: Option<&str>,
    cwd_root: Option<PathBuf>,
) -> Result<Vec<Target>, String> {
    let registered: Vec<Target> = repos
        .iter()
        .filter(|r| Path::new(&r.path).is_dir())
        .map(|r| Target {
            name: r.name.clone(),
            root: PathBuf::from(&r.path),
        })
        .collect();
    let cwd_target = cwd_root
        .filter(|root| !registered.iter().any(|t| same_path(&t.root, root)))
        .map(|root| Target {
            name: root
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "repo".to_string()),
            root,
        });
    if let Some(name) = only {
        return registered
            .into_iter()
            .chain(cwd_target)
            .find(|t| t.name == name)
            .map(|t| vec![t])
            .ok_or_else(|| {
                format!("repo '{name}' は対象にありません（登録名か、未登録の cwd repo の dir 名。`vp repos list` で確認）")
            });
    }
    Ok(registered.into_iter().chain(cwd_target).collect())
}

fn same_path(a: &Path, b: &Path) -> bool {
    match (dunce::canonicalize(a), dunce::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

pub(crate) fn run(targets: &[Target], env: &mut TidyEnv<'_>) -> TidyReport {
    let mut warnings = Vec::new();
    if env.repo_hygiene.is_none() {
        warnings.push(
            "repo-hygiene が見つかりません（chronista-style plugin 未導入）— 衛生診断は skip"
                .to_string(),
        );
    }
    if env.git_sweep.is_none() {
        warnings.push(
            "git-sweep が見つかりません（chronista-style plugin 未導入）— branch の掃除は skip"
                .to_string(),
        );
    }
    if let Liveness::Unknown(reason) = &env.liveness {
        warnings.push(format!(
            "daemon に繋がらないため lane の稼働状況が不明 — lane の回収・sweep の実行・agy の会話の圧縮は保留（{reason}）"
        ));
    }

    let repos = targets.iter().map(|t| tidy_repo(t, env)).collect();

    let agy_conversations = agy::tidy_conversations(
        env.agy.as_deref(),
        env.apply,
        &env.liveness,
        env.now,
        env.conversations_in_use,
    );

    let gc = vp_paths::scratch::gc_scratch(&env.scratch_root, env.scratch_ttl, env.now, env.apply);
    let scratch = ScratchSection {
        root: env.scratch_root.to_string_lossy().into_owned(),
        ttl_days: env.scratch_ttl.as_secs() / 86_400,
        expired_files: gc.files,
        expired_dirs: gc.dirs,
        expired_bytes: gc.bytes,
        applied: env.apply,
        errors: gc.errors,
    };
    TidyReport {
        apply: env.apply,
        repos,
        agy_conversations,
        scratch,
        warnings,
    }
}

fn liveness_for(env: &TidyEnv<'_>, root: &Path) -> Liveness {
    match (&env.liveness, env.snapshot) {
        (Liveness::Unknown(r), _) => Liveness::Unknown(r.clone()),
        (Liveness::Known(_), Some(snap)) => {
            Liveness::Known(crate::host::liveness::running_lanes_in(snap, root))
        }
        (Liveness::Known(lanes), None) => Liveness::Known(lanes.clone()),
    }
}

fn tidy_repo(target: &Target, env: &mut TidyEnv<'_>) -> RepoTidy {
    let root = &target.root;
    let liveness = liveness_for(env, root);

    // 孤児 worktree は最初に数える（lane の回収が内部で `git worktree prune` を走らせるため、後だと見えない）
    let prunable = list_prunable(root);

    // 1. `.vp/lanes/` — `vp lane cleanup` と同じ判定・回収（engine の有無に関わらず市民として扱う）
    let lanes = tidy_lanes(root, env, &liveness);

    // 2. branch の出口は plugin の git sweep（稼働中 lane の worktree を消さない guard 付き）
    let sweep = tidy_sweep(root, env, &liveness);

    // 3. `.vp/` の純化
    let worktrees = registered_worktrees(root);
    let entries = vp_dir::survey(root, &worktrees);
    let evacuation = env.apply.then(|| {
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let dest = env
            .scratch_root
            .join(vp_paths::scratch::sanitize_scratch_segment(&target.name))
            .join(vp_paths::scratch::LEGACY_VP_DIR)
            .join(stamp);
        vp_dir::evacuate(root, &entries, &dest)
    });

    // 4. 実体の消えた worktree の台帳
    let prunable_worktrees = prune(root, prunable, env.apply);

    // 5. 衛生診断（読むだけ）。回収の後に回して、残ったものを描く
    let hygiene = match &env.repo_hygiene {
        Some(bin) => external::interpret_hygiene(external::run_tool(
            bin,
            &[&root.to_string_lossy(), "--json"],
            root,
        )),
        None => External::Skipped {
            reason: "repo-hygiene 未導入".to_string(),
        },
    };

    RepoTidy {
        name: target.name.clone(),
        root: root.to_string_lossy().into_owned(),
        vp_dir: VpDirSection {
            entries,
            evacuation,
        },
        prunable_worktrees,
        lanes,
        sweep,
        hygiene,
    }
}

fn tidy_lanes(root: &Path, env: &mut TidyEnv<'_>, liveness: &Liveness) -> LanesSection {
    // lane が 1 本も無い repo では起点の照会（daemon 往復）も帳簿への書き込みも要らない。
    if crate::lane::commands::list_subs_for_repo(root).is_empty() {
        return LanesSection::default();
    }
    let resolve = env.resolve_origin;
    let run = crate::lane::commands::cleanup_subs_run(
        &mut std::io::sink(),
        root,
        env.apply,
        liveness,
        |p| resolve(p),
        env.ledger,
    );
    match run {
        Ok(r) => LanesSection {
            held: r.held_reason,
            lanes: r
                .reports
                .iter()
                .map(|rep| LaneLine {
                    name: rep.facts.name.clone(),
                    verdict: rep.verdict.label(),
                    reason: rep.verdict.reason().to_string(),
                })
                .collect(),
            removed: r.removed,
            error: None,
        },
        Err(e) => LanesSection {
            error: Some(e),
            ..Default::default()
        },
    }
}

fn tidy_sweep(root: &Path, env: &TidyEnv<'_>, liveness: &Liveness) -> External<SweepReport> {
    let Some(bin) = &env.git_sweep else {
        return External::Skipped {
            reason: "git-sweep 未導入".to_string(),
        };
    };
    let days = env.sweep_days.to_string();
    let dry = external::interpret_sweep(external::run_tool(
        bin,
        &["--no-fetch", "--days", &days, "--json"],
        root,
    ));
    if !env.apply {
        return dry;
    }
    let External::Ok { data: plan } = &dry else {
        return dry;
    };
    let running = match liveness.lanes_for_survey() {
        Ok(lanes) => lanes,
        Err(reason) => {
            return External::Skipped {
                reason: format!("稼働状況が不明なため sweep の実行を保留（{reason}）"),
            };
        }
    };
    if let Some(hit) = sweep_hits_running_lane(root, plan, running) {
        return External::Skipped {
            reason: format!(
                "sweep の候補 {hit} は稼働中の lane か lead checkout の worktree — 実行を保留（手で `git sweep` するか、lane を止めてから再実行）"
            ),
        };
    }
    if plan.candidates.is_empty() {
        return dry;
    }
    // 実行も `--no-fetch`。fetch させると cmd_sweep が候補を計算し直し、上の guard を通っていない
    // worktree（fetch で remote-gone / merge 済みになった稼働中 lane）まで消しうる。
    external::interpret_sweep(external::run_tool(
        bin,
        &["--no-fetch", "--apply", "--days", &days, "--json"],
        root,
    ))
}

/// sweep は dirty と自分の cwd しか避けないので、稼働中の engine が居る worktree を VP が守る。
/// lead checkout（main worktree）が候補なら、稼働の有無に関わらず止める — sweep はそこで
/// `git checkout <trunk>` をするが、lead checkout の branch を動かすのは lead session だけ。
/// skipped（dirty 等）も見る — dry と apply の間に dirty → clean に変わると apply で初めて候補になるため。
pub(crate) fn sweep_hits_running_lane(
    root: &Path,
    plan: &SweepReport,
    running: &[String],
) -> Option<String> {
    let lanes_dir = crate::lane::config::repo_lanes_dir(root);
    plan.candidates.iter().chain(&plan.skipped).find_map(|c| {
        if c.worktree.is_empty() {
            return None;
        }
        let wt = Path::new(&c.worktree);
        (same_path(wt, root)
            || running
                .iter()
                .any(|name| same_path(wt, &lanes_dir.join(name))))
        .then(|| c.branch.clone())
    })
}

fn git_out(root: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = std::process::Command::new("git");
    for k in external::LEAKY_GIT_ENV {
        cmd.env_remove(k);
    }
    let out = cmd
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn registered_worktrees(root: &Path) -> Vec<PathBuf> {
    git_out(root, &["worktree", "list", "--porcelain"])
        .map(|s| parse_worktrees(&s).into_iter().map(|w| w.path).collect())
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeLine {
    pub path: PathBuf,
    pub prunable: bool,
}

pub(crate) fn parse_worktrees(porcelain: &str) -> Vec<WorktreeLine> {
    porcelain
        .split("\n\n")
        .filter_map(|block| {
            let path = block
                .lines()
                .find_map(|l| l.strip_prefix("worktree "))?
                .trim();
            Some(WorktreeLine {
                path: PathBuf::from(path),
                prunable: block.lines().any(|l| l.starts_with("prunable")),
            })
        })
        .collect()
}

fn list_prunable(root: &Path) -> Result<Vec<String>, String> {
    git_out(root, &["worktree", "list", "--porcelain"]).map(|listed| {
        parse_worktrees(&listed)
            .into_iter()
            .filter(|w| w.prunable)
            .map(|w| w.path.to_string_lossy().into_owned())
            .collect()
    })
}

fn prune(root: &Path, listed: Result<Vec<String>, String>, apply: bool) -> PrunableSection {
    let worktrees = match listed {
        Ok(w) => w,
        Err(e) => {
            return PrunableSection {
                error: Some(e),
                ..Default::default()
            };
        }
    };
    if !apply || worktrees.is_empty() {
        return PrunableSection {
            worktrees,
            ..Default::default()
        };
    }
    match git_out(root, &["worktree", "prune"]) {
        Ok(_) => PrunableSection {
            worktrees,
            pruned: true,
            error: None,
        },
        Err(e) => PrunableSection {
            worktrees,
            pruned: false,
            error: Some(e),
        },
    }
}

fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

// VP が自分の点検（サイズ・保護の理由付き）で描く項目は、テキストでは plugin 側の行を重ねない。JSON には全部残す。
const SHOWN_BY_VP: &[&str] = &["vp_clutter", "prunable_worktree"];

pub(crate) fn render_text(r: &TidyReport) -> String {
    use std::fmt::Write;
    let mut s = String::new();
    let mode = if r.apply {
        "apply"
    } else {
        "dry-run（読むだけ）"
    };
    let _ = writeln!(s, "vp tidy — {mode}");
    for w in &r.warnings {
        let _ = writeln!(s, "⚠ {w}");
    }
    for repo in &r.repos {
        let _ = writeln!(s, "\n■ {} ({})", repo.name, repo.root);

        for e in &repo.vp_dir.entries {
            let size = human_bytes(e.bytes);
            match &e.kind {
                vp_dir::VpEntryKind::Clutter => {
                    let _ = writeln!(s, "  .vp/{}  規約外（{} files, {size}）", e.name, e.files);
                }
                vp_dir::VpEntryKind::Protected { reason } => {
                    let _ = writeln!(s, "  .vp/{}  ⚠ 規約外だが保護（{reason}）", e.name);
                }
                vp_dir::VpEntryKind::Legacy { rename_to } => {
                    let _ = writeln!(s, "  .vp/{}  旧名 — .vp/{rename_to} へ改名を推奨", e.name);
                }
            }
        }
        if let Some(ev) = &repo.vp_dir.evacuation {
            if let Some(dest) = &ev.dest {
                let _ = writeln!(s, "  → {} 件を退避: {dest}", ev.moved.len());
            }
            for err in &ev.errors {
                let _ = writeln!(s, "  ✗ 退避できず: {err}");
            }
        }

        for wt in &repo.prunable_worktrees.worktrees {
            let done = if repo.prunable_worktrees.pruned {
                "（prune 済み）"
            } else {
                ""
            };
            let _ = writeln!(s, "  孤児 worktree: {wt}{done}");
        }
        if let Some(e) = &repo.prunable_worktrees.error {
            let _ = writeln!(s, "  ✗ worktree: {e}");
        }

        if let Some(h) = &repo.lanes.held {
            let _ = writeln!(s, "  lanes: 保留（{h}）");
        }
        for l in &repo.lanes.lanes {
            let _ = writeln!(s, "  lane {}: {} — {}", l.name, l.verdict, l.reason);
        }
        if !repo.lanes.removed.is_empty() {
            let _ = writeln!(s, "  → lane を回収: {}", repo.lanes.removed.join(", "));
        }
        if let Some(e) = &repo.lanes.error {
            let _ = writeln!(s, "  ✗ lanes: {e}");
        }

        match &repo.sweep {
            External::Ok { data } => {
                let verb = if data.applied {
                    "畳んだ"
                } else {
                    "畳める"
                };
                for c in &data.candidates {
                    let _ = writeln!(s, "  sweep: {} ({}) を{verb}", c.branch, c.reason);
                }
                for c in &data.skipped {
                    let _ = writeln!(s, "  sweep: {} は見送り ({})", c.branch, c.reason);
                }
            }
            External::Skipped { reason } => {
                let _ = writeln!(s, "  sweep: skip — {reason}");
            }
            External::Failed { reason } => {
                let _ = writeln!(s, "  ✗ sweep: {reason}");
            }
        }

        match &repo.hygiene {
            External::Ok { data } => {
                for f in data
                    .findings
                    .iter()
                    .filter(|f| !SHOWN_BY_VP.contains(&f.code.as_str()))
                {
                    let _ = writeln!(
                        s,
                        "  [{}] {} ({}): {}",
                        f.category, f.path, f.code, f.detail
                    );
                }
            }
            External::Skipped { .. } => {}
            External::Failed { reason } => {
                let _ = writeln!(s, "  ✗ repo-hygiene: {reason}");
            }
        }
    }
    render_agy(&mut s, &r.agy_conversations, r.apply);
    let sc = &r.scratch;
    let verb = if sc.applied {
        "回収した"
    } else {
        "期限切れ"
    };
    let _ = writeln!(
        s,
        "\n■ scratch ({}, TTL {} 日): {verb} {} files / {} dirs / {}",
        sc.root,
        sc.ttl_days,
        sc.expired_files,
        sc.expired_dirs,
        human_bytes(sc.expired_bytes)
    );
    for e in sc.errors.iter().take(5) {
        let _ = writeln!(s, "  ✗ {e}");
    }
    if !r.apply {
        let _ = writeln!(
            s,
            "\n回収するには `vp tidy --apply`（稼働中の lane と未コミットの作業は触りません）"
        );
    }
    s
}

fn render_agy(s: &mut String, section: &External<agy::AgyConversations>, apply: bool) {
    use std::fmt::Write;
    let a = match section {
        External::Ok { data } => data,
        External::Skipped { reason } => {
            let _ = writeln!(s, "\n■ agy の会話: skip — {reason}");
            return;
        }
        External::Failed { reason } => {
            let _ = writeln!(s, "\n■ agy の会話\n  ✗ {reason}");
            return;
        }
    };
    let _ = writeln!(
        s,
        "\n■ agy の会話: {} 件 / {}（ほかに圧縮前のバックアップ {}）",
        a.total,
        human_bytes(a.total_bytes),
        human_bytes(a.backup_bytes)
    );
    if let Some(h) = &a.held {
        let _ = writeln!(s, "  圧縮: 保留（{h}）");
        return;
    }
    let _ = writeln!(
        s,
        "  圧縮の対象: {} 件 / {}（VP が使っている {} 件と、24 時間以内に更新・使用中・圧縮済みの会話は除く）",
        a.candidates,
        human_bytes(a.candidate_bytes),
        a.in_use
    );
    if apply {
        let _ = writeln!(s, "  → {} 件を圧縮", a.compacted.len());
    }
    if let Some(e) = &a.error {
        let _ = writeln!(s, "  ✗ {e}");
    }
    if a.candidates > 0 || a.backup_bytes > 0 {
        let _ = writeln!(
            s,
            "  圧縮しても原本がバックアップに残るので、空き容量は増えません。空けるには手で `agy conversations compact --delete-backups`"
        );
    }
}

#[cfg(test)]
mod tests;
