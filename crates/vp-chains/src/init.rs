//! `vp chain init` — 定番 Chains（check / test / ship:gate / sync / tidy）の雛形を repo に書き出す（design 98）。
//!
//! - data: [`ProjectFacts`] / [`Preset`] / [`PlannedChain`] / [`InitPlan`] / [`InitReport`]
//! - calculations: [`resolve_preset`] / [`plan_chains`] / [`render_luau`] / [`build_plan`] / [`manifest_additions`]
//!   （fs に触らない。同じ入力は同じ計画になる）
//! - actions: [`gather_facts`]（repo を読む）/ [`init_repo`]（計画を書き出す。`dry_run` なら何も書かない）

use std::collections::BTreeSet;
use std::path::Path;

use serde::Serialize;

/// repo ルートの事実（calculation の入力）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectFacts {
    pub has_cargo: bool,
    pub has_package_json: bool,
    /// `bun.lock` / `bun.lockb` があるか（無ければ npm）。
    pub uses_bun: bool,
    /// `package.json` の `scripts` のキー。
    pub package_scripts: BTreeSet<String>,
    /// `mise.toml` / `.mise.toml` の `[tasks.*]` と `.mise/tasks/**` の task 名。
    pub mise_tasks: BTreeSet<String>,
}

/// `--preset` の指定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    Auto,
    Rust,
    Node,
    Minimal,
}

impl std::str::FromStr for Preset {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "rust" => Ok(Self::Rust),
            "node" => Ok(Self::Node),
            "minimal" => Ok(Self::Minimal),
            other => Err(format!(
                "未対応の preset '{other}'（auto | rust | node | minimal）"
            )),
        }
    }
}

