use super::config;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// crossplat symlink (Unix: `symlink`。Windows: file/dir を `is_dir()` で判別)。
/// Windows で symlink を張るには Developer Mode もしくは管理者権限が必要。
fn symlink(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, dst)
    }
    #[cfg(windows)]
    {
        if src.is_dir() {
            std::os::windows::fs::symlink_dir(src, dst)
        } else {
            std::os::windows::fs::symlink_file(src, dst)
        }
    }
}

/// Lane workspace の隔離方式 (worktree lane refactor 2026-06-07)。
///
/// - **`Worktree`** (default): main の `.git` (objects/refs/remotes) を共有する
///   `git worktree`。 軽量・高速で、 cc / multi-agent 統合の土台。 `git worktree list`
///   が live registry になる。
/// - **`Clone`**: 旧来の `git clone --depth 1` (= 完全独立 .git)。 escape hatch
///   (`vp lane new --isolation clone`)。 worktree が使えない環境や完全分離が要る時用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum Isolation {
    #[default]
    Worktree,
    Clone,
}

fn reject_world_source(path: &Path) -> Result<(), String> {
    if crate::resolve::is_world_dir(&path.to_string_lossy()) {
        return Err("world runtime では git worktree sub-lane を作成できません".into());
    }
    Ok(())
}

fn sub_creation_root() -> Result<PathBuf, String> {
    // config ディレクトリを親 repo の一部として管理していても、World からは作らない。
    reject_world_source(&std::env::current_dir().map_err(|e| e.to_string())?)?;
    let root = config::find_repo_root().map_err(|e| e.to_string())?;
    reject_world_source(&root)?;
    Ok(root)
}

pub fn new_sub(
    name: &str,
    branch: &str,
    force: bool,
    isolation: Isolation,
    base: Option<&str>,
    model: Option<&str>,
) -> Result<(), String> {
    let repo_root = sub_creation_root()?;
    let sub_dir = setup_sub(name, branch, &repo_root, force, isolation, base)?;
    persist_lane_model(&repo_root, name, model)?;
    println!("{}", sub_dir.display());
    Ok(())
}

pub fn new_sub_in(
    repo_root: &Path,
    name: &str,
    branch: &str,
    force: bool,
    isolation: Isolation,
    base: Option<&str>,
) -> Result<PathBuf, String> {
    setup_sub(name, branch, repo_root, force, isolation, base)
}

pub fn remove_sub_in(repo_root: &Path, name: &str) -> Result<(), String> {
    config::validate_existing_sub_name(name)?;
    let Some(sub_dir) = find_sub_dir(repo_root, name) else {
        clear_lane_state_files(repo_root, name);
        return Err(format!(
            "sub not found: '{name}' (looked in {}/.vp/lanes/)",
            repo_root.display()
        ));
    };
    remove_sub_workspace(repo_root, &sub_dir)?;
    clear_lane_state_files(repo_root, name);
    Ok(())
}

pub fn fork_sub(
    name: &str,
    branch: &str,
    force: bool,
    isolation: Isolation,
    base: Option<&str>,
    model: Option<&str>,
) -> Result<(), String> {
    let repo_root = sub_creation_root()?;

    let diff = capture_dirty_diff(&repo_root)?;

    let sub_dir = setup_sub(name, branch, &repo_root, force, isolation, base)?;
    persist_lane_model(&repo_root, name, model)?;

    if let Some(patch) = diff {
        eprintln!("dirty state を適用中...");
        apply_patch(&sub_dir, &patch)?;
    } else {
        eprintln!("フォークする未コミット変更はありません。");
    }

    println!("{}", sub_dir.display());
    Ok(())
}

/// lane 名が使われているか（worktree の directory か、作る予定の branch がある）。
pub(crate) fn sub_name_in_use(repo_root: &Path, name: &str) -> bool {
    config::repo_lanes_dir(repo_root).join(name).exists()
        || git_rev_parse(
            repo_root,
            &format!("refs/heads/{}", config::default_branch_for(name)),
        )
        .is_some()
}

fn setup_sub(
    name: &str,
    branch: &str,
    repo_root: &Path,
    force: bool,
    isolation: Isolation,
    base: Option<&str>,
) -> Result<PathBuf, String> {
    reject_world_source(repo_root)?;
    config::validate_sub_name(name)?;

    let cfg = config::load_config(repo_root)?;

    let subs_dir = config::repo_lanes_dir(repo_root);
    let sub_dir = subs_dir.join(name);

    if sub_dir.exists() {
        if !force {
            return Err(format!(
                "パフォーマー '{name}' は既に存在します ({})。上書きするには --force を指定してください。",
                sub_dir.display()
            ));
        }
        eprintln!("既存パフォーマーを削除: {}", sub_dir.display());
        remove_sub_workspace(repo_root, &sub_dir)?;
    }

    fs::create_dir_all(&subs_dir).map_err(|e| e.to_string())?;

    match isolation {
        Isolation::Worktree => provision_worktree(repo_root, &sub_dir, branch, &cfg, base)?,
        Isolation::Clone => {
            if base.is_some_and(|b| !b.trim().is_empty()) {
                return Err(
                    "--base は isolation=worktree のみ対応 (clone は root HEAD の複製)".to_string(),
                );
            }
            provision_clone(repo_root, &sub_dir, branch)?
        }
    }

    // provisioning 前に書くと、作成失敗時にも無関係な cwd の .gitignore を変更してしまう。
    if let Err(e) = config::ensure_vp_gitignored(repo_root) {
        eprintln!("⚠ .gitignore への .vp/ 追記失敗 (続行): {e}");
    }

    let mut newly_symlinked = Vec::new();
    for file in &cfg.symlinks {
        let src = repo_root.join(file);
        let dst = sub_dir.join(file);
        if src.exists() {
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let existed = dst.symlink_metadata().is_ok();
            let _ = fs::remove_file(&dst);
            symlink(&src, &dst).map_err(|e| e.to_string())?;
            if !existed {
                newly_symlinked.push(file.as_str());
            }
            eprintln!("  symlink: {file}");
        }
    }
    if cfg.auto_default_symlinks && !newly_symlinked.is_empty() {
        tracing::info!(
            "zero-config sub: auto-symlinking {} default file(s): {}",
            newly_symlinked.len(),
            newly_symlinked.join(", ")
        );
    }

    for file in &cfg.copies {
        let src = repo_root.join(file);
        let dst = sub_dir.join(file);
        if src.exists() {
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            fs::copy(&src, &dst).map_err(|e| e.to_string())?;
            eprintln!("  copy: {file}");
        }
    }

    for pattern in &cfg.symlink_patterns {
        let matches =
            glob::glob(&format!("{}/{pattern}", repo_root.display())).map_err(|e| e.to_string())?;

        for entry in matches.flatten() {
            if entry.to_str().is_some_and(|s| s.contains("/.git/")) {
                continue;
            }
            if let Ok(rel) = entry.strip_prefix(repo_root) {
                let dst = sub_dir.join(rel);
                if !dst.exists() {
                    if let Some(parent) = dst.parent() {
                        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                    }
                    symlink(&entry, &dst).map_err(|e| e.to_string())?;
                    eprintln!("  symlink (pattern): {}", rel.display());
                }
            }
        }
    }

    if let Some(cmd) = &cfg.post_setup {
        eprintln!("実行中: {cmd}");
        let status = Command::new("sh")
            .args(["-c", cmd])
            .current_dir(&sub_dir)
            .status()
            .map_err(|e| e.to_string())?;

        if !status.success() {
            return Err(format!("post-setup 失敗: {cmd}"));
        }
    }

    Ok(sub_dir)
}

fn provision_worktree(
    repo_root: &Path,
    sub_dir: &Path,
    branch: &str,
    cfg: &config::SubConfig,
    base_override: Option<&str>,
) -> Result<(), String> {
    let base = resolve_base_ref(repo_root, cfg, base_override);
    if let Err(e) = run_git_in(repo_root, &["fetch", "origin", &base]) {
        eprintln!("⚠ fetch origin {base} 失敗 (続行、 local ref で worktree 作成): {e}");
    }
    let start_point = resolve_start_point(repo_root, &base);
    eprintln!(
        "{} を worktree add 中 (branch={branch}, base={start_point})...",
        sub_dir.display()
    );
    worktree_add_with_retry(repo_root, sub_dir, branch, &start_point)?;
    init_submodules_best_effort(sub_dir);
    Ok(())
}

fn init_submodules_best_effort(sub_dir: &Path) {
    if let Err(e) = run_git_in(sub_dir, &["submodule", "update", "--init", "--recursive"]) {
        tracing::warn!(
            "submodule update 失敗 (続行、手で git submodule update --init --recursive): {e}"
        );
        eprintln!(
            "⚠ submodule update 失敗 (続行、手で git submodule update --init --recursive): {e}"
        );
    }
}

fn provision_clone(repo_root: &Path, sub_dir: &Path, branch: &str) -> Result<(), String> {
    let remote_url = config::get_remote_url().map_err(|e| e.to_string())?;
    let repo_root_str = repo_root
        .to_str()
        .ok_or("リポジトリルートのパスが有効な UTF-8 ではありません")?;
    let sub_dir_str = sub_dir
        .to_str()
        .ok_or("パフォーマーディレクトリのパスが有効な UTF-8 ではありません")?;
    eprintln!("{} にクローン中...", sub_dir.display());
    run_git(&["clone", "--depth", "1", repo_root_str, sub_dir_str])?;
    run_git_in(sub_dir, &["remote", "set-url", "origin", &remote_url])?;
    run_git_in(sub_dir, &["checkout", "-b", branch])?;
    init_submodules_best_effort(sub_dir);
    Ok(())
}

fn resolve_base_ref(
    repo_root: &Path,
    cfg: &config::SubConfig,
    base_override: Option<&str>,
) -> String {
    if let Some(b) = base_override {
        let b = b.trim();
        if !b.is_empty() {
            return b.to_string();
        }
    }
    if let Some(b) = &cfg.base_ref
        && !b.trim().is_empty()
    {
        return b.clone();
    }
    resolve_default_branch(repo_root).unwrap_or_else(|| "main".to_string())
}

pub fn resolve_default_branch(repo_root: &Path) -> Option<String> {
    if let Some(b) = git_symbolic_default(repo_root) {
        return Some(b);
    }
    let _ = run_git_in(repo_root, &["remote", "set-head", "origin", "-a"]);
    if let Some(b) = git_symbolic_default(repo_root) {
        return Some(b);
    }
    if let Some(b) = gh_default_branch(repo_root) {
        return Some(b);
    }
    for cand in ["main", "master"] {
        if git_rev_parse(repo_root, &format!("origin/{cand}")).is_some() {
            return Some(cand.to_string());
        }
    }
    None
}