/// 自動検出を解いた後の構成。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolved {
    Rust,
    Node,
    Minimal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedPhase {
    pub id: String,
    pub label: String,
    pub cmd: Vec<String>,
    /// tidy の scan（`max_rounds = 1` と `reborn_exit = 75`）。
    pub reborn: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedChain {
    pub id: String,
    pub label: String,
    pub description: String,
    pub slot: String,
    pub phases: Vec<PlannedPhase>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Chain,
    Helper,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedFile {
    /// repo 相対 path。
    pub path: String,
    pub content: String,
    pub kind: FileKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitPlan {
    pub preset: Resolved,
    pub dir: String,
    pub files: Vec<PlannedFile>,
    /// 生成する chain の id（`files` の Chain と同じ順）。
    pub chain_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileAction {
    Created,
    Updated,
    /// 既存で `--force` が無いので触らない。
    SkippedExists,
    /// 既存と同じ中身。
    Unchanged,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileReport {
    pub path: String,
    pub kind: FileKind,
    pub action: FileAction,
}

#[derive(Debug, Clone, Serialize)]
pub struct ManifestReport {
    pub path: String,
    pub action: FileAction,
    /// 追記した（する）`chain` の path。
    pub added: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InitReport {
    pub dry_run: bool,
    pub preset: Resolved,
    pub dir: String,
    pub chains: Vec<String>,
    pub files: Vec<FileReport>,
    /// `.vp/chains` / `.vp/tasks` は自動で拾われるので `None`。
    pub manifest: Option<ManifestReport>,
}

#[derive(Debug, Clone)]
pub struct InitOptions {
    pub preset: Preset,
    pub dir: String,
    pub dry_run: bool,
    pub force: bool,
}

pub const DEFAULT_DIR: &str = "scripts/chains";

const TIDY_HELPER: &str = include_str!("../templates/tidy-steps.rb");
const TIDY_HELPER_NAME: &str = "tidy-steps.rb";

// ── calculations ─────────────────────────────────────────────────────────────────────────────

/// `--preset auto` を事実から解く。cargo > package.json > minimal。明示指定は検出に勝つ。
#[must_use]
pub fn resolve_preset(preset: Preset, facts: &ProjectFacts) -> Resolved {
    match preset {
        Preset::Rust => Resolved::Rust,
        Preset::Node => Resolved::Node,
        Preset::Minimal => Resolved::Minimal,
        Preset::Auto if facts.has_cargo => Resolved::Rust,
        Preset::Auto if facts.has_package_json => Resolved::Node,
        Preset::Auto => Resolved::Minimal,
    }
}

fn phase(id: &str, label: &str, cmd: &[&str]) -> PlannedPhase {
    PlannedPhase {
        id: id.to_string(),
        label: label.to_string(),
        cmd: cmd.iter().map(|s| (*s).to_string()).collect(),
        reborn: false,
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map_or_else(String::new, |f| f.to_uppercase().chain(c).collect())
}

/// check の phase 列。mise の `check` task があればそれ、無ければ構成ごとの既定。
fn check_phases(resolved: Resolved, facts: &ProjectFacts) -> Vec<PlannedPhase> {
    if facts.mise_tasks.contains("check") {
        return vec![phase("check", "Check", &["mise", "run", "check"])];
    }
    match resolved {
        Resolved::Rust => vec![
            phase("fmt", "Format", &["cargo", "fmt", "--all", "--", "--check"]),
            phase(
                "clippy",
                "Clippy",
                &[
                    "cargo",
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ],
            ),
        ],
        Resolved::Node => {
            let runner = if facts.uses_bun { "bun" } else { "npm" };
            ["typecheck", "lint"]
                .into_iter()
                .filter(|s| facts.package_scripts.contains(*s))
                .map(|s| phase(s, &capitalize(s), &[runner, "run", s]))
                .collect()
        }
        Resolved::Minimal => Vec::new(),
    }
}

fn test_phases(resolved: Resolved, facts: &ProjectFacts) -> Vec<PlannedPhase> {
    if facts.mise_tasks.contains("test") {
        return vec![phase("test", "Test", &["mise", "run", "test"])];
    }
    match resolved {
        Resolved::Rust => vec![phase("test", "Test", &["cargo", "test", "--workspace"])],
        Resolved::Node if facts.package_scripts.contains("test") => {
            let runner = if facts.uses_bun { "bun" } else { "npm" };
            vec![phase("test", "Test", &[runner, "run", "test"])]
        }
        Resolved::Node | Resolved::Minimal => Vec::new(),
    }
}

/// 構成から作れる定番 Chains（順序は固定: check / test / ship:gate / sync / tidy）。
#[must_use]
pub fn plan_chains(resolved: Resolved, facts: &ProjectFacts) -> Vec<PlannedChain> {
    let slot = match resolved {
        Resolved::Rust => "cargo-build",
        Resolved::Node => "node-build",
        Resolved::Minimal => "build",
    };
    let check = check_phases(resolved, facts);
    let test = test_phases(resolved, facts);
    let mut out = Vec::new();
    let mut push =
        |id: &str, label: &str, description: &str, slot: &str, phases: Vec<PlannedPhase>| {
            if !phases.is_empty() {
                out.push(PlannedChain {
                    id: id.to_string(),
                    label: label.to_string(),
                    description: description.to_string(),
                    slot: slot.to_string(),
                    phases,
                });
            }
        };
    push(
        "check",
        "Check",
        "静的検査（fmt / lint / typecheck）",
        slot,
        check.clone(),
    );
    push("test", "Test", "テスト一式", slot, test.clone());
    let mut gate = check;
    gate.extend(test);
    if !gate.is_empty() {
        gate.push(phase("classify", "Classify", &["vp", "flow", "classify"]));
    }
    push(
        "ship:gate",
        "Ship Gate",
        "出荷前の標準ゲート（check → test → flow classify）",
        slot,
        gate,
    );
    push(
        "sync",
        "Sync",
        "origin を fetch して worktree の一覧を見る（読むだけ）",
        "git-sync",
        vec![
            phase("fetch", "Fetch", &["git", "fetch", "origin", "--prune"]),
            phase("worktrees", "Worktrees", &["git", "worktree", "list"]),
        ],
    );
    // tidy の文字列 path は build_plan で dir を埋める（ここでは相対の目印）
    push(
        "tidy",
        "Repo Tidy",
        "vp tidy の dry-run で対象を確認し、Resume 承認後に --apply で回収する",
        "repo-tidy",
        vec![
            PlannedPhase {
                reborn: true,
                ..phase("scan", "Scan", &["ruby", TIDY_HELPER_NAME, "tidy-scan"])
            },
            phase("apply", "Apply", &["ruby", TIDY_HELPER_NAME, "tidy-apply"]),
        ],
    );
    out
}

fn luau_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// chain 1 本の `.luau`（`return { … }`）。
#[must_use]
pub fn render_luau(chain: &PlannedChain) -> String {
    let mut s = format!(
        "-- `vp chain init` が生成した雛形。自由に編集してよい（`--force` を付けない限り上書きしない）。\n\
         return {{\n  id = {},\n  label = {},\n  description = {},\n  slot = {},\n  phases = {{\n",
        luau_str(&chain.id),
        luau_str(&chain.label),
        luau_str(&chain.description),
        luau_str(&chain.slot),
    );
    for p in &chain.phases {
        let cmd: Vec<String> = p.cmd.iter().map(|a| luau_str(a)).collect();
        let reborn = if p.reborn {
            ", max_rounds = 1, reborn_exit = 75"
        } else {
            ""
        };
        s.push_str(&format!(
            "    {{ id = {}, label = {}, cmd = {{ {} }}{reborn} }},\n",
            luau_str(&p.id),
            luau_str(&p.label),
            cmd.join(", "),
        ));
    }
    s.push_str("  },\n}\n");
    s
}

fn chain_file_name(id: &str) -> String {
    format!("{}.luau", id.replace(':', "-"))
}

/// 出力先 dir の検査（repo 相対・`[A-Za-z0-9._/-]` のみ・ファイル名らしくない）。
fn normalize_dir(dir: &str) -> Result<String, String> {
    let d = dir.trim().trim_end_matches('/');
    vp_paths::manifest::validate_relative_path(d)
        .map_err(|r| format!("--dir '{dir}' は使えない（{r:?}）"))?;
    let ok_chars = d
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'/' | b'_' | b'-'));
    let lower = d.to_ascii_lowercase();
    let file_like = lower.ends_with(".luau") || lower.ends_with(".rb");
    // 空・`.` の部分は別名になり、`-` で始まる部分は helper の path が ruby の option に化ける
    let odd_segment = d
        .split('/')
        .any(|seg| seg.is_empty() || seg == "." || seg.starts_with('-'));
    // `.vp/` の中で規約に載っているのは chains / tasks だけ（design 96）
    let off_convention =
        (d == ".vp" || d.starts_with(".vp/")) && !crate::discover::LOCAL_CHAIN_DIRS.contains(&d);
    if !ok_chars || file_like || odd_segment || off_convention {
        return Err(format!(
            "--dir '{dir}' は repo 相対の directory（英数字と . / _ - のみ。`-` 始まり・`.` の部分・`.vp/chains` と `.vp/tasks` 以外の `.vp/` は不可）で指定する"
        ));
    }
    Ok(d.to_string())
}

/// 計画を作る。書き出す全 `.luau` を `compile_chain_spec` と `Topology::from_phases` で検証してから返す。
pub fn build_plan(preset: Preset, dir: &str, facts: &ProjectFacts) -> Result<InitPlan, String> {
    let dir = normalize_dir(dir)?;
    let resolved = resolve_preset(preset, facts);
    let chains = plan_chains(resolved, facts);
    let ctx = crate::spec::SpecCtx::current("init");
    let mut files = Vec::new();
    for chain in &chains {
        let mut chain = chain.clone();
        for p in &mut chain.phases {
            // helper は chain と同じ dir に置く（cmd は repo root 起点の path）
            for a in &mut p.cmd {
                if a == TIDY_HELPER_NAME {
                    *a = format!("{dir}/{TIDY_HELPER_NAME}");
                }
            }
        }
        let path = format!("{dir}/{}", chain_file_name(&chain.id));
        let content = render_luau(&chain);
        let spec = crate::spec::compile_chain_spec(
            &path,
            &content,
            &crate::spec::default_id_from_stem(&chain.id),
            &ctx,
        )
        .map_err(|e| format!("生成した {path} が compile を通らない（バグ）: {e}"))?;
        crate::topology::Topology::from_phases(spec.phases.iter().map(|p| p.links()))
            .map_err(|e| format!("生成した {path} が Topology を通らない（バグ）: {e:?}"))?;
        files.push(PlannedFile {
            path,
            content,
            kind: FileKind::Chain,
        });
    }
    let chain_ids = chains.iter().map(|c| c.id.clone()).collect();
    if chains.iter().any(|c| c.id == "tidy") {
        files.push(PlannedFile {
            path: format!("{dir}/{TIDY_HELPER_NAME}"),
            content: TIDY_HELPER.to_string(),
            kind: FileKind::Helper,
        });
    }
    Ok(InitPlan {
        preset: resolved,
        dir,
        files,
        chain_ids,
    })
}

fn rejected_chain(e: &vp_paths::manifest::ManifestError) -> bool {
    use vp_paths::manifest::ManifestError as E;
    matches!(
        e,
        E::InvalidPath { field: "chain", .. }
            | E::InvalidSpec { field: "chain", .. }
            | E::OutsideRepo { field: "chain", .. }
    )
}

/// 登録済みとの照合用に path を正規化する（`./a//b` と `a/b` を同じにする）。
fn norm_rel(p: &str) -> String {
    p.trim()
        .split(['/', '\\'])
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect::<Vec<_>>()
        .join("/")
}

/// `.vp.kdl` の末尾に足す文と、今回追記する `chain` path 一覧（未登録のものだけ）。
/// 全部登録済みなら `None`。既存の中身は 1 バイトも変えない。
pub fn manifest_additions(
    existing: &str,
    paths: &[String],
) -> Result<Option<(String, Vec<String>)>, String> {
    let manifest = vp_paths::manifest::parse_manifest(existing)
        .map_err(|e| format!(".vp.kdl を読めない: {e}"))?;
    // 不正な chain があると parse は chains を空にして Ok を返す。そのまま足すと登録が重複する
    if let Some(bad) = manifest.rejected.iter().find(|r| rejected_chain(r)) {
        return Err(format!(
            ".vp.kdl の chain を直してから実行してください（何も書いていない）: {bad}"
        ));
    }
    let registered: BTreeSet<String> = manifest.chains.iter().map(|c| norm_rel(c)).collect();
    let missing: Vec<String> = paths
        .iter()
        .filter(|p| !registered.contains(&norm_rel(p)))
        .cloned()
        .collect();
    if missing.is_empty() {
        return Ok(None);
    }
    let mut out = existing.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str("// `vp chain init` が登録（design 98）\n");
    for p in &missing {
        out.push_str(&format!("chain \"{p}\"\n"));
    }
    if out.len() as u64 > vp_paths::manifest::MAX_MANIFEST_BYTES {
        return Err(format!(
            ".vp.kdl が大きすぎる（上限 {} bytes）",
            vp_paths::manifest::MAX_MANIFEST_BYTES
        ));
    }
    Ok(Some((out, missing)))
}

// ── actions ──────────────────────────────────────────────────────────────────────────────────

/// `[tasks.x]` / `[tasks."a:b"]` の task 名を拾う（mise.toml の全文解析ではなく、見出し行だけ）。
fn mise_toml_tasks(text: &str) -> impl Iterator<Item = String> + '_ {
    text.lines().filter_map(|l| {
        let inner = l.trim().strip_prefix("[tasks.")?.strip_suffix(']')?;
        let name = inner.trim_matches('"');
        (!name.is_empty()).then(|| name.to_string())
    })
}

fn collect_mise_task_files(dir: &Path, prefix: &str, depth: usize, out: &mut BTreeSet<String>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let Some(name) = e.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let full = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}:{name}")
        };
        match e.file_type() {
            Ok(t) if t.is_file() => {
                out.insert(full);
            }
            Ok(t) if t.is_dir() && depth < 4 => {
                collect_mise_task_files(&e.path(), &full, depth + 1, out);
            }
            _ => {}
        }
    }
}

/// repo ルートのファイルから事実を集める。読めない・壊れているものは「無い」として扱う。
#[must_use]
pub fn gather_facts(root: &Path) -> ProjectFacts {
    let mut facts = ProjectFacts {
        has_cargo: root.join("Cargo.toml").is_file(),
        uses_bun: root.join("bun.lock").is_file() || root.join("bun.lockb").is_file(),
        ..ProjectFacts::default()
    };
    let pkg = root.join("package.json");
    if pkg.is_file() {
        facts.has_package_json = true;
        let scripts = std::fs::read_to_string(&pkg)
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v.get("scripts")?.as_object().cloned());
        if let Some(scripts) = scripts {
            facts.package_scripts = scripts.keys().cloned().collect();
        }
    }
    for f in ["mise.toml", ".mise.toml"] {
        if let Ok(text) = std::fs::read_to_string(root.join(f)) {
            facts.mise_tasks.extend(mise_toml_tasks(&text));
        }
    }
    collect_mise_task_files(&root.join(".mise/tasks"), "", 0, &mut facts.mise_tasks);
    facts
}

/// 既存の祖先が通常の directory（または repo 内の directory を指す symlink）であることを確かめる。
/// 壊れた symlink・repo 外を指す symlink・通常ファイルが途中にあれば書く前に拒否する。
fn ensure_inside(root: &Path, rel: &str) -> Result<(), String> {
    let canon_root = dunce::canonicalize(root).map_err(|e| e.to_string())?;
    let mut cur = root.to_path_buf();
    for seg in rel.split('/') {
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(format!("'{rel}' を確認できない: {e}")),
            Ok(_) => {
                let c = dunce::canonicalize(&cur).map_err(|e| {
                    format!("'{rel}' の途中に壊れた symlink または解決できない path がある: {e}")
                })?;
                if !c.starts_with(&canon_root) {
                    return Err(format!("'{rel}' が repo の外を指している（symlink）"));
                }
                if !c.is_dir() {
                    return Err(format!("'{rel}' の途中が directory ではない"));
                }
            }
        }
    }
    Ok(())
}

/// `<repo_root>/.vp.kdl` を安全に読む（存在しなければ `Ok(None)`）。
/// symlink・FIFO/device・[`vp_paths::manifest::MAX_MANIFEST_BYTES`] 超過は書く前に拒否する。
fn read_existing_manifest(root: &Path) -> Result<Option<String>, String> {
    let mpath = root.join(vp_paths::manifest::MANIFEST_FILE);
    let meta = match std::fs::symlink_metadata(&mpath) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!(".vp.kdl を確認できない: {e}")),
        Ok(m) => m,
    };
    if !meta.is_file() {
        return Err(".vp.kdl が通常のファイルではない（symlink 等は上書きしない）".to_string());
    }
    let file = std::fs::File::open(&mpath).map_err(|e| format!(".vp.kdl を読めない: {e}"))?;
    let mut content = String::new();
    std::io::Read::read_to_string(
        &mut std::io::Read::take(file, vp_paths::manifest::MAX_MANIFEST_BYTES + 1),
        &mut content,
    )
    .map_err(|e| format!(".vp.kdl を読めない: {e}"))?;
    if content.len() as u64 > vp_paths::manifest::MAX_MANIFEST_BYTES {
        return Err(format!(
            ".vp.kdl が大きすぎる（上限 {} bytes）",
            vp_paths::manifest::MAX_MANIFEST_BYTES
        ));
    }
    Ok(Some(content))
}

fn decide(root: &Path, f: &PlannedFile, force: bool) -> Result<FileAction, String> {
    let path = root.join(&f.path);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(FileAction::Created),
        Err(e) => Err(format!("{} を確認できない: {e}", f.path)),
        Ok(m) if m.is_file() => {
            let same = std::fs::read_to_string(&path).is_ok_and(|t| t == f.content);
            Ok(if same {
                FileAction::Unchanged
            } else if force {
                FileAction::Updated
            } else {
                FileAction::SkippedExists
            })
        }
        Ok(_) => Err(format!("{} は通常のファイルではない", f.path)),
    }
}