fn git_symbolic_default(repo_root: &Path) -> Option<String> {
    let out = Command::new("git")
        .args(["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
        .current_dir(repo_root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    s.strip_prefix("origin/")
        .map(|b| b.to_string())
        .filter(|b| !b.is_empty())
}

fn gh_default_branch(repo_root: &Path) -> Option<String> {
    let out = Command::new("gh")
        .args([
            "repo",
            "view",
            "--json",
            "defaultBranchRef",
            "-q",
            ".defaultBranchRef.name",
        ])
        .current_dir(repo_root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn resolve_start_point(repo_root: &Path, base: &str) -> String {
    for cand in [format!("origin/{base}"), base.to_string()] {
        if git_rev_parse(repo_root, &cand).is_some() {
            return cand;
        }
    }
    "HEAD".to_string()
}

// 並列 worktree add は ref/index lock で衝突しうるが、既存 branch との衝突は再試行で解決しない。
fn worktree_add_with_retry(
    repo_root: &Path,
    sub_dir: &Path,
    branch: &str,
    start_point: &str,
) -> Result<(), String> {
    use nostos::{Outcome, drive_bounded};

    let sub_str = sub_dir
        .to_str()
        .ok_or("パフォーマーディレクトリのパスが有効な UTF-8 ではありません")?;
    let mut last_err = String::new();

    let outcome = drive_bounded(0u64, 4, |attempt| {
        let out = match Command::new("git")
            .args(["worktree", "add", "-b", branch, sub_str, start_point])
            .current_dir(repo_root)
            .output()
        {
            Ok(out) => out,
            Err(e) => return Outcome::Failed(e.to_string()),
        };
        if out.status.success() {
            return Outcome::Done(());
        }
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        if stderr.contains("already exists") || stderr.contains("already used by worktree") {
            return Outcome::Failed(format!(
                "branch '{branch}' は既に存在 / 別の lane が使用中です。別の branch / sub 名を指定してください。\n  git: {}",
                stderr.trim()
            ));
        }
        let is_lock = stderr.contains("lock")
            || stderr.contains("Unable to create")
            || stderr.contains("another git process");
        if is_lock {
            last_err = stderr;
            std::thread::sleep(std::time::Duration::from_millis(120 * (attempt + 1)));
            return Outcome::Reborn(attempt + 1);
        }
        Outcome::Failed(format!("git worktree add 失敗: {}", stderr.trim()))
    });

    match outcome {
        Outcome::Done(()) => Ok(()),
        Outcome::Failed(e) => Err(e),
        Outcome::Reborn(_) => Err(format!(
            "git worktree add が lock 競合で 4 回失敗しました: {}",
            last_err.trim()
        )),
    }
}

fn remove_sub_workspace(repo_root: &Path, sub_dir: &Path) -> Result<(), String> {
    let dotgit = sub_dir.join(".git");
    if dotgit.is_file() {
        let sub_str = sub_dir
            .to_str()
            .ok_or("パフォーマーディレクトリのパスが有効な UTF-8 ではありません")?;
        if run_git_in(repo_root, &["worktree", "remove", "--force", sub_str]).is_err() {
            let _ = fs::remove_dir_all(sub_dir);
        }
        let _ = run_git_in(repo_root, &["worktree", "prune"]);
        Ok(())
    } else {
        let ft = fs::symlink_metadata(sub_dir)
            .map_err(|e| e.to_string())?
            .file_type();
        if ft.is_symlink() {
            return Err(format!(
                "{} は dependency symlink です。sub ではありません。意図的な削除は rm で行ってください。",
                sub_dir.display()
            ));
        }
        fs::remove_dir_all(sub_dir).map_err(|e| e.to_string())
    }
}

// workspace の force 再作成も通る削除関数では消さない。会話の resume まで失われてしまう。
fn clear_lane_state_files(repo_root: &Path, lane: &str) {
    clear_lane_state_files_in(&crate::config::vp_state_dir(), repo_root, lane);
}

// 保存先は claude 固定なので、別 engine の既定 model を流用すると session の agent まで上書きする。
fn resolve_cli_lane_model(
    explicit_model: Option<&str>,
    default_agent: &str,
    default_model: Option<&str>,
) -> Option<String> {
    let claude_default = default_model.filter(|_| default_agent == "claude");
    super::engine_model::resolve_default(explicit_model, claude_default)
}

fn persist_lane_model(repo_root: &Path, lane: &str, model: Option<&str>) -> Result<(), String> {
    let (default_agent, default_model) = crate::settings_file::default_lane_pair();
    let effective = resolve_cli_lane_model(model, &default_agent, default_model.as_deref());
    persist_lane_model_in(
        &crate::config::vp_state_dir(),
        repo_root,
        lane,
        effective.as_deref(),
    )
}

fn persist_lane_model_in(
    base: &Path,
    repo_root: &Path,
    lane: &str,
    model: Option<&str>,
) -> Result<(), String> {
    let Some(model) = model.map(str::trim).filter(|m| !m.is_empty()) else {
        return Ok(());
    };
    if !super::engine_model::is_valid_model(model) {
        return Err(format!("model 名が不正です: {model:?}"));
    }
    let repo = repo_root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown");
    super::session_registry::set_model_in(base, repo, lane, "claude", 1, Some(model))
        .map(|_| ())
        .map_err(|e| format!("model 永続に失敗: {e}"))
}

fn lane_state_repo_key(repo_root: &Path) -> &str {
    repo_root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
}

fn clear_lane_state_files_in(base: &Path, repo_root: &Path, lane: &str) {
    clear_lane_state_in(base, lane_state_repo_key(repo_root), lane);
}

fn lane_stable_id(repo_root: &Path, lane: &str) -> String {
    super::lane_id::load_or_create(lane_state_repo_key(repo_root), lane).to_string()
}

pub(crate) fn clear_lane_state(repo: &str, lane: &str) {
    clear_lane_state_in(&crate::config::vp_state_dir(), repo, lane);
}

fn clear_lane_state_in(base: &Path, repo: &str, lane: &str) {
    // registry を消す前に session を列挙し、同名 lane の作り直しで古い replay が蘇るのを防ぐ。
    let reg = super::session_registry::load_in(base, repo, lane, "claude");
    for s in &reg.sessions {
        let label = super::session_registry::session_label(lane, s.key);
        if let Err(e) = crate::conversation::replay_log::clear_in(base, repo, &label) {
            tracing::warn!(
                "lane state GC: replay log の破棄に失敗 (残置): lane={lane} session={} err={e}",
                s.key
            );
        }
        if let Err(e) = crate::conversation::vpcode_transcript::clear_in(base, repo, &label) {
            tracing::warn!("vpcode transcript の破棄に失敗（repo={repo}, label={label}）: {e}");
        }
    }
    if let Err(e) = super::session_registry::clear_in(base, repo, lane) {
        tracing::warn!("lane state GC: session registry の破棄に失敗 (残置): lane={lane} err={e}");
    }
    if let Err(e) = super::agent_store::clear_in(base, repo, lane) {
        tracing::warn!("lane state GC: agent の破棄に失敗 (残置): lane={lane} err={e}");
    }
    if let Err(e) = crate::daemon::pty_slot::clear_replay_in(base, repo, lane) {
        tracing::warn!("lane state GC: terminal replay の破棄に失敗 (残置): lane={lane} err={e}");
    }
    if let Err(e) = super::lane_id::clear_in(base, repo, lane) {
        tracing::warn!("lane state GC: lane_id の破棄に失敗 (残置): lane={lane} err={e}");
    }
}

// Path::is_dir は symlink を辿るため、依存 repo への link を lane と誤認する。file_type で先に除外する。
fn is_sub_entry(entry: &fs::DirEntry) -> bool {
    match entry.file_type() {
        Ok(ft) => !ft.is_symlink() && ft.is_dir(),
        Err(_) => false,
    }
}

pub fn list_subs() -> Result<(), String> {
    let Ok(repo_root) = config::find_repo_root() else {
        return Ok(());
    };
    let pl_dir = config::repo_lanes_dir(&repo_root);
    if !pl_dir.exists() {
        return Ok(());
    }
    let entries = fs::read_dir(&pl_dir).map_err(|e| e.to_string())?;
    for entry in entries.flatten() {
        if !is_sub_entry(&entry) {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let branch = get_branch(&path).unwrap_or_else(|| "-".to_string());
        println!("{name}\t{branch}\t{}", path.display());
    }
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct InactiveSubEntry {
    pub name: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

pub fn find_sub_for_repo(repo_root: &Path, name: &str) -> Option<PathBuf> {
    let pl_dir = config::repo_lanes_dir(repo_root);
    let entries = fs::read_dir(&pl_dir).ok()?;
    for entry in entries.flatten() {
        if is_sub_entry(&entry) && entry.file_name() == std::ffi::OsStr::new(name) {
            return Some(entry.path());
        }
    }
    None
}

pub fn list_subs_for_repo(repo_root: &Path) -> Vec<InactiveSubEntry> {
    let mut out = Vec::new();
    let pl_dir = config::repo_lanes_dir(repo_root);
    let Ok(entries) = fs::read_dir(&pl_dir) else {
        return out;
    };
    for entry in entries.flatten() {
        if !is_sub_entry(&entry) {
            continue;
        }
        let path = entry.path();
        let dir_name = entry.file_name();
        out.push(InactiveSubEntry {
            name: dir_name.to_string_lossy().into_owned(),
            path: path.to_string_lossy().into_owned(),
            branch: get_branch(&path),
        });
    }
    out
}

pub fn resolve_lane_index_by_sub_name(repo_root: &Path, sub_name: &str) -> Option<u16> {
    let mut names: Vec<String> = list_subs_for_repo(repo_root)
        .into_iter()
        .map(|e| e.name)
        .collect();
    names.sort();
    names
        .iter()
        .position(|n| n == sub_name)
        .map(|i| (i + 1) as u16)
}

pub fn sub_path(name: &str) -> Result<(), String> {
    let repo_root = config::find_repo_root().map_err(|e| e.to_string())?;
    let Some(found) = find_sub_dir(&repo_root, name) else {
        return Err(format!(
            "パフォーマー '{name}' が見つかりません。`vp lane ls` で一覧を確認してください。"
        ));
    };
    println!("{}", found.display());
    Ok(())
}

pub fn remove_sub(name: Option<&str>, all: bool, force: bool) -> Result<(), String> {
    let repo_root = config::find_repo_root().map_err(|e| e.to_string())?;
    let pl_dir = config::repo_lanes_dir(&repo_root);

    if all {
        if !force {
            return Err("--all には --force が必要です（誤削除防止）".into());
        }
        if !pl_dir.exists() {
            eprintln!("削除対象のパフォーマーはありませんでした");
            return Ok(());
        }
        // lanes 全体を削除すると依存 repo への symlink も消えて build の依存解決が壊れる。
        let subs: Vec<(String, PathBuf)> = fs::read_dir(&pl_dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(is_sub_entry)
                    .map(|e| (e.file_name().to_string_lossy().to_string(), e.path()))
                    .collect()
            })
            .unwrap_or_default();
        if subs.is_empty() {
            eprintln!("削除対象のパフォーマーはありませんでした");
            return Ok(());
        }
        for (name, dir) in &subs {
            if let Err(e) = remove_sub_workspace(&repo_root, dir) {
                eprintln!("⚠ パフォーマー削除に失敗: {name} ({e})");
            }
            clear_lane_state_files(&repo_root, name);
        }
        eprintln!("repo-local パフォーマー全削除: {} 件", subs.len());
        return Ok(());
    }

    let name = name.ok_or("パフォーマー名を指定するか --all --force を使用してください")?;
    config::validate_existing_sub_name(name)?;

    let Some(sub_dir) = find_sub_dir(&repo_root, name) else {
        clear_lane_state_files(&repo_root, name);
        return Err(format!(
            "パフォーマー '{name}' が見つかりません。`vp lane ls` で一覧を確認してください。"
        ));
    };
    remove_sub_workspace(&repo_root, &sub_dir)?;
    clear_lane_state_files(&repo_root, name);
    eprintln!("削除: {}", sub_dir.display());
    Ok(())
}

pub fn status_subs() -> Result<(), String> {
    let mut found = false;

    if let Ok(repo_root) = config::find_repo_root() {
        let pl_dir = config::repo_lanes_dir(&repo_root);
        if pl_dir.exists()
            && let Ok(entries) = fs::read_dir(&pl_dir)
        {
            for entry in entries.flatten() {
                if !is_sub_entry(&entry) {
                    continue;
                }
                let path = entry.path();
                if !path.join(".git").exists() {
                    continue;
                }
                found = true;
                print_sub_status_row(&path, &entry.file_name().to_string_lossy());
            }
        }
    }

    if !found {
        eprintln!("パフォーマーはありません。`vp lane new <name> <branch>` で作成できます。");
    }

    Ok(())
}

// 起点を取得できない場合はその事実を表示する。移動済みの起点を予約名と取り違えうる。
pub(crate) fn origin_for_cleanup(repo_root: &Path) -> String {
    let reserved = vp_paths::ROOT_LANE_NAME.to_string();
    let Some(repo_path) = repo_root.to_str() else {
        return reserved;
    };
    let resp = crate::commands::process_client::daemon_repo_request_blocking(
        crate::cli::daemon_port(),
        repo_path,
        "lane_origin_get",
        serde_json::json!({}),
    );
    match resp.and_then(|v| Ok(serde_json::from_value::<crate::host::ledger::Origin>(v)?)) {
        Ok(origin) => origin.name,
        Err(e) => {
            eprintln!(
                "[vp] 開発起点を帳簿から確認できませんでした（既定 '{reserved}' として続行）: {e}"
            );
            reserved
        }
    }
}

// repo-proxy では repo 不在と問い合わせ失敗を区別できないため、cross-repo 一覧を使う。
fn liveness_for_cleanup(repo_root: &Path) -> crate::host::liveness::Liveness {
    use crate::host::liveness::Liveness;
    if skip_daemon_for_test() {
        return Liveness::Known(Vec::new());
    }
    let Some(repo_path) = repo_root.to_str() else {
        return Liveness::Unknown("repo path に invalid UTF-8".to_string());
    };
    match crate::commands::process_client::daemon_lanes_snapshot_blocking(crate::cli::daemon_port())
    {
        Ok(snapshot) => Liveness::Known(crate::host::liveness::running_lanes_in(
            &snapshot,
            Path::new(repo_path),
        )),
        Err(e) => Liveness::Unknown(e.to_string()),
    }
}

pub(crate) trait FarewellLedger {
    fn observe(
        &mut self,
        repo_root: &Path,
        observations: &[crate::host::ledger::FarewellObservation],
    ) -> Vec<crate::host::ledger::FarewellEntry>;

    fn reclaimed(&mut self, repo_root: &Path, entries: &[crate::host::ledger::FarewellObservation]);
}

// テストでは稼働状況と帳簿の両方を止めないと、残った問い合わせが daemon の timeout を待つ。
pub(crate) struct DaemonFarewellLedger;

fn skip_daemon_for_test() -> bool {
    std::env::var("VP_TEST_NO_RUNNING_LANES").as_deref() == Ok("1")
}

impl FarewellLedger for DaemonFarewellLedger {
    fn observe(
        &mut self,
        repo_root: &Path,
        observations: &[crate::host::ledger::FarewellObservation],
    ) -> Vec<crate::host::ledger::FarewellEntry> {
        if skip_daemon_for_test() {
            return Vec::new();
        }
        let Some(path) = repo_root.to_str() else {
            return Vec::new();
        };
        crate::daemon_client::farewell_observe_blocking(path, observations).unwrap_or_default()
    }

    fn reclaimed(
        &mut self,
        repo_root: &Path,
        entries: &[crate::host::ledger::FarewellObservation],
    ) {
        if skip_daemon_for_test() {
            return;
        }
        let Some(path) = repo_root.to_str() else {
            return;
        };
        if crate::daemon_client::farewell_reclaimed_blocking(path, entries).is_none() {
            eprintln!("[vp] 見送りを帳簿に記録できませんでした（削除自体は完了しています）");
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CleanupOutcome {
    Held,
    Nothing,
    Surveyed { reclaimable: usize },
    Removed { count: usize },
}

pub fn cleanup_subs(force: bool) -> Result<(), String> {
    let Ok(repo_root) = config::find_repo_root() else {
        eprintln!("クリーンアップ対象はありません。");
        return Ok(());
    };
    let liveness = liveness_for_cleanup(&repo_root);
    cleanup_subs_with(
        &mut std::io::stderr(),
        &repo_root,
        force,
        &liveness,
        origin_for_cleanup,
        &mut DaemonFarewellLedger,
    )
    .map(|_| ())
}

fn cleanup_subs_with(
    out: &mut dyn std::io::Write,
    repo_root: &Path,
    force: bool,
    liveness: &crate::host::liveness::Liveness,
    resolve_origin: impl FnOnce(&Path) -> String,
    ledger: &mut dyn FarewellLedger,
) -> Result<CleanupOutcome, String> {
    cleanup_subs_run(out, repo_root, force, liveness, resolve_origin, ledger).map(|r| r.outcome)
}

/// `vp lane cleanup` の 1 回分の結果。`vp tidy` は判定の中身と回収した lane 名も描く。
#[derive(Debug, Clone)]
pub(crate) struct CleanupRun {
    pub outcome: CleanupOutcome,
    pub held_reason: Option<String>,
    pub reports: Vec<crate::host::farewell::FarewellReport>,
    pub removed: Vec<String>,
}

pub(crate) fn cleanup_subs_run(
    out: &mut dyn std::io::Write,
    repo_root: &Path,
    force: bool,
    liveness: &crate::host::liveness::Liveness,
    resolve_origin: impl FnOnce(&Path) -> String,
    ledger: &mut dyn FarewellLedger,
) -> Result<CleanupRun, String> {
    use crate::host::farewell::FarewellVerdict;
    let run = |outcome, reports, removed| CleanupRun {
        outcome,
        held_reason: None,
        reports,
        removed,
    };

    // 稼働状況が不明な時は削除可否自体を判定できないため、force でも survey に進まない。
    let running = match liveness.lanes_for_survey() {
        Ok(lanes) => lanes,
        Err(reason) => {
            let _ = writeln!(
                out,
                "稼働状況を確認できないため見送りを保留しました（1 件も削除していません）。"
            );
            let _ = writeln!(out, "  理由: {reason}");
            let _ = writeln!(
                out,
                "  daemon を起動してから再実行してください（`vp daemon status` / `vp daemon start`）。"
            );
            return Ok(CleanupRun {
                outcome: CleanupOutcome::Held,
                held_reason: Some(reason.to_string()),
                reports: Vec::new(),
                removed: Vec::new(),
            });
        }
    };

    let origin = resolve_origin(repo_root);
    let reports = crate::host::farewell::survey_repo(repo_root, running, &origin);
    if reports.is_empty() {
        let _ = writeln!(out, "クリーンアップ対象はありません。");
        return Ok(run(CleanupOutcome::Nothing, reports, Vec::new()));
    }

    // 帳簿の key（安定 id）は **lane を消す前に**解決する — 削除すると id の state file が
    // 消えるため、後から引くと別 id が生えて記録が「知らない lane」になる。
    let observations: Vec<crate::host::ledger::FarewellObservation> = reports
        .iter()
        .map(|r| crate::host::ledger::FarewellObservation {
            lane_id: lane_stable_id(repo_root, &r.facts.name),
            lane_name: r.facts.name.clone(),
            verdict: r.verdict.clone(),
        })
        .collect();
    let pending: std::collections::HashMap<String, crate::host::ledger::FarewellEntry> = ledger
        .observe(repo_root, &observations)
        .into_iter()
        .map(|e| (e.lane_id.clone(), e))
        .collect();

    let mut to_remove: Vec<(
        &crate::host::farewell::FarewellReport,
        &crate::host::ledger::FarewellObservation,
    )> = Vec::new();
    let mut ask_human = 0usize;
    for (r, obs) in reports.iter().zip(observations.iter()) {
        match &r.verdict {
            FarewellVerdict::Reclaim { reason } => {
                let _ = writeln!(out, "  削除可能: {} ({})", r.facts.name, reason);
                to_remove.push((r, obs));
            }
            FarewellVerdict::AskHuman { reason } => {
                // 滞留の注記は帳簿から。lane 名は survey が持つ**生きた名前**を出す
                // （帳簿の名前は記録時点のスナップショットなので、rename 後は古い）。
                let note = pending
                    .get(&obs.lane_id)
                    .and_then(crate::host::ledger::stagnation_note)
                    .map(|n| format!(" — {n}"))
                    .unwrap_or_default();
                let _ = writeln!(out, "  ⚠️ 要判断: {} ({reason}){note}", r.facts.name);
                ask_human += 1;
            }
            FarewellVerdict::Keep { reason } => {
                let _ = writeln!(out, "  保持: {} ({})", r.facts.name, reason);
            }
        }
    }

    if to_remove.is_empty() {
        let _ = writeln!(out, "\n自動で削除できる sub はありません。");
        if ask_human > 0 {
            let _ = writeln!(
                out,
                "{ask_human} 件は事実だけで判断できないため、人の確認が要ります。"
            );
        }
        return Ok(run(
            CleanupOutcome::Surveyed { reclaimable: 0 },
            reports.clone(),
            Vec::new(),
        ));
    }

    if !force {
        let _ = writeln!(
            out,
            "\n実際に削除するには `vp lane cleanup --force` を実行してください。"
        );
        if ask_human > 0 {
            let _ = writeln!(out, "（⚠️ の {ask_human} 件は --force でも削除しません）");
        }
        return Ok(run(
            CleanupOutcome::Surveyed {
                reclaimable: to_remove.len(),
            },
            reports.clone(),
            Vec::new(),
        ));
    }

    let mut reclaimed: Vec<crate::host::ledger::FarewellObservation> = Vec::new();
    for (r, obs) in &to_remove {
        let path = config::repo_lanes_dir(repo_root).join(&r.facts.name);
        remove_sub_workspace(repo_root, &path)?;
        clear_lane_state_files(repo_root, &r.facts.name);
        // worktree 削除後は cwd が無いので branch を引き直せない。削除前に集めた値を使う。
        if let Some(b) = r.facts.branch.as_deref() {
            let _ = run_git_in(repo_root, &["branch", "-d", b]);
        }
        let _ = writeln!(out, "  削除: {}", r.facts.name);
        reclaimed.push((*obs).clone());
    }

    ledger.reclaimed(repo_root, &reclaimed);

    let _ = writeln!(out, "{} パフォーマーを削除しました。", to_remove.len());
    if ask_human > 0 {
        let _ = writeln!(out, "⚠️ {ask_human} 件は人の確認待ちのため残しました。");
    }
    let removed = reclaimed.iter().map(|o| o.lane_name.clone()).collect();
    Ok(run(
        CleanupOutcome::Removed {
            count: to_remove.len(),
        },
        reports.clone(),
        removed,
    ))
}

pub fn show_farewell_history(limit: usize) -> Result<(), String> {
    let repo_root = config::find_repo_root().map_err(|_| "git repo の中で実行してください")?;
    let path = repo_root
        .to_str()
        .ok_or_else(|| "repo path に invalid UTF-8".to_string())?;
    let entries = crate::daemon_client::farewell_log_blocking(path, limit).ok_or_else(|| {
        "帳簿は daemon が専有しているため、daemon 稼働中のみ読めます（`vp daemon start`）"
            .to_string()
    })?;
    if entries.is_empty() {
        eprintln!("見送りの記録はまだありません（`vp lane cleanup` を走らせると記録されます）。");
        return Ok(());
    }
    for entry in &entries {
        println!("{}", crate::host::ledger::format_history_line(entry));
    }
    Ok(())
}

fn print_sub_status_row(path: &Path, name: &str) {
    let branch = get_branch(path).unwrap_or_else(|| "-".to_string());
    let changes = count_changes(path);
    let ahead_behind = get_ahead_behind(path);
    let last_commit = get_last_commit(path);
    let changes_str = if changes > 0 {
        format!("{changes} files")
    } else {
        "clean".to_string()
    };
    println!("{name}\t{branch}\t{changes_str}\t{ahead_behind}\t{last_commit}");
}

fn find_sub_dir(repo_root: &Path, name: &str) -> Option<PathBuf> {
    let dir = config::repo_lanes_dir(repo_root).join(name);
    // dep symlink は sub ではない (delete が dep を対象に取るのを防ぐ、defense-in-depth の壁 1)。
    // `symlink_metadata` は symlink を辿らないので、symlink を弾いた上で実 dir のみ Some。
    match fs::symlink_metadata(&dir) {
        Ok(md) if !md.file_type().is_symlink() && md.is_dir() => Some(dir),
        _ => None,
    }
}

fn capture_dirty_diff(repo_root: &Path) -> Result<Option<String>, String> {
    // git apply へ渡すため、利用者の external diff driver による semantic 出力を使わない。
    let tracked = Command::new("git")
        .args(["diff", "--no-ext-diff", "HEAD"])
        .current_dir(repo_root)
        .output()
        .map_err(|e| e.to_string())?;

    if !tracked.status.success() {
        return Err("git diff HEAD に失敗しました".to_string());
    }

    let diff = String::from_utf8_lossy(&tracked.stdout).to_string();

    let untracked = Command::new("git")
        .args(["ls-files", "--others", "--exclude-standard"])
        .current_dir(repo_root)
        .output()
        .map_err(|e| e.to_string())?;

    let mut full_diff = diff;

    if untracked.status.success() {
        for file in String::from_utf8_lossy(&untracked.stdout).lines() {
            let file = file.trim();
            if file.is_empty() {
                continue;
            }
            let file_diff = Command::new("git")
                .args([
                    "diff",
                    "--no-ext-diff",
                    "--no-index",
                    "--",
                    "/dev/null",
                    file,
                ])
                .current_dir(repo_root)
                .output()
                .ok();
            if let Some(output) = file_diff {
                let patch = String::from_utf8_lossy(&output.stdout);
                if !patch.is_empty() {
                    for line in patch.lines() {
                        if line.starts_with("+++ ") && !line.contains("/dev/null") {
                            full_diff.push_str(&format!("+++ b/{file}\n"));
                        } else if line.starts_with("--- /dev/null") {
                            full_diff.push_str("--- /dev/null\n");
                        } else if line.starts_with("diff --git") {
                            full_diff.push_str(&format!("diff --git a/{file} b/{file}\n"));
                        } else {
                            full_diff.push_str(line);
                            full_diff.push('\n');
                        }
                    }
                }
            }
        }
    }

    if full_diff.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(full_diff))
    }
}

fn apply_patch(sub_dir: &Path, patch: &str) -> Result<(), String> {
    let mut child = Command::new("git")
        .args(["apply", "--allow-empty", "-"])
        .current_dir(sub_dir)
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;

    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        stdin
            .write_all(patch.as_bytes())
            .map_err(|e| e.to_string())?;
    }

    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git apply failed: {stderr}"));
    }

    Ok(())
}

fn run_git(args: &[&str]) -> Result<(), String> {
    let output = Command::new("git")
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git {} failed: {stderr}", args.join(" ")));
    }
    Ok(())
}

pub(crate) fn run_git_in(dir: &std::path::Path, args: &[&str]) -> Result<(), String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git {} failed: {stderr}", args.join(" ")));
    }
    Ok(())
}

pub(crate) fn count_changes(dir: &std::path::Path) -> usize {
    let output = Command::new("git")
        .args(["status", "--short"])
        .current_dir(dir)
        .output()
        .ok();
    match output {
        Some(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter(|l| !l.is_empty())
            .count(),
        _ => 0,
    }
}

fn get_ahead_behind(dir: &std::path::Path) -> String {
    let output = Command::new("git")
        .args(["rev-list", "--left-right", "--count", "HEAD...@{upstream}"])
        .current_dir(dir)
        .output()
        .ok();
    match output {
        Some(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let parts: Vec<&str> = s.split('\t').collect();
            if parts.len() == 2 {
                let ahead: i32 = parts[0].parse().unwrap_or(0);
                let behind: i32 = parts[1].parse().unwrap_or(0);
                match (ahead, behind) {
                    (0, 0) => "up-to-date".to_string(),
                    (a, 0) => format!("↑{a}"),
                    (0, b) => format!("↓{b}"),
                    (a, b) => format!("↑{a}↓{b}"),
                }
            } else {
                "-".to_string()
            }
        }
        _ => "local".to_string(),
    }
}

fn get_last_commit(dir: &std::path::Path) -> String {
    let output = Command::new("git")
        .args(["log", "--oneline", "-1"])
        .current_dir(dir)
        .output()
        .ok();
    match output {
        Some(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => "-".to_string(),
    }
}

pub(crate) fn is_branch_merged(sub_dir: &std::path::Path, default_branch: &str) -> bool {
    let remote_ref = format!("origin/{default_branch}");
    let remote_sha = git_rev_parse(sub_dir, &remote_ref);
    if remote_sha.is_none() {
        return false;
    }
    if git_rev_parse(sub_dir, "HEAD") == remote_sha {
        return false;
    }
    git_is_ancestor(sub_dir, "HEAD", &remote_ref)
}

// 同名 branch の再利用で過去の merged PR を拾いうるため、名前だけでなく head commit の包含を確認する。
pub(crate) fn is_branch_squash_merged(sub_dir: &Path, default_branch: &str) -> bool {
    if let Some(branch) = get_branch(sub_dir)
        && let Some(head_oid) = gh_merged_pr_head_oid(sub_dir, &branch)
        && head_contained_in_merged_commit(sub_dir, &head_oid) == Some(true)
    {
        return true;
    }
    all_commits_patch_equivalent(sub_dir, &format!("origin/{default_branch}"))
}

fn git_is_ancestor(dir: &Path, a: &str, b: &str) -> bool {
    Command::new("git")
        .args(["merge-base", "--is-ancestor", a, b])
        .current_dir(dir)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn gh_merged_pr_head_oid(dir: &Path, branch: &str) -> Option<String> {
    let output = Command::new("gh")
        .args([
            "pr",
            "list",
            "--head",
            branch,
            "--state",
            "merged",
            "--limit",
            "1",
            "--json",
            "headRefOid",
            "-q",
            ".[0].headRefOid",
        ])
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let oid = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!oid.is_empty() && oid.chars().all(|c| c.is_ascii_hexdigit())).then_some(oid)
}

fn head_contained_in_merged_commit(dir: &Path, head_oid: &str) -> Option<bool> {
    // `git rev-parse` は 40 桁 hex を実在確認せずそのまま返すので、 `cat-file -e` で commit
    // object の実在を確認する (存在しない oid で誤って ancestry 判定に進まない)。
    let exists = Command::new("git")
        .args(["cat-file", "-e", &format!("{head_oid}^{{commit}}")])
        .current_dir(dir)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !exists {
        return None;
    }
    Some(git_is_ancestor(dir, "HEAD", head_oid))
}

fn all_commits_patch_equivalent(dir: &Path, remote_ref: &str) -> bool {
    let output = Command::new("git")
        .args(["cherry", remote_ref, "HEAD"])
        .current_dir(dir)
        .output()
        .ok();
    match output {
        Some(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout);
            let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
            !lines.is_empty() && lines.iter().all(|l| l.starts_with('-'))
        }
        _ => false,
    }
}

fn git_rev_parse(dir: &std::path::Path, rev: &str) -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", rev])
        .current_dir(dir)
        .output()
        .ok()?;
    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        None
    }
}

pub(crate) fn get_branch(dir: &std::path::Path) -> Option<String> {
    let output = Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(dir)
        .output()
        .ok()?;

    if output.status.success() {
        let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if branch.is_empty() {
            None
        } else {
            Some(branch)
        }
    } else {
        None
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SubStatus {
    pub branch: Option<String>,
    pub dirty_count: usize,
    pub ahead: u32,
    pub behind: u32,
    pub has_upstream: bool,
    pub last_commit: String,
    pub is_merged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_tier: Option<crate::flow::DiffTier>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tier_reasons: Vec<String>,
}

pub fn sub_status(dir: &Path) -> SubStatus {
    let branch = get_branch(dir);
    let dirty_count = count_changes(dir);
    let (ahead, behind, has_upstream) = get_ahead_behind_counts(dir);
    let last_commit = get_last_commit(dir);
    let default_branch = resolve_default_branch(dir).unwrap_or_else(|| "main".to_string());
    let is_merged = is_branch_merged(dir, &default_branch);
    let (diff_tier, tier_reasons) = match classify_worktree(dir) {
        Ok(Some(c)) => (Some(c.tier), c.reasons),
        Ok(None) => (None, vec![]),
        Err(e) => (None, vec![format!("diff 分類を取得できません: {e}")]),
    };
    SubStatus {
        diff_tier,
        tier_reasons,
        branch,
        dirty_count,
        ahead,
        behind,
        has_upstream,
        last_commit,
        is_merged,
    }
}

fn get_ahead_behind_counts(dir: &Path) -> (u32, u32, bool) {
    let output = Command::new("git")
        .args(["rev-list", "--left-right", "--count", "HEAD...@{upstream}"])
        .current_dir(dir)
        .output()
        .ok();
    match output {
        Some(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let parts: Vec<&str> = s.split('\t').collect();
            if parts.len() == 2 {
                let ahead: u32 = parts[0].parse().unwrap_or(0);
                let behind: u32 = parts[1].parse().unwrap_or(0);
                (ahead, behind, true)
            } else {
                (0, 0, false)
            }
        }
        _ => (0, 0, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as Cmd;

    #[test]
    fn cleanup_holds_when_liveness_is_unknown() {
        use crate::host::liveness::Liveness;

        let root = std::env::temp_dir().join(format!("vp-cleanup-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lane_dir = config::repo_lanes_dir(&root).join("w1");
        std::fs::create_dir_all(&lane_dir).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&lane_dir)
                .output()
                .expect("git 実行");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(lane_dir.join("a.txt"), "one").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "init"]);

        let origin = |_: &Path| vp_paths::ROOT_LANE_NAME.to_string();
        let mut ledger = SpyLedger::default();
        let mut out = Vec::new();

        let held = cleanup_subs_with(
            &mut out,
            &root,
            true,
            &Liveness::Unknown("Daemon 不達".to_string()),
            |_| panic!("保留するなら起点照会まで進んではいけない"),
            &mut ledger,
        )
        .expect("保留は Err ではない");
        assert_eq!(held, CleanupOutcome::Held);
        assert!(lane_dir.exists(), "保留中に lane を消してはいけない");
        assert!(
            ledger.observed.is_empty() && ledger.reclaimed.is_empty(),
            "保留したら帳簿に書かない（事実が無い状態を履歴に残さない）: {ledger:?}"
        );

        let surveyed = cleanup_subs_with(
            &mut out,
            &root,
            false,
            &Liveness::Known(Vec::new()),
            origin,
            &mut ledger,
        )
        .expect("判定は Err ではない");
        assert!(
            !matches!(surveyed, CleanupOutcome::Held),
            "0 件は不明ではない: {surveyed:?}"
        );
        assert!(lane_dir.exists(), "dry-run では消えない");
        assert_eq!(
            ledger.observed.len(),
            1,
            "判定まで進んだら観測は帳簿へ送られる（= 保留の 0 件が『書けない』ではないことの裏取り）"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    // `vp lane new` / 素の `git worktree add` で作った engine 無しの worktree も、
    // `vp lane cleanup` の市民として同じ規則で判定・回収される（2B）。
    #[test]
    fn bare_worktrees_without_engine_are_judged_and_reclaimed() {
        use crate::host::liveness::Liveness;
        use crate::lane::test_repo::TempRepo;

        let _state = crate::test_env::state_dir();
        let repo = TempRepo::new();

        let merged = repo.add_lane("merged");
        repo.commit(&merged, "m.txt", "m");
        repo.merge_ff(&merged);

        let squashed = repo.add_lane("squashed");
        repo.commit(&squashed, "s.txt", "s");
        repo.merge_squash("wip/squashed");

        let empty = repo.add_lane("empty");

        let dirty = repo.add_lane("dirty");
        std::fs::write(dirty.join("wip.txt"), "unsaved").unwrap();

        let working = repo.add_lane("working");
        repo.commit(&working, "w.txt", "w");

        let verdicts: std::collections::BTreeMap<String, &'static str> =
            crate::host::farewell::survey_repo(&repo.root, &[], vp_paths::ROOT_LANE_NAME)
                .into_iter()
                .map(|r| {
                    assert!(
                        !r.facts.is_running,
                        "engine の無い worktree は稼働中ではない"
                    );
                    (r.facts.name.clone(), r.verdict.label())
                })
                .collect();
        assert_eq!(
            verdicts["merged"], "reclaim",
            "ancestry merge 済み: {verdicts:?}"
        );
        assert_eq!(
            verdicts["squashed"], "reclaim",
            "squash merge 済み: {verdicts:?}"
        );
        assert_eq!(
            verdicts["empty"], "reclaim",
            "独自 commit 無し・remote 無し: {verdicts:?}"
        );
        assert_eq!(
            verdicts["dirty"], "ask_human",
            "未コミットは人へ: {verdicts:?}"
        );
        assert_eq!(
            verdicts["working"], "keep",
            "未 merge の仕事は保持: {verdicts:?}"
        );

        // daemon が見えない時は 1 件も消さない（--force でも）。
        let mut out = Vec::new();
        let held = cleanup_subs_with(
            &mut out,
            &repo.root,
            true,
            &Liveness::Unknown("daemon 未起動".to_string()),
            |_| vp_paths::ROOT_LANE_NAME.to_string(),
            &mut SpyLedger::default(),
        )
        .unwrap();
        assert_eq!(held, CleanupOutcome::Held);
        assert!(merged.exists() && empty.exists(), "保留中は消さない");

        let mut ledger = SpyLedger::default();
        let removed = cleanup_subs_with(
            &mut out,
            &repo.root,
            true,
            &Liveness::Known(Vec::new()),
            |_| vp_paths::ROOT_LANE_NAME.to_string(),
            &mut ledger,
        )
        .unwrap();
        assert_eq!(removed, CleanupOutcome::Removed { count: 3 });
        assert!(!merged.exists() && !squashed.exists() && !empty.exists());
        assert!(dirty.join("wip.txt").exists(), "未コミット作業は守られる");
        assert!(working.exists(), "未 merge の仕事は守られる");
        let worktrees = crate::lane::test_repo::git(&repo.root, &["worktree", "list"]);
        assert!(
            !worktrees.contains("/merged") && !worktrees.contains("/empty"),
            "git の worktree 台帳からも外れる: {worktrees}"
        );
        let branches = crate::lane::test_repo::git(&repo.root, &["branch", "--list", "wip/*"]);
        assert!(
            !branches.contains("wip/merged") && !branches.contains("wip/empty"),
            "取り込み済みの branch も畳む: {branches}"
        );
        assert!(
            matches!(ledger.reclaimed.first().map(|v| v.len()), Some(3)),
            "回収は帳簿へ: {ledger:?}"
        );
    }

    #[derive(Debug, Default)]
    struct SpyLedger {
        observed: Vec<Vec<crate::host::ledger::FarewellObservation>>,
        reclaimed: Vec<Vec<crate::host::ledger::FarewellObservation>>,
        pending: Vec<crate::host::ledger::FarewellEntry>,
    }

    impl FarewellLedger for SpyLedger {
        fn observe(
            &mut self,
            _repo_root: &Path,
            observations: &[crate::host::ledger::FarewellObservation],
        ) -> Vec<crate::host::ledger::FarewellEntry> {
            self.observed.push(observations.to_vec());
            self.pending.clone()
        }

        fn reclaimed(
            &mut self,
            _repo_root: &Path,
            entries: &[crate::host::ledger::FarewellObservation],
        ) {
            self.reclaimed.push(entries.to_vec());
        }
    }

    #[test]
    fn cleanup_output_carries_stagnation_from_ledger() {
        use crate::host::liveness::Liveness;

        let _state = crate::test_env::state_dir();

        let root = std::env::temp_dir().join(format!("vp-cleanup-stag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lane_dir = config::repo_lanes_dir(&root).join("w1");
        std::fs::create_dir_all(&lane_dir).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&lane_dir)
                .output()
                .expect("git 実行");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(lane_dir.join("a.txt"), "one").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "init"]);
        std::fs::write(lane_dir.join("a.txt"), "two").unwrap();

        let lane_id = lane_stable_id(&root, "w1");
        let mut ledger = SpyLedger {
            pending: vec![crate::host::ledger::FarewellEntry {
                lane_id: lane_id.clone(),
                lane_name: "古い名前".to_string(),
                kind: crate::host::ledger::FarewellKind::Pending,
                reason: "未コミットの変更".to_string(),
                streak: 3,
                first_seen_at: "2026-07-15T00:00:00+00:00".to_string(),
                last_seen_at: "2026-07-21T00:00:00+00:00".to_string(),
                ongoing: true,
            }],
            ..Default::default()
        };

        let mut out = Vec::new();
        cleanup_subs_with(
            &mut out,
            &root,
            false,
            &Liveness::Known(Vec::new()),
            |_| vp_paths::ROOT_LANE_NAME.to_string(),
            &mut ledger,
        )
        .expect("判定は Err ではない");

        let text = String::from_utf8(out).expect("utf-8");
        assert!(text.contains("⚠️ 要判断: w1"), "要判断行が出る: {text}");
        assert!(
            text.contains("3 回連続、初回 2026-07-15"),
            "帳簿の滞留が出力に出る（読み手が効いている）: {text}"
        );
        assert!(
            !text.contains("古い名前"),
            "表示名は survey の生きた名前（帳簿のスナップショットではない）: {text}"
        );

        let sent = ledger.observed.first().expect("観測が送られる");
        let w1 = sent
            .iter()
            .find(|o| o.lane_name == "w1")
            .expect("w1 の観測");
        assert_eq!(w1.lane_id, lane_id, "帳簿の key は安定 id");
        assert!(!w1.lane_id.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn recreated_lane_gets_a_fresh_stable_id() {
        let _state = crate::test_env::state_dir();
        let root = std::env::temp_dir().join(format!("vp-cleanup-freshid-{}", std::process::id()));

        let first = lane_stable_id(&root, "w1");
        assert_eq!(lane_stable_id(&root, "w1"), first, "同じ lane は同じ id");

        clear_lane_state_files(&root, "w1");
        let second = lane_stable_id(&root, "w1");
        assert_ne!(
            first, second,
            "同名で作り直した lane は別 id（前の履歴と混ざらない）"
        );
    }

    #[test]
    fn clear_lane_state_files_uses_repo_basename_key() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let repo_root = tmp.path().join("parent").join("vp");
        crate::lane::session_registry::set_root_mode_in(
            base,
            "vp",
            "feat",
            "claude",
            crate::lane::session_registry::SessionMode::Gui,
        )
        .expect("record mode");
        crate::lane::session_registry::set_conversation_in(
            base,
            "vp",
            "feat",
            "claude",
            1,
            Some("sess-1"),
        )
        .expect("record session conversation");

        clear_lane_state_files_in(base, &repo_root, "feat");

        assert_eq!(
            crate::lane::session_registry::root_mode_in(base, "vp", "feat"),
            crate::lane::session_registry::SessionMode::Tui,
            "registry file が消え、Mode も既定（Tui）に戻る"
        );
        assert_eq!(
            crate::lane::session_registry::load_in(base, "vp", "feat", "claude").sessions[0]
                .conversation,
            None,
            "registry file が消え、既定形（会話 id なし）に戻る"
        );
        clear_lane_state_files_in(base, &repo_root, "feat");
    }

    #[test]
    fn clear_lane_state_removes_all_six_state_files_and_is_scoped() {
        use crate::conversation::{ConversationEvent, replay_log};
        use crate::daemon::pty_slot;
        use crate::lane::{agent_store, lane_id, session_registry};

        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();

        let seed = |lane: &str| {
            session_registry::set_root_mode_in(
                base,
                "vp",
                lane,
                "claude",
                session_registry::SessionMode::Gui,
            )
            .expect("registry mode");
            session_registry::set_conversation_in(base, "vp", lane, "claude", 1, Some("sess-1"))
                .expect("registry #1");
            session_registry::create_in(
                base,
                "vp",
                lane,
                "claude",
                "codex",
                session_registry::SessionMode::Gui,
                true,
            )
            .expect("registry #2");
            session_registry::set_model_in(base, "vp", lane, "claude", 1, Some("sonnet"))
                .expect("session model");
            agent_store::record_in(base, "vp", lane, "codex").expect("agent");
            let ev = ConversationEvent::MessageChunk {
                text: "hi".to_string(),
            };
            replay_log::append_in(base, "vp", lane, &ev).expect("replay #1");
            let label2 = session_registry::session_label(lane, 2);
            replay_log::append_in(base, "vp", &label2, &ev).expect("replay #2");
            let rp = pty_slot::replay_file_path_in(base, "vp", lane);
            std::fs::create_dir_all(rp.parent().unwrap()).unwrap();
            std::fs::write(&rp, b"scrollback").unwrap();
            let rp2 = pty_slot::replay_file_path_session_in(base, "vp", lane, 2);
            std::fs::write(&rp2, b"scrollback-2").unwrap();
            lane_id::load_or_create_in(base, "vp", lane);
        };
        seed("feat");
        seed("other");

        clear_lane_state_in(base, "vp", "feat");

        let reg = session_registry::load_in(base, "vp", "feat", "claude");
        assert_eq!(reg.sessions.len(), 1, "①registry が既定形 N=1 に戻る");
        assert_eq!(reg.sessions[0].conversation, None, "①会話 id も消える");
        assert_eq!(
            reg.sessions[0].settings, None,
            "②settings も消える（registry 同居）"
        );
        assert_eq!(
            session_registry::root_mode_in(base, "vp", "feat"),
            session_registry::SessionMode::Tui,
            "①Act も既定 (Tui) に戻る"
        );
        assert_eq!(agent_store::last_in(base, "vp", "feat"), None, "③agent");
        assert!(
            replay_log::load_in(base, "vp", "feat").is_empty(),
            "④replay_log #1"
        );
        assert!(
            replay_log::load_in(base, "vp", "feat#2").is_empty(),
            "④replay_log #2 (label 単位で消える)"
        );
        assert!(
            !pty_slot::replay_file_path_in(base, "vp", "feat").exists(),
            "⑤terminal_replay (root)"
        );
        assert!(
            !pty_slot::replay_file_path_session_in(base, "vp", "feat", 2).exists(),
            "⑤b terminal_replay (非 root session file も消える)"
        );
        assert!(
            !lane_id::id_file_in(base, "vp", "feat").exists(),
            "⑥lane_id"
        );

        assert_eq!(
            session_registry::root_mode_in(base, "vp", "other"),
            session_registry::SessionMode::Gui,
            "別 lane の Mode は残る"
        );
        assert_eq!(
            agent_store::last_in(base, "vp", "other").as_deref(),
            Some("codex")
        );
        assert!(
            !replay_log::load_in(base, "vp", "other").is_empty(),
            "別 lane の replay_log は残る"
        );
        assert!(pty_slot::replay_file_path_in(base, "vp", "other").exists());
        assert!(
            pty_slot::replay_file_path_session_in(base, "vp", "other", 2).exists(),
            "別 lane の session file は残る（誤爆しない）"
        );
        assert!(lane_id::id_file_in(base, "vp", "other").exists());

        clear_lane_state_in(base, "vp", "feat");
        clear_lane_state_in(base, "vp", "never-existed");
    }

    #[test]
    fn persist_lane_model_writes_initial_session_model_with_basename_key() {
        use crate::lane::session_registry;

        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let repo_root = tmp.path().join("parent").join("vp");
        let model_of = |lane: &str| {
            session_registry::load_in(base, "vp", lane, "claude").sessions[0]
                .settings
                .as_ref()
                .and_then(crate::conversation::EngineSettings::claude)
                .and_then(|c| c.model.clone())
        };

        persist_lane_model_in(base, &repo_root, "feat", None).expect("None は Ok");
        assert_eq!(model_of("feat"), None);

        persist_lane_model_in(base, &repo_root, "feat", Some("  ")).expect("空白は Ok");
        assert_eq!(model_of("feat"), None);

        persist_lane_model_in(base, &repo_root, "feat", Some("claude-fable-5-1")).expect("record");
        assert_eq!(
            model_of("feat").as_deref(),
            Some("claude-fable-5-1"),
            "repo spawn が読む repo=basename('vp') key の session 1 に書かれる"
        );

        let err =
            persist_lane_model_in(base, &repo_root, "feat", Some("opus; rm -rf /")).unwrap_err();
        assert!(err.contains("不正"), "injection 形は Err: {err}");
    }

    #[test]
    fn resolve_cli_lane_model_does_not_leak_non_claude_default_model() {
        assert_eq!(
            resolve_cli_lane_model(None, "agy", Some("gemini-3-pro")),
            None
        );
        assert_eq!(
            resolve_cli_lane_model(None, "claude", Some("opus")).as_deref(),
            Some("opus")
        );
        assert_eq!(
            resolve_cli_lane_model(Some("sonnet"), "agy", Some("gemini-3-pro")).as_deref(),
            Some("sonnet")
        );
    }

    fn test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lane-cmd-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git_init_with_commit(dir: &std::path::Path) {
        Cmd::new("git")
            .args(["init"])
            .current_dir(dir)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(dir)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(dir)
            .output()
            .unwrap();
        fs::write(dir.join("README.md"), "# test\n").unwrap();
        Cmd::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["commit", "-m", "initial commit"])
            .current_dir(dir)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["branch", "-M", "main"])
            .current_dir(dir)
            .output()
            .unwrap();
    }

    #[test]
    fn capture_dirty_diff_no_changes_returns_none() {
        let repo = test_dir("dirty-diff-clean");
        git_init_with_commit(&repo);

        let result = capture_dirty_diff(&repo).unwrap();
        assert!(result.is_none(), "clean repo should return None");

        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn capture_dirty_diff_tracked_change_returns_some() {
        let repo = test_dir("dirty-diff-tracked");
        git_init_with_commit(&repo);

        fs::write(repo.join("README.md"), "# modified\n").unwrap();

        let result = capture_dirty_diff(&repo).unwrap();
        assert!(result.is_some(), "tracked change should return Some diff");
        let diff = result.unwrap();
        assert!(
            diff.contains("README.md"),
            "diff should mention the changed file"
        );

        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn capture_dirty_diff_untracked_file_included() {
        let repo = test_dir("dirty-diff-untracked");
        git_init_with_commit(&repo);

        fs::write(repo.join("new_file.txt"), "hello world\n").unwrap();

        let result = capture_dirty_diff(&repo).unwrap();
        assert!(result.is_some(), "untracked file should produce Some diff");
        let diff = result.unwrap();
        assert!(
            diff.contains("new_file.txt"),
            "diff should include the untracked file"
        );

        let _ = fs::remove_dir_all(&repo);
    }

    fn setup_merged_sub_repos(base: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let bare = base.join("bare.git");
        fs::create_dir_all(&bare).unwrap();
        Cmd::new("git")
            .args(["init", "--bare", "--initial-branch=main"])
            .current_dir(&bare)
            .output()
            .unwrap();

        let main_repo = base.join("main_repo");
        Cmd::new("git")
            .args(["clone", bare.to_str().unwrap(), main_repo.to_str().unwrap()])
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(&main_repo)
            .output()
            .unwrap();

        fs::write(main_repo.join("README.md"), "# init\n").unwrap();
        Cmd::new("git")
            .args(["add", "."])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["commit", "-m", "initial"])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["branch", "-M", "main"])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["push", "-u", "origin", "main"])
            .current_dir(&main_repo)
            .output()
            .unwrap();

        let sub_repo = base.join("sub");
        Cmd::new("git")
            .args(["clone", bare.to_str().unwrap(), sub_repo.to_str().unwrap()])
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&sub_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(&sub_repo)
            .output()
            .unwrap();

        (main_repo, sub_repo)
    }

    #[test]
    fn is_branch_merged_returns_true_after_merge() {
        let base = test_dir("merged-true");
        let (main_repo, sub_repo) = setup_merged_sub_repos(&base);

        Cmd::new("git")
            .args(["checkout", "-b", "feature"])
            .current_dir(&sub_repo)
            .output()
            .unwrap();
        fs::write(sub_repo.join("feature.txt"), "feature work\n").unwrap();
        Cmd::new("git")
            .args(["add", "."])
            .current_dir(&sub_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["commit", "-m", "feature commit"])
            .current_dir(&sub_repo)
            .output()
            .unwrap();

        Cmd::new("git")
            .args(["push", "origin", "feature"])
            .current_dir(&sub_repo)
            .output()
            .unwrap();

        Cmd::new("git")
            .args(["fetch", "origin"])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["merge", "origin/feature", "--no-edit"])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        fs::write(main_repo.join("extra.txt"), "extra\n").unwrap();
        Cmd::new("git")
            .args(["add", "."])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["commit", "-m", "post-merge commit"])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["push", "origin", "main"])
            .current_dir(&main_repo)
            .output()
            .unwrap();

        Cmd::new("git")
            .args(["fetch", "origin"])
            .current_dir(&sub_repo)
            .output()
            .unwrap();

        assert!(
            is_branch_merged(&sub_repo, "main"),
            "merged feature branch should return true"
        );

        let _ = fs::remove_dir_all(&base);
    }

    fn setup_pl_fixture(slug: &str) -> (PathBuf, PathBuf) {
        let repo = test_dir(&format!("pl-{slug}"));
        let pl = repo.join(".vp").join("lanes");
        fs::create_dir_all(&pl).unwrap();
        (repo, pl)
    }

    #[test]
    fn find_sub_dir_returns_repo_local() {
        let (repo, pl) = setup_pl_fixture("found");
        let sub = pl.join("foo");
        fs::create_dir_all(&sub).unwrap();

        let resolved = find_sub_dir(&repo, "foo");
        assert_eq!(resolved.as_deref(), Some(sub.as_path()));

        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn find_sub_dir_returns_none_when_missing() {
        let (repo, _pl) = setup_pl_fixture("missing");
        let resolved = find_sub_dir(&repo, "absent");
        assert!(resolved.is_none());
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn resolve_lane_index_alphabetical_sort() {
        let (repo, pl) = setup_pl_fixture("resolve-alpha");
        fs::create_dir_all(pl.join("charlie").join(".git")).unwrap();
        fs::create_dir_all(pl.join("alpha").join(".git")).unwrap();
        fs::create_dir_all(pl.join("bravo").join(".git")).unwrap();

        assert_eq!(resolve_lane_index_by_sub_name(&repo, "alpha"), Some(1));
        assert_eq!(resolve_lane_index_by_sub_name(&repo, "bravo"), Some(2));
        assert_eq!(resolve_lane_index_by_sub_name(&repo, "charlie"), Some(3));

        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn resolve_lane_index_returns_none_for_missing_sub() {
        let (repo, pl) = setup_pl_fixture("resolve-missing");
        fs::create_dir_all(pl.join("foo").join(".git")).unwrap();

        assert_eq!(resolve_lane_index_by_sub_name(&repo, "bar"), None);
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn resolve_lane_index_returns_none_when_no_subs() {
        let (repo, _pl) = setup_pl_fixture("resolve-empty");
        assert_eq!(resolve_lane_index_by_sub_name(&repo, "any"), None);
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn list_subs_for_repo_lists_repo_local_only() {
        let (repo, pl) = setup_pl_fixture("list");
        fs::create_dir_all(pl.join("foo").join(".git")).unwrap();
        fs::create_dir_all(pl.join("bar").join(".git")).unwrap();

        let mut listed: Vec<String> = list_subs_for_repo(&repo)
            .into_iter()
            .map(|e| e.name)
            .collect();
        listed.sort();
        assert_eq!(listed, vec!["bar", "foo"]);

        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn list_subs_for_repo_returns_empty_when_dir_missing() {
        let repo = test_dir("list-no-pl");
        fs::create_dir_all(&repo).unwrap();
        let listed = list_subs_for_repo(&repo);
        assert!(listed.is_empty());
        let _ = fs::remove_dir_all(&repo);
    }

    #[cfg(unix)]
    #[test]
    fn remove_dir_all_on_symlink_preserves_target() {
        let base = test_dir("rmall-symlink");
        let target = base.join("target");
        fs::create_dir_all(&target).unwrap();
        let sentinel = target.join("SENTINEL");
        fs::write(&sentinel, b"alive").unwrap();
        let link = base.join("link");
        symlink(&target, &link).unwrap();

        let res = fs::remove_dir_all(&link);
        assert!(res.is_ok(), "remove_dir_all(symlink) は Ok: {res:?}");
        assert!(
            fs::symlink_metadata(&link).is_err(),
            "symlink 自体は unlink される"
        );
        assert!(target.is_dir(), "target dir は生存する");
        assert!(sentinel.exists(), "target 内の sentinel は破壊されない");

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn list_subs_for_repo_excludes_dep_symlink() {
        let (repo, pl) = setup_pl_fixture("list-dep");
        fs::create_dir_all(pl.join("feat").join(".git")).unwrap();
        let sibling = test_dir("list-dep-sibling");
        fs::create_dir_all(sibling.join(".git")).unwrap();
        symlink(&sibling, &pl.join("creoui")).unwrap();

        let listed: Vec<String> = list_subs_for_repo(&repo)
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(listed, vec!["feat"], "symlink (dep) は列挙されない");

        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&sibling);
    }

    #[cfg(unix)]
    #[test]
    fn find_sub_dir_returns_none_for_symlink() {
        let (repo, pl) = setup_pl_fixture("find-dep");
        let sibling = test_dir("find-dep-sibling");
        fs::create_dir_all(sibling.join(".git")).unwrap();
        symlink(&sibling, &pl.join("creoui")).unwrap();

        assert!(
            find_sub_dir(&repo, "creoui").is_none(),
            "dep symlink は sub として解決されない"
        );

        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&sibling);
    }

    #[cfg(unix)]
    #[test]
    fn remove_sub_workspace_refuses_symlink() {
        let (repo, pl) = setup_pl_fixture("rmws-dep");
        let sibling = test_dir("rmws-dep-sibling");
        fs::create_dir_all(sibling.join(".git")).unwrap();
        let sentinel = sibling.join("SENTINEL");
        fs::write(&sentinel, b"alive").unwrap();
        let link = pl.join("creoui");
        symlink(&sibling, &link).unwrap();

        let err = remove_sub_workspace(&repo, &link).unwrap_err();
        assert!(
            err.contains("dependency symlink"),
            "symlink は明示 Err で拒否: {err}"
        );
        assert!(fs::symlink_metadata(&link).is_ok(), "symlink 自体は残る");
        assert!(sentinel.exists(), "target 内の sentinel は無傷");

        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&sibling);
    }

    #[test]
    fn is_branch_merged_returns_false_when_head_equals_origin_main() {
        let base = test_dir("merged-false-fresh");
        let (_, sub_repo) = setup_merged_sub_repos(&base);

        assert!(
            !is_branch_merged(&sub_repo, "main"),
            "fresh sub (HEAD == origin/main) should return false"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn is_branch_squash_merged_detects_single_commit_squash() {
        let base = test_dir("squash-merged");
        let (main_repo, sub_repo) = setup_merged_sub_repos(&base);

        Cmd::new("git")
            .args(["checkout", "-b", "feat-squash"])
            .current_dir(&sub_repo)
            .output()
            .unwrap();
        fs::write(sub_repo.join("sq.txt"), "squash me\n").unwrap();
        Cmd::new("git")
            .args(["add", "."])
            .current_dir(&sub_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["commit", "-m", "squash target"])
            .current_dir(&sub_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["push", "origin", "feat-squash"])
            .current_dir(&sub_repo)
            .output()
            .unwrap();

        Cmd::new("git")
            .args(["fetch", "origin"])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["merge", "--squash", "origin/feat-squash"])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["commit", "-m", "squashed feat-squash (#1)"])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["push", "origin", "main"])
            .current_dir(&main_repo)
            .output()
            .unwrap();

        Cmd::new("git")
            .args(["fetch", "origin"])
            .current_dir(&sub_repo)
            .output()
            .unwrap();

        assert!(
            !is_branch_merged(&sub_repo, "main"),
            "squash merge は ancestry (is_branch_merged) では false"
        );
        assert!(
            is_branch_squash_merged(&sub_repo, "main"),
            "squash merge は is_branch_squash_merged で検出されるべき"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn head_contained_in_merged_commit_protects_new_work() {
        let base = test_dir("merged-oid-guard");
        let (_, sub_repo) = setup_merged_sub_repos(&base);

        fs::write(sub_repo.join("a.txt"), "a\n").unwrap();
        Cmd::new("git")
            .args(["add", "."])
            .current_dir(&sub_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["commit", "-m", "A (merged tip)"])
            .current_dir(&sub_repo)
            .output()
            .unwrap();
        let a = git_rev_parse(&sub_repo, "HEAD").unwrap();

        assert_eq!(
            head_contained_in_merged_commit(&sub_repo, &a),
            Some(true),
            "HEAD == merged tip は contained"
        );

        fs::write(sub_repo.join("b.txt"), "b\n").unwrap();
        Cmd::new("git")
            .args(["add", "."])
            .current_dir(&sub_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["commit", "-m", "B (new unmerged work)"])
            .current_dir(&sub_repo)
            .output()
            .unwrap();

        assert_eq!(
            head_contained_in_merged_commit(&sub_repo, &a),
            Some(false),
            "merged tip より進んだ HEAD は未 merge work あり → false (削除しない)"
        );

        assert_eq!(
            head_contained_in_merged_commit(&sub_repo, "0000000000000000000000000000000000000000"),
            None,
            "未知 oid は照合不能 → None"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn is_branch_merged_respects_non_main_default() {
        let base = test_dir("nightly-default");
        let (main_repo, sub_repo) = setup_merged_sub_repos(&base);

        Cmd::new("git")
            .args(["checkout", "-b", "nightly"])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["push", "-u", "origin", "nightly"])
            .current_dir(&main_repo)
            .output()
            .unwrap();

        Cmd::new("git")
            .args(["checkout", "-b", "feat-nl"])
            .current_dir(&sub_repo)
            .output()
            .unwrap();
        fs::write(sub_repo.join("nl.txt"), "night\n").unwrap();
        Cmd::new("git")
            .args(["add", "."])
            .current_dir(&sub_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["commit", "-m", "night work"])
            .current_dir(&sub_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["push", "origin", "feat-nl"])
            .current_dir(&sub_repo)
            .output()
            .unwrap();

        Cmd::new("git")
            .args(["fetch", "origin"])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["merge", "origin/feat-nl", "--no-edit"])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        fs::write(main_repo.join("nl-extra.txt"), "x\n").unwrap();
        Cmd::new("git")
            .args(["add", "."])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["commit", "-m", "post"])
            .current_dir(&main_repo)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["push", "origin", "nightly"])
            .current_dir(&main_repo)
            .output()
            .unwrap();

        Cmd::new("git")
            .args(["fetch", "origin"])
            .current_dir(&sub_repo)
            .output()
            .unwrap();

        assert!(
            is_branch_merged(&sub_repo, "nightly"),
            "nightly に merge 済 → default=nightly では true"
        );
        assert!(
            !is_branch_merged(&sub_repo, "main"),
            "main には未 merge → default=main では false (default branch を尊重)"
        );

        let _ = fs::remove_dir_all(&base);
    }

    fn setup_worktree_fixture(slug: &str) -> (PathBuf, PathBuf) {
        let base = test_dir(&format!("wt-{slug}"));
        fs::create_dir_all(&base).unwrap();
        let bare = base.join("bare.git");
        fs::create_dir_all(&bare).unwrap();
        Cmd::new("git")
            .args(["init", "--bare", "--initial-branch=main"])
            .current_dir(&bare)
            .output()
            .unwrap();
        let main = base.join("root");
        Cmd::new("git")
            .args(["clone", bare.to_str().unwrap(), main.to_str().unwrap()])
            .output()
            .unwrap();
        for (k, v) in [("user.email", "test@example.com"), ("user.name", "Test")] {
            Cmd::new("git")
                .args(["config", k, v])
                .current_dir(&main)
                .output()
                .unwrap();
        }
        fs::write(main.join("README.md"), "# init\n").unwrap();
        Cmd::new("git")
            .args(["add", "."])
            .current_dir(&main)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["commit", "-m", "initial"])
            .current_dir(&main)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["branch", "-M", "main"])
            .current_dir(&main)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["push", "-u", "origin", "main"])
            .current_dir(&main)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["remote", "set-head", "origin", "main"])
            .current_dir(&main)
            .output()
            .unwrap();
        (base, main)
    }

    #[test]
    fn resolve_default_branch_returns_main() {
        let (base, main) = setup_worktree_fixture("resolve-default");
        assert_eq!(resolve_default_branch(&main).as_deref(), Some("main"));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn setup_sub_worktree_initializes_submodules() {
        let (base, main) = setup_worktree_fixture("submodule");
        // submodule の upstream は file protocol。git 2.38+ は submodule の clone で file transport を
        // 既定で拒むので、add 側は `-c protocol.file.allow=always`、provisioning 側（本番の URL は
        // `../agent-chat.git` = https / ssh なので実装には付けない）は test process の env で許可する。
        let upstream = base.join("sub-upstream");
        fs::create_dir_all(&upstream).unwrap();
        git_init_with_commit(&upstream);
        let add = Cmd::new("git")
            .args([
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                upstream.to_str().unwrap(),
                "vendor/x",
            ])
            .current_dir(&main)
            .output()
            .unwrap();
        assert!(
            add.status.success(),
            "submodule add: {}",
            String::from_utf8_lossy(&add.stderr)
        );
        for args in [
            &["commit", "-m", "add submodule"][..],
            &["push", "origin", "main"][..],
        ] {
            let out = Cmd::new("git")
                .args(args)
                .current_dir(&main)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        // allowlist なので残すと以降の test の https / ssh を塞ぐ — guard で直列化 + 復元。
        let _protocol = crate::test_env::set_var("GIT_ALLOW_PROTOCOL", "file");
        let sub = setup_sub("subm", "wip/subm", &main, false, Isolation::Worktree, None).unwrap();
        assert!(
            sub.join("vendor").join("x").join("README.md").is_file(),
            "worktree 内の submodule が埋まっていること: {}",
            sub.display()
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn setup_sub_worktree_creates_shared_worktree() {
        let (base, main) = setup_worktree_fixture("create");
        let sub = setup_sub("feat", "mako/feat", &main, false, Isolation::Worktree, None).unwrap();
        assert!(
            sub.join(".git").is_file(),
            "worktree の .git は file であるべき"
        );
        assert_eq!(get_branch(&sub).as_deref(), Some("mako/feat"));
        let out = Cmd::new("git")
            .args(["worktree", "list"])
            .current_dir(&main)
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("mako/feat"),
            "worktree list に branch が出る"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn remove_sub_in_accepts_legacy_name() {
        let (base, main) = setup_worktree_fixture("remove-legacy-name");
        let legacy = main.join(".vp").join("lanes").join("Legacy_Name");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        let out = Cmd::new("git")
            .args([
                "worktree",
                "add",
                "-b",
                "mako/Legacy_Name",
                legacy.to_str().unwrap(),
            ])
            .current_dir(&main)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(legacy.exists());

        remove_sub_in(&main, "Legacy_Name").expect("旧名 lane も削除できる");
        assert!(!legacy.exists(), "dir が消える（残ると次の起動で復活する）");
        assert!(
            setup_sub(
                "Legacy_Name",
                "wip/x",
                &main,
                false,
                Isolation::Worktree,
                None
            )
            .is_err()
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn remove_sub_workspace_worktree_keeps_branch() {
        let (base, main) = setup_worktree_fixture("remove-keeps-branch");
        let sub = setup_sub("rm", "mako/rm", &main, false, Isolation::Worktree, None).unwrap();
        assert!(sub.exists());

        remove_sub_workspace(&main, &sub).unwrap();
        assert!(!sub.exists(), "worktree dir は削除される");

        let branches = Cmd::new("git")
            .args(["branch", "--list", "mako/rm"])
            .current_dir(&main)
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&branches.stdout).contains("mako/rm"),
            "branch は残る"
        );

        let wl = Cmd::new("git")
            .args(["worktree", "list"])
            .current_dir(&main)
            .output()
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&wl.stdout).contains("/.vp/lanes/rm"),
            "stale worktree 登録は prune 済"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn setup_sub_worktree_duplicate_branch_errors() {
        let (base, main) = setup_worktree_fixture("dup-branch");
        setup_sub("first", "mako/dup", &main, false, Isolation::Worktree, None).unwrap();
        let err = setup_sub(
            "second",
            "mako/dup",
            &main,
            false,
            Isolation::Worktree,
            None,
        )
        .unwrap_err();
        assert!(
            err.contains("既に存在") || err.contains("使用中") || err.contains("mako/dup"),
            "branch 衝突は分かりやすい error を返すべき: {err}"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn setup_sub_worktree_base_override_uses_local_branch() {
        let (base, main) = setup_worktree_fixture("base-override");
        Cmd::new("git")
            .args(["checkout", "-b", "mako/feature-base"])
            .current_dir(&main)
            .output()
            .unwrap();
        fs::write(main.join("feature.txt"), "土台 ADT\n").unwrap();
        Cmd::new("git")
            .args(["add", "."])
            .current_dir(&main)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["commit", "-m", "feature base"])
            .current_dir(&main)
            .output()
            .unwrap();
        Cmd::new("git")
            .args(["checkout", "main"])
            .current_dir(&main)
            .output()
            .unwrap();

        let sub = setup_sub(
            "wing",
            "mako/wing",
            &main,
            false,
            Isolation::Worktree,
            Some("mako/feature-base"),
        )
        .unwrap();
        assert!(
            sub.join("feature.txt").exists(),
            "wing は feature branch の内容 (未 merge 土台) から分岐すべき"
        );
        assert_eq!(get_branch(&sub).as_deref(), Some("mako/wing"));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_base_ref_priority_override_then_kdl() {
        let (base, main) = setup_worktree_fixture("base-priority");
        let cfg = config::SubConfig {
            base_ref: Some("kdl-base".to_string()),
            ..Default::default()
        };
        assert_eq!(resolve_base_ref(&main, &cfg, Some("cli-base")), "cli-base");
        assert_eq!(resolve_base_ref(&main, &cfg, Some("  ")), "kdl-base");
        assert_eq!(resolve_base_ref(&main, &cfg, None), "kdl-base");
        let no_kdl = config::SubConfig::default();
        assert_eq!(resolve_base_ref(&main, &no_kdl, None), "main");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn setup_sub_clone_with_base_errors() {
        let (base, main) = setup_worktree_fixture("clone-base");
        let err = setup_sub(
            "cl",
            "mako/cl",
            &main,
            false,
            Isolation::Clone,
            Some("main"),
        )
        .unwrap_err();
        assert!(
            err.contains("worktree"),
            "clone + base は worktree のみ対応の error を返すべき: {err}"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn failed_create_does_not_write_gitignore() {
        let tmp = test_dir("no-gitignore-on-failure");
        fs::create_dir_all(&tmp).unwrap();
        let res = setup_sub("x", "mako/x", &tmp, false, Isolation::Worktree, None);
        assert!(res.is_err(), "git repo でない dir では create は失敗する");
        assert!(
            !tmp.join(".gitignore").exists(),
            "失敗した create が .gitignore を書いた（action が検証より前に走っている）"
        );
        let _ = fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
#[path = "diff_tests.rs"]
mod diff_tests;

/// merge-base から作業ツリー全体を収集。rename は旧パスの危険境界を残すため無効。
pub fn collect_diff_stats(
    dir: &Path,
    base_ref: &str,
) -> Result<Vec<crate::flow::DiffFileStat>, String> {
    use crate::flow::DiffFileStat;
    let base = diff_git(dir, &["merge-base", "HEAD", base_ref])?;
    let base = std::str::from_utf8(&base)
        .map_err(|e| e.to_string())?
        .trim();
    let tracked = diff_git(
        dir,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--numstat",
            "-z",
            "--no-renames",
            "--ignore-submodules=none",
            base,
            "--",
        ],
    )?;
    let mut files = Vec::new();
    for record in tracked.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let record =
            std::str::from_utf8(record).map_err(|e| format!("diff path is not UTF-8: {e}"))?;
        let mut parts = record.splitn(3, '\t');
        let added = parts.next().ok_or("numstat: missing insertions")?;
        let removed = parts.next().ok_or("numstat: missing deletions")?;
        let path = parts.next().ok_or("numstat: missing path")?;
        let binary = added == "-" || removed == "-";
        files.push(DiffFileStat {
            path: path.into(),
            binary,
            insertions: if binary {
                0
            } else {
                added.parse::<usize>().map_err(|e| e.to_string())?
            },
            deletions: if binary {
                0
            } else {
                removed.parse::<usize>().map_err(|e| e.to_string())?
            },
        });
    }
    let untracked = diff_git(dir, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    for path in untracked.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        let path =
            std::str::from_utf8(path).map_err(|e| format!("untracked path is not UTF-8: {e}"))?;
        let (insertions, binary) =
            untracked_line_count(&dir.join(path)).map_err(|e| format!("{path}: {e}"))?;
        files.push(DiffFileStat {
            path: path.into(),
            insertions,
            deletions: 0,
            binary,
        });
    }
    Ok(files)
}

pub fn classify_worktree(dir: &Path) -> Result<Option<crate::flow::DiffClassification>, String> {
    let root = diff_git(dir, &["rev-parse", "--show-toplevel"])?;
    let root = PathBuf::from(
        std::str::from_utf8(&root)
            .map_err(|e| e.to_string())?
            .trim(),
    );
    let common = diff_git(
        &root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let common = PathBuf::from(
        std::str::from_utf8(&common)
            .map_err(|e| e.to_string())?
            .trim(),
    );
    let common_root = if common.file_name().is_some_and(|name| name == ".git") {
        common.parent().unwrap_or(&root)
    } else {
        &root
    };
    let cfg = config::load_config(common_root)?;
    let base = if let Some(base) = cfg.base_ref.filter(|b| !b.trim().is_empty()) {
        let remote = format!("origin/{base}");
        if diff_git(&root, &["rev-parse", "--verify", &remote]).is_ok() {
            remote
        } else {
            base
        }
    } else {
        let reference = diff_git(
            &root,
            &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
        )
        .map_err(|e| {
            format!(
                "分類の基準 ref がありません: base-ref または origin/HEAD を設定してください ({e})"
            )
        })?;
        std::str::from_utf8(&reference)
            .map_err(|e| e.to_string())?
            .trim()
            .to_string()
    };
    let files = collect_diff_stats(&root, &base)?;
    Ok(crate::flow::classify_diff(&files))
}

fn diff_git(dir: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let mut command = Command::new("git");
    command.current_dir(dir).args(args);
    for key in [
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_OBJECT_DIRECTORY",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_GRAFT_FILE",
        "GIT_INDEX_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_REPLACE_REF_BASE",
        "GIT_PREFIX",
        "GIT_SHALLOW_FILE",
        "GIT_COMMON_DIR",
    ] {
        command.env_remove(key);
    }
    let output = command.output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

fn untracked_line_count(path: &Path) -> std::io::Result<(usize, bool)> {
    use std::io::Read;
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Ok((1, false));
    }
    let mut file = fs::File::open(path)?;
    let mut buffer = [0; 8192];
    let mut lines = 0;
    let mut last = None;
    let mut binary = false;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        lines += buffer[..n].iter().filter(|b| **b == b'\n').count();
        binary |= buffer[..n].contains(&0);
        last = Some(buffer[n - 1]);
    }
    if last.is_some_and(|b| b != b'\n') {
        lines += 1;
    }
    Ok((if binary { 0 } else { lines }, binary))
}