/// `.vp/chains` / `.vp/tasks` は discover が自動で拾う（`.vp.kdl` に書かない）。
fn is_auto_discovered(dir: &str) -> bool {
    crate::discover::LOCAL_CHAIN_DIRS.contains(&dir)
}

/// 計画を作って書き出す。`dry_run` なら何も書かず、同じ報告だけを返す。失敗は書く前に返す。
pub fn init_repo(root: &Path, opts: &InitOptions) -> Result<InitReport, String> {
    let facts = gather_facts(root);
    let plan = build_plan(opts.preset, &opts.dir, &facts)?;
    ensure_inside(root, &plan.dir)?;

    let mut files = Vec::new();
    for f in &plan.files {
        files.push((f, decide(root, f, opts.force)?));
    }

    // manifest: 計画した chain は（今回書いた・前から在った）どちらも登録対象
    let (manifest_report, manifest_new) = if is_auto_discovered(&plan.dir) {
        (None, None)
    } else {
        let existing = read_existing_manifest(root)?;
        let paths: Vec<String> = plan
            .files
            .iter()
            .filter(|f| f.kind == FileKind::Chain)
            .map(|f| f.path.clone())
            .collect();
        let additions = manifest_additions(existing.as_deref().unwrap_or(""), &paths)?;
        let (new_text, added, action) = match (additions, existing.is_some()) {
            (None, _) => (None, Vec::new(), FileAction::Unchanged),
            (Some((text, added)), false) => (Some(text), added, FileAction::Created),
            (Some((text, added)), true) => (Some(text), added, FileAction::Updated),
        };
        (
            Some(ManifestReport {
                path: vp_paths::manifest::MANIFEST_FILE.to_string(),
                action,
                added,
            }),
            new_text,
        )
    };

    if !opts.dry_run {
        // `.vp.kdl` の一時ファイルを先に確定させてから `.luau`/`.rb` を書く（一時ファイルの衝突や
        // 置かれた symlink による失敗で半端な書き出しを残さない）
        let staged_manifest = if let Some(text) = manifest_new {
            let tmp = root.join(format!(".vp.kdl.init-tmp-{}", std::process::id()));
            // create_new（O_EXCL）は symlink を辿らない。置かれた symlink 越しに repo の外へ書けない
            let wrote = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .and_then(|mut f| std::io::Write::write_all(&mut f, text.as_bytes()));
            if let Err(e) = wrote {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!(".vp.kdl: {e}"));
            }
            Some(tmp)
        } else {
            None
        };

        for (f, action) in &files {
            if matches!(action, FileAction::Created | FileAction::Updated) {
                let path = root.join(&f.path);
                if let Some(parent) = path.parent()
                    && let Err(e) = std::fs::create_dir_all(parent)
                {
                    if let Some(tmp) = &staged_manifest {
                        let _ = std::fs::remove_file(tmp);
                    }
                    return Err(format!("{}: {e}", f.path));
                }
                if let Err(e) = std::fs::write(&path, &f.content) {
                    if let Some(tmp) = &staged_manifest {
                        let _ = std::fs::remove_file(tmp);
                    }
                    return Err(format!("{}: {e}", f.path));
                }
            }
        }

        if let Some(tmp) = staged_manifest {
            let target = root.join(vp_paths::manifest::MANIFEST_FILE);
            if let Err(e) = std::fs::rename(&tmp, &target) {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!(".vp.kdl: {e}"));
            }
        }
    }

    Ok(InitReport {
        dry_run: opts.dry_run,
        preset: plan.preset,
        dir: plan.dir.clone(),
        chains: plan.chain_ids.clone(),
        files: files
            .iter()
            .map(|(f, action)| FileReport {
                path: f.path.clone(),
                kind: f.kind,
                action: *action,
            })
            .collect(),
        manifest: manifest_report,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{SpecCtx, compile_chain_spec, default_id_from_stem};
    use crate::topology::Topology;

    fn rust_facts() -> ProjectFacts {
        ProjectFacts {
            has_cargo: true,
            ..ProjectFacts::default()
        }
    }

    fn node_facts(scripts: &[&str], bun: bool) -> ProjectFacts {
        ProjectFacts {
            has_package_json: true,
            uses_bun: bun,
            package_scripts: scripts.iter().map(|s| (*s).to_string()).collect(),
            ..ProjectFacts::default()
        }
    }

    fn write(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }

    fn opts(dir: &str) -> InitOptions {
        InitOptions {
            preset: Preset::Auto,
            dir: dir.into(),
            dry_run: false,
            force: false,
        }
    }

    fn ids(plan: &InitPlan) -> Vec<&str> {
        plan.chain_ids.iter().map(String::as_str).collect()
    }

    // ── 検出 ──

    #[test]
    fn preset_parses_the_four_names_only() {
        for (raw, want) in [
            ("auto", Preset::Auto),
            ("Rust", Preset::Rust),
            (" node ", Preset::Node),
            ("minimal", Preset::Minimal),
        ] {
            assert_eq!(raw.parse::<Preset>().unwrap(), want);
        }
        assert!("python".parse::<Preset>().is_err());
    }

    #[test]
    fn auto_prefers_cargo_then_package_json_then_minimal() {
        let both = ProjectFacts {
            has_package_json: true,
            ..rust_facts()
        };
        assert_eq!(resolve_preset(Preset::Auto, &both), Resolved::Rust);
        assert_eq!(
            resolve_preset(Preset::Auto, &node_facts(&[], false)),
            Resolved::Node
        );
        assert_eq!(
            resolve_preset(Preset::Auto, &ProjectFacts::default()),
            Resolved::Minimal
        );
        // 明示指定は検出に勝つ
        assert_eq!(resolve_preset(Preset::Node, &rust_facts()), Resolved::Node);
        assert_eq!(
            resolve_preset(Preset::Minimal, &rust_facts()),
            Resolved::Minimal
        );
    }

    #[test]
    fn rust_preset_generates_the_standard_five_chains() {
        let plan = build_plan(Preset::Auto, DEFAULT_DIR, &rust_facts()).unwrap();
        assert_eq!(ids(&plan), ["check", "test", "ship:gate", "sync", "tidy"]);
        let check = plan_chains(Resolved::Rust, &rust_facts());
        let cmds: Vec<String> = check[0].phases.iter().map(|p| p.cmd.join(" ")).collect();
        assert_eq!(
            cmds,
            [
                "cargo fmt --all -- --check",
                "cargo clippy --workspace --all-targets -- -D warnings"
            ]
        );
        assert_eq!(check[0].slot, "cargo-build");
    }

    #[test]
    fn mise_check_and_test_tasks_win_over_raw_cargo() {
        let mut facts = rust_facts();
        facts.mise_tasks = ["check".into(), "test".into()].into();
        let chains = plan_chains(Resolved::Rust, &facts);
        assert_eq!(chains[0].phases.len(), 1);
        assert_eq!(chains[0].phases[0].cmd, ["mise", "run", "check"]);
        assert_eq!(chains[1].phases[0].cmd, ["mise", "run", "test"]);
    }

    #[test]
    fn node_preset_uses_only_scripts_that_exist_and_the_right_runner() {
        let bun = plan_chains(Resolved::Node, &node_facts(&["typecheck", "test"], true));
        let check = bun.iter().find(|c| c.id == "check").unwrap();
        assert_eq!(check.phases.len(), 1);
        assert_eq!(check.phases[0].cmd, ["bun", "run", "typecheck"]);
        let test = bun.iter().find(|c| c.id == "test").unwrap();
        assert_eq!(test.phases[0].cmd, ["bun", "run", "test"]);
        let npm = plan_chains(Resolved::Node, &node_facts(&["lint"], false));
        let check = npm.iter().find(|c| c.id == "check").unwrap();
        assert_eq!(check.phases[0].cmd, ["npm", "run", "lint"]);
        assert!(
            npm.iter().all(|c| c.id != "test"),
            "test script が無ければ test chain は作らない"
        );
    }

    #[test]
    fn minimal_and_scriptless_node_still_get_sync_and_tidy_only() {
        let plan = build_plan(Preset::Minimal, DEFAULT_DIR, &rust_facts()).unwrap();
        assert_eq!(ids(&plan), ["sync", "tidy"]);
        let plan = build_plan(Preset::Auto, DEFAULT_DIR, &node_facts(&[], true)).unwrap();
        assert_eq!(ids(&plan), ["sync", "tidy"]);
    }

    #[test]
    fn ship_gate_chains_check_then_test_then_classify() {
        let chains = plan_chains(Resolved::Rust, &rust_facts());
        let gate = chains.iter().find(|c| c.id == "ship:gate").unwrap();
        let phase_ids: Vec<&str> = gate.phases.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(phase_ids, ["fmt", "clippy", "test", "classify"]);
        assert_eq!(gate.phases.last().unwrap().cmd, ["vp", "flow", "classify"]);
    }

    #[test]
    fn tidy_scan_pauses_with_reborn_exit_75_and_helper_is_shipped() {
        let plan = build_plan(Preset::Auto, "scripts/chains", &rust_facts()).unwrap();
        let tidy = plan
            .files
            .iter()
            .find(|f| f.path == "scripts/chains/tidy.luau")
            .unwrap();
        assert!(tidy.content.contains("reborn_exit = 75"));
        assert!(tidy.content.contains("max_rounds = 1"));
        assert!(tidy.content.contains("scripts/chains/tidy-steps.rb"));
        let helper = plan
            .files
            .iter()
            .find(|f| f.kind == FileKind::Helper)
            .unwrap();
        assert_eq!(helper.path, "scripts/chains/tidy-steps.rb");
        assert!(helper.content.contains("REBORN_EXIT = 75"));
    }

    // ── 保証: 書き出す全 .luau は compile と Topology を通る ──

    #[test]
    fn every_generated_luau_compiles_and_builds_a_topology_for_all_presets() {
        let mut mise = rust_facts();
        mise.mise_tasks = ["check".into(), "test".into()].into();
        let cases = [
            (Preset::Auto, rust_facts()),
            (Preset::Auto, mise),
            (
                Preset::Auto,
                node_facts(&["typecheck", "lint", "test"], true),
            ),
            (Preset::Node, node_facts(&["test"], false)),
            (Preset::Minimal, ProjectFacts::default()),
        ];
        for (preset, facts) in cases {
            for dir in ["scripts/chains", ".vp/chains"] {
                let plan = build_plan(preset, dir, &facts).unwrap();
                let ctx = SpecCtx::current("demo");
                for f in plan.files.iter().filter(|f| f.kind == FileKind::Chain) {
                    let stem = Path::new(&f.path).file_stem().unwrap().to_str().unwrap();
                    let spec =
                        compile_chain_spec(&f.path, &f.content, &default_id_from_stem(stem), &ctx)
                            .unwrap_or_else(|e| panic!("{}: {e}\n{}", f.path, f.content));
                    Topology::from_phases(spec.phases.iter().map(|p| p.links()))
                        .unwrap_or_else(|e| panic!("{}: {e:?}", f.path));
                }
            }
        }
    }

    #[test]
    fn build_plan_is_deterministic() {
        let a = build_plan(Preset::Auto, DEFAULT_DIR, &rust_facts()).unwrap();
        let b = build_plan(Preset::Auto, DEFAULT_DIR, &rust_facts()).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn unsafe_dir_is_rejected() {
        for dir in [
            "",
            "/abs",
            "../out",
            "a/../../b",
            "scripts/chains/x.luau",
            "scripts/chains/X.LUAU",
            "scripts/chains/helper.RB",
            // ruby の option になりうる / 正規化で別名になる / `.vp/` の規約外
            "-r./x",
            "a/-r",
            ".vp/./chains",
            "a/./b",
            ".vp",
            ".vp/lanes/x",
            ".vp/chains/sub",
        ] {
            assert!(
                build_plan(Preset::Auto, dir, &rust_facts()).is_err(),
                "{dir}"
            );
        }
    }

    // ── .vp.kdl への追記 ──

    #[test]
    fn manifest_additions_append_only_unregistered_and_keep_everything_else() {
        let existing = "name \"Demo\"\nicon \"a.png\"\n// 手書きコメント\nchain \"scripts/chains/check.luau\"\n\ncreo {\n    atlas \"demo\"\n}\n";
        let paths = vec![
            "scripts/chains/check.luau".to_string(),
            "scripts/chains/test.luau".to_string(),
        ];
        let (out, added) = manifest_additions(existing, &paths).unwrap().unwrap();
        assert!(out.starts_with(existing), "既存の中身は 1 バイトも変えない");
        assert!(out.contains("chain \"scripts/chains/test.luau\""));
        assert_eq!(out.matches("scripts/chains/check.luau").count(), 1);
        assert_eq!(added, vec!["scripts/chains/test.luau".to_string()]);
        // 全部登録済みなら追記なし
        assert_eq!(manifest_additions(&out, &paths).unwrap(), None);
    }

    #[test]
    fn manifest_additions_treat_dot_slash_paths_as_already_registered() {
        let existing = "chain \"./scripts/chains/check.luau\"\n";
        let paths = vec![
            "scripts/chains/check.luau".to_string(),
            "scripts/chains/test.luau".to_string(),
        ];
        let (out, added) = manifest_additions(existing, &paths).unwrap().unwrap();
        assert_eq!(added, vec!["scripts/chains/test.luau".to_string()]);
        assert!(!out.contains("\nchain \"scripts/chains/check.luau\""));
        assert_eq!(
            manifest_additions(existing, &["scripts/chains/check.luau".to_string()]).unwrap(),
            None
        );
    }

    #[test]
    fn manifest_additions_refuse_a_manifest_with_a_rejected_chain_node() {
        // 不正な chain があると parse は chains を空にして Ok を返す。そのまま足すと重複登録になる
        let err =
            manifest_additions("chain 42\n", &["scripts/chains/check.luau".into()]).unwrap_err();
        assert!(err.contains("chain"), "{err}");
        assert!(manifest_additions("chain \"../x.luau\"\n", &["a.luau".into()]).is_err());
    }

    #[test]
    fn manifest_additions_handle_missing_trailing_newline_and_broken_kdl_and_size_limit() {
        let (out, added) =
            manifest_additions("name \"Demo\"", &["scripts/chains/sync.luau".into()])
                .unwrap()
                .unwrap();
        assert!(out.starts_with("name \"Demo\"\n"));
        assert_eq!(added, vec!["scripts/chains/sync.luau".to_string()]);
        assert!(manifest_additions("name \"unterminated", &["x.luau".into()]).is_err());

        let near_cap = format!(
            "// {}\n",
            "x".repeat(vp_paths::manifest::MAX_MANIFEST_BYTES as usize - 20)
        );
        assert!(
            manifest_additions(&near_cap, &["scripts/chains/sync.luau".into()]).is_err(),
            "追記後に MAX_MANIFEST_BYTES を超える場合は拒否する"
        );
    }

    // ── init_repo（tempdir の仮想 repo） ──

    #[test]
    fn dry_run_writes_nothing_but_reports_everything() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "Cargo.toml", "[workspace]\n");
        let mut o = opts(DEFAULT_DIR);
        o.dry_run = true;
        let report = init_repo(tmp.path(), &o).unwrap();
        assert!(report.dry_run);
        assert_eq!(
            report.chains,
            ["check", "test", "ship:gate", "sync", "tidy"]
        );
        assert!(report.files.iter().all(|f| f.action == FileAction::Created));
        assert_eq!(
            report.manifest.as_ref().unwrap().action,
            FileAction::Created
        );
        assert!(!tmp.path().join("scripts").exists());
        assert!(!tmp.path().join(".vp.kdl").exists());
    }

    #[test]
    fn dry_run_leaves_an_existing_manifest_byte_identical_and_no_tmp_file() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "Cargo.toml", "[workspace]\n");
        let before = "name \"Demo\"\n// 手書き\n";
        write(tmp.path(), ".vp.kdl", before);
        let mut o = opts(DEFAULT_DIR);
        o.dry_run = true;
        let report = init_repo(tmp.path(), &o).unwrap();
        assert_eq!(report.manifest.unwrap().action, FileAction::Updated);
        assert_eq!(
            std::fs::read_to_string(tmp.path().join(".vp.kdl")).unwrap(),
            before
        );
        let names: Vec<String> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().all(|n| !n.contains("init-tmp")), "{names:?}");
        assert!(!tmp.path().join("scripts").exists());
    }

    #[cfg(unix)]
    #[test]
    fn manifest_tmp_file_is_never_written_through_a_planted_symlink_and_aborts_cleanly() {
        let outside = tempfile::tempdir().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "Cargo.toml", "[workspace]\n");
        let target = outside.path().join("victim");
        let actual_tmp = tmp
            .path()
            .join(format!(".vp.kdl.init-tmp-{}", std::process::id()));
        std::os::unix::fs::symlink(&target, &actual_tmp).unwrap();
        assert!(
            init_repo(tmp.path(), &opts(DEFAULT_DIR)).is_err(),
            "実際の pid 付き一時ファイル名に置かれた symlink を O_EXCL で拒否する"
        );
        assert!(
            !target.exists(),
            "symlink 先（repo の外）に書いてはいけない"
        );
        assert!(
            !tmp.path().join("scripts").exists(),
            ".vp.kdl の一時ファイル確保に失敗したら .luau/.rb も書き出さない"
        );
        assert!(!tmp.path().join(".vp.kdl").exists());
    }

    #[cfg(unix)]
    #[test]
    fn manifest_itself_as_symlink_or_dangling_symlink_is_refused_before_any_write() {
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim.kdl");
        std::fs::write(&victim, "name \"Outside\"\n").unwrap();

        // 1. repo 外の実在ファイルを指す `.vp.kdl` symlink
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "Cargo.toml", "[workspace]\n");
        std::os::unix::fs::symlink(&victim, tmp.path().join(".vp.kdl")).unwrap();
        let mut dry = opts(DEFAULT_DIR);
        dry.dry_run = true;
        assert!(init_repo(tmp.path(), &dry).is_err());
        assert!(init_repo(tmp.path(), &opts(DEFAULT_DIR)).is_err());
        assert!(!tmp.path().join("scripts").exists());
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "name \"Outside\"\n"
        );

        // 2. 壊れた `.vp.kdl` symlink（dangling）を上書きしない
        let tmp2 = tempfile::tempdir().unwrap();
        write(tmp2.path(), "Cargo.toml", "[workspace]\n");
        std::os::unix::fs::symlink(
            outside.path().join("missing.kdl"),
            tmp2.path().join(".vp.kdl"),
        )
        .unwrap();
        assert!(init_repo(tmp2.path(), &dry).is_err());
        assert!(init_repo(tmp2.path(), &opts(DEFAULT_DIR)).is_err());
        assert!(
            std::fs::symlink_metadata(tmp2.path().join(".vp.kdl"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!tmp2.path().join("scripts").exists());
    }

    #[test]
    fn partial_dot_slash_registration_reports_only_truly_added_chains() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "Cargo.toml", "[workspace]\n");
        write(
            tmp.path(),
            ".vp.kdl",
            "name \"Demo\"\nchain \"./scripts/chains/check.luau\"\nchain \"scripts//chains/test.luau\"\n",
        );
        let report = init_repo(tmp.path(), &opts(DEFAULT_DIR)).unwrap();
        let m = report.manifest.unwrap();
        assert_eq!(m.action, FileAction::Updated);
        assert_eq!(
            m.added,
            vec![
                "scripts/chains/ship-gate.luau",
                "scripts/chains/sync.luau",
                "scripts/chains/tidy.luau",
            ]
        );
        let kdl = std::fs::read_to_string(tmp.path().join(".vp.kdl")).unwrap();
        assert_eq!(kdl.matches("check.luau").count(), 1);
        assert_eq!(kdl.matches("test.luau").count(), 1);
    }

    #[test]
    fn init_writes_files_and_registers_them_then_discovery_finds_no_broken() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "Cargo.toml", "[workspace]\n");
        write(
            tmp.path(),
            ".vp.kdl",
            "name \"Demo\"\ncreo {\n    atlas \"demo\"\n}\n",
        );
        let report = init_repo(tmp.path(), &opts(DEFAULT_DIR)).unwrap();
        assert!(tmp.path().join("scripts/chains/check.luau").is_file());
        assert!(tmp.path().join("scripts/chains/tidy-steps.rb").is_file());
        let kdl = std::fs::read_to_string(tmp.path().join(".vp.kdl")).unwrap();
        assert!(kdl.starts_with("name \"Demo\"\ncreo {\n    atlas \"demo\"\n}\n"));
        assert_eq!(kdl.matches("chain \"").count(), 5);
        assert_eq!(report.manifest.unwrap().action, FileAction::Updated);

        let entries = crate::discover_chains(tmp.path());
        assert_eq!(entries.len(), 5);
        assert!(
            entries
                .iter()
                .all(|e| matches!(e, crate::ChainLoadEntry::Ready { .. }))
        );
    }

    #[test]
    fn existing_luau_is_kept_without_force_and_replaced_with_force() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "Cargo.toml", "[workspace]\n");
        write(
            tmp.path(),
            "scripts/chains/check.luau",
            "-- 自分用\nreturn {}\n",
        );
        let report = init_repo(tmp.path(), &opts(DEFAULT_DIR)).unwrap();
        let check = report
            .files
            .iter()
            .find(|f| f.path.ends_with("check.luau"))
            .unwrap();
        assert_eq!(check.action, FileAction::SkippedExists);
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("scripts/chains/check.luau")).unwrap(),
            "-- 自分用\nreturn {}\n"
        );
        let mut o = opts(DEFAULT_DIR);
        o.force = true;
        let report = init_repo(tmp.path(), &o).unwrap();
        let check = report
            .files
            .iter()
            .find(|f| f.path.ends_with("check.luau"))
            .unwrap();
        assert_eq!(check.action, FileAction::Updated);
        assert!(
            std::fs::read_to_string(tmp.path().join("scripts/chains/check.luau"))
                .unwrap()
                .contains("id = \"check\"")
        );
        // 2 回目の同内容は Unchanged
        let report = init_repo(tmp.path(), &o).unwrap();
        assert!(
            report
                .files
                .iter()
                .all(|f| f.action == FileAction::Unchanged)
        );
        assert_eq!(report.manifest.unwrap().action, FileAction::Unchanged);
    }

    #[test]
    fn local_dir_needs_no_manifest_registration() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "Cargo.toml", "[workspace]\n");
        let report = init_repo(tmp.path(), &opts(".vp/chains")).unwrap();
        assert!(report.manifest.is_none());
        assert!(!tmp.path().join(".vp.kdl").exists());
        assert!(tmp.path().join(".vp/chains/tidy.luau").is_file());
        assert_eq!(crate::discover_chains(tmp.path()).len(), 5);
    }

    #[cfg(unix)]
    #[test]
    fn dir_through_a_symlink_or_dangling_symlink_or_regular_file_is_refused_in_dry_run_too() {
        let outside = tempfile::tempdir().unwrap();
        let mut dry = opts(DEFAULT_DIR);
        dry.dry_run = true;

        // 1. 実在する repo 外 dir への symlink
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "Cargo.toml", "[workspace]\n");
        std::os::unix::fs::symlink(outside.path(), tmp.path().join("scripts")).unwrap();
        let err = init_repo(tmp.path(), &dry).unwrap_err();
        assert!(err.contains("repo の外"), "{err}");
        let err = init_repo(tmp.path(), &opts(DEFAULT_DIR)).unwrap_err();
        assert!(err.contains("repo の外"), "{err}");
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
        assert!(!tmp.path().join(".vp.kdl").exists());

        // 2. 壊れた symlink（dangling）が祖先にある場合
        let tmp2 = tempfile::tempdir().unwrap();
        write(tmp2.path(), "Cargo.toml", "[workspace]\n");
        std::os::unix::fs::symlink(
            outside.path().join("nonexistent"),
            tmp2.path().join("scripts"),
        )
        .unwrap();
        assert!(init_repo(tmp2.path(), &dry).is_err());
        assert!(init_repo(tmp2.path(), &opts(DEFAULT_DIR)).is_err());
        assert!(!tmp2.path().join(".vp.kdl").exists());

        // 3. 祖先が通常ファイルの場合（dry-run でも Created に倒さずエラーにする）
        let tmp3 = tempfile::tempdir().unwrap();
        write(tmp3.path(), "Cargo.toml", "[workspace]\n");
        write(tmp3.path(), "scripts", "not a dir");
        assert!(init_repo(tmp3.path(), &dry).is_err());
        assert!(init_repo(tmp3.path(), &opts(DEFAULT_DIR)).is_err());
        assert!(!tmp3.path().join(".vp.kdl").exists());
    }

    #[cfg(unix)]
    #[test]
    fn generated_tidy_chain_and_helper_execute_reborn_pause_resume_apply_and_clean_skip() {
        use crate::detached::LaunchEnv;
        use crate::liveness::Liveness;
        use crate::resume_run;
        use crate::run::{ChainRun, ChainRunState, ChainStore, new_run};
        use crate::worker::{WorkerError, WorkerLauncher, run_worker_with};
        use std::os::unix::fs::PermissionsExt;
        use std::path::PathBuf;

        struct Alive;
        impl Liveness for Alive {
            fn pid_alive(&self, _pid: u32) -> Option<bool> {
                Some(true)
            }
            fn launchd_alive(&self, _label: &str) -> Option<bool> {
                Some(true)
            }
        }
        struct InlineLauncher;
        impl WorkerLauncher for InlineLauncher {
            fn spawn_process(
                &self,
                _store: &ChainStore,
                _run: &ChainRun,
            ) -> Result<u32, WorkerError> {
                Ok(std::process::id())
            }
            fn uses_launchd(&self) -> bool {
                false
            }
            fn worker_binary(&self) -> Option<PathBuf> {
                None
            }
            fn launch_env(&self) -> LaunchEnv {
                LaunchEnv::default()
            }
            fn bootstrap(&self, _plist: &Path) -> Result<(), WorkerError> {
                Ok(())
            }
            fn bootout(&self, _label: &str) {}
        }

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("demo-repo");
        std::fs::create_dir_all(&root).unwrap();
        write(&root, "Cargo.toml", "[workspace]\n");
        init_repo(&root, &opts(DEFAULT_DIR)).unwrap();

        let calls_log = tmp.path().join("calls.log");
        let mode_file = tmp.path().join("mode.txt");
        let fake_vp = tmp.path().join("fake-vp");
        let script = format!(
            "#!/bin/sh\necho \"vp:$*\" >> '{}'\nmode=\"$(cat '{}')\"\ncase \"$*\" in\n  *--apply*) echo applied ;;\n  *--json*)\n    if [ \"$mode\" = \"dirty\" ]; then\n      echo '{{\"apply\":false,\"repos\":[{{\"name\":\"demo-repo\",\"root\":\"/tmp/demo-repo\",\"vp_dir\":{{\"entries\":[{{\"name\":\"stale.log\",\"kind\":\"clutter\",\"files\":1,\"bytes\":12}}],\"evacuation\":null}},\"prunable_worktrees\":{{\"worktrees\":[],\"pruned\":false,\"error\":null}},\"lanes\":{{\"held\":null,\"lanes\":[],\"removed\":[],\"error\":null}},\"sweep\":{{\"status\":\"skipped\",\"reason\":\"skip\"}},\"hygiene\":{{\"status\":\"skipped\",\"reason\":\"skip\"}}}}],\"scratch\":{{\"root\":\"/tmp/s\",\"ttl_days\":7,\"expired_files\":0,\"expired_dirs\":0,\"expired_bytes\":0,\"applied\":false,\"errors\":[]}},\"warnings\":[]}}'\n    else\n      echo '{{\"apply\":false,\"repos\":[],\"scratch\":{{\"root\":\"/tmp/s\",\"ttl_days\":7,\"expired_files\":0,\"expired_dirs\":0,\"expired_bytes\":0,\"applied\":false,\"errors\":[]}},\"warnings\":[]}}'\n    fi ;;\nesac\n",
            calls_log.display(),
            mode_file.display(),
        );
        std::fs::write(&fake_vp, script).unwrap();
        std::fs::set_permissions(&fake_vp, std::fs::Permissions::from_mode(0o755)).unwrap();

        let entries = crate::discover_chains(&root);
        let mut tidy_spec = entries
            .into_iter()
            .find_map(|e| match e {
                crate::ChainLoadEntry::Ready { spec, .. } if spec.id == "tidy" => Some(spec),
                _ => None,
            })
            .unwrap();
        for p in &mut tidy_spec.phases {
            p.env
                .insert("VP_BIN".into(), fake_vp.to_string_lossy().into_owned());
        }

        let store = ChainStore::at(tmp.path().join("state"));

        // 1. 回収対象あり → Round 1 exit 75 で Reborn 一時停止 → Resume → apply
        std::fs::write(&mode_file, "dirty").unwrap();
        std::fs::write(&calls_log, "").unwrap();
        let dirty_run = new_run("0000000000001-initdirty".into(), &root, &tidy_spec, 1);
        store.save(&dirty_run).unwrap();
        let paused =
            run_worker_with(&store, &dirty_run.run_id, &Alive, &InlineLauncher, None).unwrap();
        assert!(matches!(paused.state, ChainRunState::Reborn { .. }));
        assert!(
            !std::fs::read_to_string(&calls_log)
                .unwrap()
                .contains("--apply")
        );

        resume_run(&store, &dirty_run.run_id, None, None, &InlineLauncher).unwrap();
        let done =
            run_worker_with(&store, &dirty_run.run_id, &Alive, &InlineLauncher, None).unwrap();
        assert_eq!(done.state, ChainRunState::Succeeded);
        assert!(
            std::fs::read_to_string(&calls_log)
                .unwrap()
                .contains("vp:tidy --repo demo-repo --apply")
        );

        // 2. 回収対象 0 件 → 止まらず Succeeded（--apply は呼ばない）
        std::fs::write(&mode_file, "clean").unwrap();
        std::fs::write(&calls_log, "").unwrap();
        let clean_run = new_run("0000000000002-initclean".into(), &root, &tidy_spec, 2);
        store.save(&clean_run).unwrap();
        let clean_done =
            run_worker_with(&store, &clean_run.run_id, &Alive, &InlineLauncher, None).unwrap();
        assert_eq!(clean_done.state, ChainRunState::Succeeded);
        assert!(
            !std::fs::read_to_string(&calls_log)
                .unwrap()
                .contains("--apply")
        );
    }

    #[test]
    fn dot_vp_tasks_is_also_auto_discovered_without_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "Cargo.toml", "[workspace]\n");
        let report = init_repo(tmp.path(), &opts(".vp/tasks")).unwrap();
        assert!(report.manifest.is_none());
        assert_eq!(crate::discover_chains(tmp.path()).len(), 5);
    }

    #[test]
    fn broken_manifest_aborts_before_any_write() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "Cargo.toml", "[workspace]\n");
        write(tmp.path(), ".vp.kdl", "name \"unterminated");
        assert!(init_repo(tmp.path(), &opts(DEFAULT_DIR)).is_err());
        assert!(!tmp.path().join("scripts").exists());
    }

    // ── 検出（fs） ──

    #[test]
    fn gather_facts_reads_cargo_package_json_bun_and_mise() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "Cargo.toml", "");
        write(
            tmp.path(),
            "package.json",
            r#"{"scripts":{"test":"x","lint":"y"}}"#,
        );
        write(tmp.path(), "bun.lock", "");
        write(
            tmp.path(),
            "mise.toml",
            "[tools]\nbun = \"1\"\n\n[tasks.check]\nrun = \"x\"\n\n[tasks.\"app:bundle\"]\nrun = \"y\"\n",
        );
        write(tmp.path(), ".mise/tasks/test", "#!/bin/sh\n");
        write(tmp.path(), ".mise/tasks/dev/gc", "#!/bin/sh\n");
        let f = gather_facts(tmp.path());
        assert!(f.has_cargo && f.has_package_json && f.uses_bun);
        assert_eq!(
            f.package_scripts
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["lint", "test"]
        );
        for t in ["check", "app:bundle", "test", "dev:gc"] {
            assert!(f.mise_tasks.contains(t), "{t}: {:?}", f.mise_tasks);
        }
    }

    #[test]
    fn gather_facts_tolerates_missing_or_broken_files() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "package.json", "{ broken");
        let f = gather_facts(tmp.path());
        assert!(f.has_package_json);
        assert!(f.package_scripts.is_empty());
        assert!(!f.has_cargo);
    }
}
