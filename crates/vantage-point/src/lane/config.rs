use club_kdl::KdlDeserialize;
use std::path::{Path, PathBuf};
use std::{fs, io};

const SUB_CONFIG_NEW: &str = ".vp/sub-files.kdl";

const SUB_CONFIG_LEGACY: &str = ".claude/sub-files.kdl";

// 旧ファイル名の設定も読めるよう fallback として残す。
const SUB_CONFIG_LEGACY_WING_VP: &str = ".vp/wing-files.kdl";
const SUB_CONFIG_LEGACY_WING_CLAUDE: &str = ".claude/wing-files.kdl";

const DEFAULT_SYMLINKS: &[&str] = &[".mcp.json", "CLAUDE.local.md", ".env"];

#[derive(Debug, KdlDeserialize)]
#[kdl(name = "symlink")]
struct SymlinkEntry {
    #[kdl(argument)]
    pub path: String,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(name = "copy")]
struct CopyEntry {
    #[kdl(argument)]
    pub path: String,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(name = "symlink-pattern")]
struct SymlinkPatternEntry {
    #[kdl(argument)]
    pub pattern: String,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(name = "post-setup")]
struct PostSetup {
    #[kdl(argument)]
    pub command: String,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(name = "base-ref")]
struct BaseRef {
    #[kdl(argument)]
    pub name: String,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(document)]
struct RawConfig {
    #[kdl(children, name = "symlink")]
    symlinks: Vec<SymlinkEntry>,

    #[kdl(children, name = "copy")]
    copies: Vec<CopyEntry>,

    #[kdl(children, name = "symlink-pattern")]
    symlink_patterns: Vec<SymlinkPatternEntry>,

    #[kdl(child)]
    post_setup: Option<PostSetup>,

    #[kdl(child, name = "base-ref")]
    base_ref: Option<BaseRef>,
}

#[derive(Debug, Default)]
pub struct SubConfig {
    pub symlinks: Vec<String>,
    pub copies: Vec<String>,
    pub symlink_patterns: Vec<String>,
    pub post_setup: Option<String>,
    pub base_ref: Option<String>,
    pub auto_default_symlinks: bool,
}

impl From<RawConfig> for SubConfig {
    fn from(raw: RawConfig) -> Self {
        Self {
            symlinks: raw.symlinks.into_iter().map(|e| e.path).collect(),
            copies: raw.copies.into_iter().map(|e| e.path).collect(),
            symlink_patterns: raw
                .symlink_patterns
                .into_iter()
                .map(|e| e.pattern)
                .collect(),
            post_setup: raw.post_setup.map(|e| e.command),
            base_ref: raw.base_ref.map(|e| e.name),
            auto_default_symlinks: false,
        }
    }
}

// show-toplevel は呼び出し元 worktree を返すため、共有の git-common-dir から repo の起点を解決する。
pub fn find_repo_root() -> io::Result<PathBuf> {
    find_repo_root_from(None)
}

fn find_repo_root_from(dir: Option<&Path>) -> io::Result<PathBuf> {
    let run = |args: &[&str]| -> io::Result<std::process::Output> {
        let mut cmd = std::process::Command::new("git");
        if let Some(d) = dir {
            cmd.arg("-C").arg(d);
        }
        cmd.args(args).output()
    };

    if let Ok(out) = run(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
        && out.status.success()
    {
        let common = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        if common.file_name().is_some_and(|n| n == ".git")
            && let Some(root) = common.parent()
        {
            return Ok(root.to_path_buf());
        }
    }

    let output = run(&["rev-parse", "--show-toplevel"])?;
    if !output.status.success() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "not a git repository",
        ));
    }
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(PathBuf::from(path))
}

fn find_sub_config(repo_root: &Path) -> Option<PathBuf> {
    let new_path = repo_root.join(SUB_CONFIG_NEW);
    if new_path.is_file() {
        return Some(new_path);
    }
    let legacy_path = repo_root.join(SUB_CONFIG_LEGACY);
    if legacy_path.is_file() {
        tracing::info!(
            "sub-files.kdl: legacy path detected ({}). Consider moving to {} for clarity.",
            legacy_path.display(),
            new_path.display()
        );
        return Some(legacy_path);
    }
    for legacy_wing in [SUB_CONFIG_LEGACY_WING_VP, SUB_CONFIG_LEGACY_WING_CLAUDE] {
        let p = repo_root.join(legacy_wing);
        if p.is_file() {
            tracing::info!(
                "{legacy_wing}: 旧 wing-files.kdl を検出。{} へ rename を推奨。",
                new_path.display()
            );
            return Some(p);
        }
    }
    None
}

fn default_symlinks(repo_root: &Path) -> Vec<String> {
    DEFAULT_SYMLINKS
        .iter()
        .filter(|name| repo_root.join(name).exists())
        .map(|s| s.to_string())
        .collect()
}

/// lane 設定を読む。
///
/// - `<repo_root>/.vp.kdl`（Git 管理の repo 共通マニフェスト、[`vp_paths::manifest`]）を土台にし、
///   local の `.vp/sub-files.kdl`（と旧 path の fallback）があれば重ねる
///   - スカラー（`base-ref` / `post-setup`）は local が `Some` なら local、無ければ `.vp.kdl`
///   - list（`symlink` / `copy` / `symlink-pattern`）は `.vp.kdl` → local の順に重複を除いて連結
/// - local `sub-files.kdl` が無く、`.vp.kdl` にも list が 1 件も無いときは zero-config の
///   default symlink（`.mcp.json` / `CLAUDE.local.md` / `.env`）を張る。local `sub-files.kdl` が
///   ある時は従来どおり default を merge しない（明示宣言 = 上書き）
/// - `.vp.kdl` が読めない・壊れている時は warn を出して無視する（lane 作成を止めない）。
///   local `sub-files.kdl` の解析失敗は従来どおり `Err`
pub fn load_config(repo_root: &Path) -> Result<SubConfig, String> {
    let manifest = vp_paths::manifest::load_manifest_lenient(repo_root).map(manifest_to_sub_config);
    let local = match find_sub_config(repo_root) {
        Some(config_path) => {
            let content = fs::read_to_string(&config_path).map_err(|e| e.to_string())?;
            let raw: RawConfig = club_kdl::from_str(&content).map_err(|e| e.to_string())?;
            Some(SubConfig::from(raw))
        }
        None => None,
    };
    Ok(merge_configs(manifest, local, || {
        default_symlinks(repo_root)
    }))
}

/// `.vp.kdl` の `additional-directory` を、実在する directory の絶対 path にする。
///
/// 相対 path は `repo_root`（worktree lane ではなく本体の checkout）が起点。無い path と directory でない
/// path は warn を出して落とす — agy はどちらもエラーにせず受け取り、存在しない作業 root を prompt に載せる。
pub fn additional_directories(repo_root: &Path) -> Vec<PathBuf> {
    let Some(manifest) = vp_paths::manifest::load_manifest_lenient(repo_root) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = Vec::new();
    for raw in manifest.additional_directories {
        let path = match raw.strip_prefix("~/") {
            Some(rest) => match dirs::home_dir() {
                Some(home) => home.join(rest),
                None => continue,
            },
            None => repo_root.join(&raw),
        };
        // `..` を畳んだ形にそろえる（Windows の `\\\\?\\` 付きにしないため、共通の正規化を通す）。
        let path = PathBuf::from(crate::config::Config::normalize_path(&path));
        if !path.is_dir() {
            tracing::warn!(".vp.kdl: additional-directory \"{raw}\" を無視: directory がない");
        } else if !found.contains(&path) {
            found.push(path);
        }
    }
    found
}

/// `.vp.kdl` の worktree 設定を `SubConfig` にする。`.vp.kdl` は clone した他人の repo から来るので、
/// repo の外を指す `symlink` / `copy` / `symlink-pattern`（絶対 path・`..`）はここで落とす。
fn manifest_to_sub_config(m: vp_paths::manifest::RepoManifest) -> SubConfig {
    fn keep_inside(kind: &str, entries: Vec<String>) -> Vec<String> {
        entries
            .into_iter()
            .filter(|p| match vp_paths::manifest::validate_relative_path(p) {
                Ok(()) => true,
                Err(reason) => {
                    tracing::warn!(".vp.kdl: {kind} \"{p}\" を無視: {reason}");
                    false
                }
            })
            .collect()
    }
    SubConfig {
        symlinks: keep_inside("symlink", m.symlinks),
        copies: keep_inside("copy", m.copies),
        symlink_patterns: keep_inside("symlink-pattern", m.symlink_patterns),
        post_setup: m.post_setup,
        // `git fetch origin <base>` に渡るので、`-` で始まる値（`--upload-pack=…` 等の option 注入）は落とす
        base_ref: m.base_ref.filter(|b| {
            let ok = !b.trim_start().starts_with('-');
            if !ok {
                tracing::warn!(".vp.kdl: base-ref \"{b}\" を無視: `-` で始まる ref は受け付けない");
            }
            ok
        }),
        auto_default_symlinks: false,
    }
}

fn concat_dedup(base: Vec<String>, over: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(base.len() + over.len());
    for item in base.into_iter().chain(over) {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

/// `.vp.kdl` 由来と local `sub-files.kdl` 由来を重ねる（calculation。default は遅延評価で受ける）。
fn merge_configs(
    manifest: Option<SubConfig>,
    local: Option<SubConfig>,
    defaults: impl FnOnce() -> Vec<String>,
) -> SubConfig {
    let has_local = local.is_some();
    let m = manifest.unwrap_or_default();
    let l = local.unwrap_or_default();
    let mut merged = SubConfig {
        symlinks: concat_dedup(m.symlinks, l.symlinks),
        copies: concat_dedup(m.copies, l.copies),
        symlink_patterns: concat_dedup(m.symlink_patterns, l.symlink_patterns),
        post_setup: l.post_setup.or(m.post_setup),
        base_ref: l.base_ref.or(m.base_ref),
        auto_default_symlinks: false,
    };
    let declares_lists = !merged.symlinks.is_empty()
        || !merged.copies.is_empty()
        || !merged.symlink_patterns.is_empty();
    if !has_local && !declares_lists {
        merged.symlinks = defaults();
        merged.auto_default_symlinks = !merged.symlinks.is_empty();
        if merged.auto_default_symlinks {
            tracing::debug!(
                "zero-config sub: resolved {} default symlink(s): {}",
                merged.symlinks.len(),
                merged.symlinks.join(", ")
            );
        }
    }
    merged
}

pub fn repo_lanes_dir(repo_root: &Path) -> PathBuf {
    repo_root.join(".vp").join("lanes")
}

pub fn ensure_vp_gitignored(repo_root: &Path) -> Result<(), String> {
    let gi_path = repo_root.join(".gitignore");

    let existing = match fs::read_to_string(&gi_path) {
        Ok(s) => s,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!(".gitignore 読み込み失敗: {e}")),
    };

    let already_ignored = existing
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .any(|l| matches!(l, ".vp" | ".vp/" | "/.vp" | "/.vp/"));
    if already_ignored {
        return Ok(());
    }

    let mut new_content = existing;
    if !new_content.is_empty() && !new_content.ends_with('\n') {
        new_content.push('\n');
    }
    if !new_content.is_empty() {
        new_content.push('\n');
    }
    new_content.push_str("# Vantage Point lane workspaces (repo-local lane refactor)\n");
    new_content.push_str(".vp/\n");

    fs::write(&gi_path, new_content).map_err(|e| format!(".gitignore 書込失敗: {e}"))
}

pub fn default_branch_for(name: &str) -> String {
    format!("wip/{name}")
}

// 作成用の制限を削除にも適用すると、旧規約の大文字や underscore を持つ lane が消せなくなる。
pub fn validate_sub_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("sub name cannot be empty".into());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(format!(
            "invalid sub name: '{name}'. Only [a-z0-9-] are allowed (lane 名 = branch-step の slug。大文字と `_` は不可)."
        ));
    }
    if name.starts_with('-') {
        return Err(format!(
            "invalid sub name: '{name}'. Must start with an alphanumeric character."
        ));
    }
    reject_reserved_sub_name(name)
}

pub fn validate_existing_sub_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("sub name cannot be empty".into());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "invalid sub name: '{name}'. Only [a-zA-Z0-9_-] are allowed."
        ));
    }
    if name.starts_with('-') || name.starts_with('_') {
        return Err(format!(
            "invalid sub name: '{name}'. Must start with an alphanumeric character."
        ));
    }
    reject_reserved_sub_name(name)
}

fn reject_reserved_sub_name(name: &str) -> Result<(), String> {
    // 旧予約名で sub を作ると、移行前の state と衝突して会話が取り残される。
    if name == vp_paths::ROOT_LANE_NAME || vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&name) {
        return Err(format!(
            "invalid sub name: '{name}' is reserved for the origin lane (repo ごとに自動生成されるため create 不可). Pick another name."
        ));
    }
    Ok(())
}

pub fn repo_name() -> Option<String> {
    find_repo_root()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
}

pub fn get_remote_url() -> io::Result<String> {
    let output = std::process::Command::new("git")
        .args(["remote", "get-url", "origin"])
        .output()?;

    if !output.status.success() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no origin remote"));
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn additional_directories_resolve_from_the_repo_root_and_skip_missing_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, other) = (tmp.path().join("repo"), tmp.path().join("other"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        assert!(additional_directories(&repo).is_empty(), "manifest 無し");
        std::fs::write(
            repo.join(".vp.kdl"),
            "additional-directory \"../other\"\n\
             additional-directory \"../missing\"\n\
             additional-directory \"../repo/../other\"\n\
             additional-directory \".vp.kdl\"\n",
        )
        .unwrap();
        assert_eq!(
            additional_directories(&repo),
            [PathBuf::from(crate::config::Config::normalize_path(&other))],
            "重複・無い path・file は落とす"
        );
    }

    #[test]
    fn valid_sub_names() {
        assert!(validate_sub_name("issue-42").is_ok());
        assert!(validate_sub_name("my-repo-fix-123").is_ok());
        assert!(validate_sub_name("a").is_ok());
    }

    #[test]
    fn name_is_a_branch_step_slug() {
        assert!(validate_sub_name("Foo_bar").is_err());
        assert!(validate_sub_name("feature_login").is_err());
        assert!(validate_sub_name("Feat").is_err());
        assert!(validate_sub_name("feat-api").is_ok());
    }

    #[test]
    fn existing_lane_names_keep_the_old_allowlist() {
        assert!(validate_existing_sub_name("Legacy_Name").is_ok());
        assert!(validate_existing_sub_name("feature_login").is_ok());
        assert!(validate_existing_sub_name("feat-api").is_ok());
        assert!(validate_existing_sub_name("").is_err());
        assert!(validate_existing_sub_name("foo/bar").is_err());
        assert!(validate_existing_sub_name("_leading").is_err());
        assert!(validate_existing_sub_name("root").is_err());
    }

    #[test]
    fn default_branch_is_wip_slug() {
        assert_eq!(default_branch_for("feat-api"), "wip/feat-api");
    }

    #[test]
    fn empty_name_rejected() {
        assert!(validate_sub_name("").is_err());
    }

    #[test]
    fn special_chars_rejected() {
        assert!(validate_sub_name("../etc/passwd").is_err());
        assert!(validate_sub_name("foo/bar").is_err());
        assert!(validate_sub_name("foo\\bar").is_err());
        assert!(validate_sub_name(".hidden").is_err());
        assert!(validate_sub_name("$(rm -rf)").is_err());
        assert!(validate_sub_name("foo;bar").is_err());
        assert!(validate_sub_name("foo bar").is_err());
    }

    #[test]
    fn leading_separator_rejected() {
        assert!(validate_sub_name("-leading").is_err());
        assert!(validate_sub_name("_leading").is_err());
    }

    #[test]
    fn main_name_rejected() {
        for reserved in ["lead", "main", "root", "conductor"] {
            assert!(validate_sub_name(reserved).is_err(), "{reserved} は予約名");
        }
        assert!(validate_sub_name("leader").is_ok());
        assert!(validate_sub_name("my-root").is_ok());
        assert!(validate_sub_name("root-fix").is_ok());
    }

    #[test]
    fn find_repo_root_from_linked_worktree_returns_main_root() {
        use std::process::Command;
        let base = test_dir("worktree-root");
        fs::create_dir_all(&base).unwrap();
        let main = base.join("main");
        let main_s = main.to_str().unwrap();

        Command::new("git")
            .args(["init", "--initial-branch=main", main_s])
            .output()
            .unwrap();
        for (k, v) in [("user.email", "t@e.com"), ("user.name", "T")] {
            Command::new("git")
                .args(["-C", main_s, "config", k, v])
                .output()
                .unwrap();
        }
        fs::write(main.join("README.md"), "# x\n").unwrap();
        Command::new("git")
            .args(["-C", main_s, "add", "."])
            .output()
            .unwrap();
        Command::new("git")
            .args(["-C", main_s, "commit", "-m", "init"])
            .output()
            .unwrap();

        let linked = base.join("linked");
        Command::new("git")
            .args([
                "-C",
                main_s,
                "worktree",
                "add",
                "-b",
                "wt",
                linked.to_str().unwrap(),
            ])
            .output()
            .unwrap();

        let from_linked = find_repo_root_from(Some(&linked)).unwrap();
        assert_eq!(
            dunce::canonicalize(&from_linked).unwrap(),
            dunce::canonicalize(&main).unwrap(),
            "linked worktree からは main worktree root を返すべき"
        );
        let from_main = find_repo_root_from(Some(&main)).unwrap();
        assert_eq!(
            dunce::canonicalize(&from_main).unwrap(),
            dunce::canonicalize(&main).unwrap()
        );

        let _ = fs::remove_dir_all(&base);
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lane-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn load_config_returns_empty_when_no_config_and_no_defaults() {
        let tmp = test_dir("no-config-no-defaults");
        let _ = fs::create_dir_all(&tmp);
        let cfg = load_config(&tmp).expect("zero-config sub は Ok を返す");
        assert!(cfg.symlinks.is_empty());
        assert!(cfg.copies.is_empty());
        assert!(cfg.symlink_patterns.is_empty());
        assert!(cfg.post_setup.is_none());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn load_config_zero_config_auto_symlinks_defaults() {
        let tmp = test_dir("zero-config-defaults");
        let _ = fs::create_dir_all(&tmp);
        fs::write(tmp.join(".mcp.json"), "{}").unwrap();
        fs::write(tmp.join(".env"), "KEY=value").unwrap();

        let cfg = load_config(&tmp).unwrap();
        assert!(cfg.symlinks.contains(&".mcp.json".to_string()));
        assert!(cfg.symlinks.contains(&".env".to_string()));
        assert!(
            !cfg.symlinks.contains(&"CLAUDE.local.md".to_string()),
            "不在 file は skip"
        );
        assert_eq!(cfg.symlinks.len(), 2);
        assert!(cfg.auto_default_symlinks);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn load_config_prefers_vp_path_over_claude() {
        let tmp = test_dir("vp-vs-claude");
        let _ = fs::create_dir_all(tmp.join(".vp"));
        let _ = fs::create_dir_all(tmp.join(".claude"));
        fs::write(tmp.join(".vp/sub-files.kdl"), r#"symlink ".new""#).unwrap();
        fs::write(tmp.join(".claude/sub-files.kdl"), r#"symlink ".legacy""#).unwrap();

        let cfg = load_config(&tmp).unwrap();
        assert_eq!(cfg.symlinks, vec![".new"], ".vp 配下が優先される");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn load_config_falls_back_to_legacy_claude_path() {
        let tmp = test_dir("legacy-only");
        let _ = fs::create_dir_all(tmp.join(".claude"));
        fs::write(tmp.join(".claude/sub-files.kdl"), r#"symlink ".env""#).unwrap();

        let cfg = load_config(&tmp).unwrap();
        assert_eq!(cfg.symlinks, vec![".env"]);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn load_config_falls_back_to_legacy_wing_files() {
        let tmp = test_dir("legacy-wing-files");
        let _ = fs::create_dir_all(tmp.join(".vp"));
        fs::write(tmp.join(".vp/wing-files.kdl"), r#"symlink ".env""#).unwrap();

        let cfg = load_config(&tmp).unwrap();
        assert_eq!(
            cfg.symlinks,
            vec![".env"],
            ".vp/wing-files.kdl が legacy fallback として受理される"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn load_config_vp_path_explicit_does_not_merge_defaults() {
        let tmp = test_dir("explicit-no-merge");
        let _ = fs::create_dir_all(tmp.join(".vp"));
        fs::write(tmp.join(".mcp.json"), "{}").unwrap();
        fs::write(tmp.join(".vp/sub-files.kdl"), r#"symlink "custom.toml""#).unwrap();

        let cfg = load_config(&tmp).unwrap();
        assert_eq!(cfg.symlinks, vec!["custom.toml"]);
        assert!(
            !cfg.symlinks.contains(&".mcp.json".to_string()),
            "default は明示宣言と merge しない"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn default_symlinks_filters_nonexistent() {
        let tmp = test_dir("default-filter");
        let _ = fs::create_dir_all(&tmp);
        fs::write(tmp.join(".env"), "X=1").unwrap();

        let result = default_symlinks(&tmp);
        assert_eq!(result, vec![".env"]);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn load_config_symlinks_and_copies() {
        let tmp = test_dir("symlinks-copies");
        let _ = fs::create_dir_all(tmp.join(".claude"));
        fs::write(
            tmp.join(".claude/sub-files.kdl"),
            r#"symlink ".env"
symlink ".mcp.json"
copy "config/dev.toml"
symlink-pattern "**/*.local.*"
"#,
        )
        .unwrap();

        let cfg = load_config(&tmp).unwrap();
        assert_eq!(cfg.symlinks, vec![".env", ".mcp.json"]);
        assert_eq!(cfg.copies, vec!["config/dev.toml"]);
        assert_eq!(cfg.symlink_patterns, vec!["**/*.local.*"]);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn load_config_post_setup() {
        let tmp = test_dir("post-setup");
        let _ = fs::create_dir_all(tmp.join(".claude"));
        fs::write(
            tmp.join(".claude/sub-files.kdl"),
            "post-setup \"bun install\"\n",
        )
        .unwrap();

        let cfg = load_config(&tmp).unwrap();
        assert_eq!(cfg.post_setup.as_deref(), Some("bun install"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn load_config_base_ref_between_comments() {
        let tmp = test_dir("base-ref");
        let _ = fs::create_dir_all(tmp.join(".vp"));
        fs::write(
            tmp.join(".vp/sub-files.kdl"),
            "// lane 設定（local only）。\n//\n// base-ref: worktree を切る起点。\nbase-ref \"nightly\"\n\n// ⚠️ 末尾のコメント\n",
        )
        .unwrap();

        let cfg = load_config(&tmp).unwrap();
        assert_eq!(cfg.base_ref.as_deref(), Some("nightly"));
        assert!(
            cfg.symlinks.is_empty(),
            "宣言した file は default を merge しない"
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn load_config_empty_kdl() {
        let tmp = test_dir("empty-kdl");
        let _ = fs::create_dir_all(tmp.join(".claude"));
        fs::write(tmp.join(".claude/sub-files.kdl"), "").unwrap();

        let cfg = load_config(&tmp).unwrap();
        assert!(cfg.symlinks.is_empty());
        assert!(cfg.copies.is_empty());
        assert!(cfg.post_setup.is_none());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn load_config_invalid_kdl_unclosed_string() {
        let tmp = test_dir("invalid-kdl-unclosed");
        let _ = fs::create_dir_all(tmp.join(".claude"));
        fs::write(tmp.join(".claude/sub-files.kdl"), r#"symlink ".env"#).unwrap();

        let result = load_config(&tmp);
        assert!(result.is_err(), "unclosed string should return Err");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn load_config_invalid_kdl_syntax_error() {
        let tmp = test_dir("invalid-kdl-syntax");
        let _ = fs::create_dir_all(tmp.join(".claude"));
        fs::write(tmp.join(".claude/sub-files.kdl"), "= broken syntax {\n").unwrap();

        let result = load_config(&tmp);
        assert!(result.is_err(), "syntax error should return Err");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn vp_kdl_without_lists_keeps_default_symlinks() {
        // 回帰ガード: `.vp.kdl` に name / icon / base-ref だけ書いても zero-config の default は消えない
        let tmp = test_dir("vpkdl-no-lists");
        let _ = fs::create_dir_all(&tmp);
        fs::write(tmp.join(".mcp.json"), "{}").unwrap();
        fs::write(
            tmp.join(".vp.kdl"),
            "name \"X\"\nicon \"a.png\"\nbase-ref \"nightly\"\n",
        )
        .unwrap();

        let cfg = load_config(&tmp).unwrap();
        assert_eq!(cfg.symlinks, vec![".mcp.json"]);
        assert_eq!(cfg.base_ref.as_deref(), Some("nightly"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn vp_kdl_lists_replace_defaults_when_no_local() {
        let tmp = test_dir("vpkdl-lists");
        let _ = fs::create_dir_all(&tmp);
        fs::write(tmp.join(".mcp.json"), "{}").unwrap();
        fs::write(
            tmp.join(".vp.kdl"),
            "symlink \"shared.toml\"\ncopy \"c.toml\"\npost-setup \"bun install\"\n",
        )
        .unwrap();

        let cfg = load_config(&tmp).unwrap();
        assert_eq!(
            cfg.symlinks,
            vec!["shared.toml"],
            "明示 list は default を merge しない"
        );
        assert_eq!(cfg.copies, vec!["c.toml"]);
        assert_eq!(cfg.post_setup.as_deref(), Some("bun install"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn local_scalar_only_keeps_vp_kdl_lists_and_overrides_scalars() {
        let tmp = test_dir("vpkdl-local-scalar");
        let _ = fs::create_dir_all(tmp.join(".vp"));
        fs::write(tmp.join(".mcp.json"), "{}").unwrap();
        fs::write(
            tmp.join(".vp.kdl"),
            "symlink \"shared.toml\"\nbase-ref \"main\"\npost-setup \"a\"\n",
        )
        .unwrap();
        fs::write(tmp.join(".vp/sub-files.kdl"), "base-ref \"nightly\"\n").unwrap();

        let cfg = load_config(&tmp).unwrap();
        assert_eq!(
            cfg.symlinks,
            vec!["shared.toml"],
            ".vp.kdl の list を活かす"
        );
        assert_eq!(
            cfg.base_ref.as_deref(),
            Some("nightly"),
            "local のスカラーが優先"
        );
        assert_eq!(
            cfg.post_setup.as_deref(),
            Some("a"),
            "local に無いスカラーは .vp.kdl"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn local_lists_merge_after_vp_kdl_lists_without_duplicates() {
        let tmp = test_dir("vpkdl-local-lists");
        let _ = fs::create_dir_all(tmp.join(".vp"));
        fs::write(
            tmp.join(".vp.kdl"),
            "symlink \".env\"\nsymlink \"shared.toml\"\nsymlink-pattern \"*.a\"\n",
        )
        .unwrap();
        fs::write(
            tmp.join(".vp/sub-files.kdl"),
            "symlink \"mine.toml\"\nsymlink \".env\"\ncopy \"c\"\n",
        )
        .unwrap();

        let cfg = load_config(&tmp).unwrap();
        assert_eq!(cfg.symlinks, vec![".env", "shared.toml", "mine.toml"]);
        assert_eq!(cfg.copies, vec!["c"]);
        assert_eq!(cfg.symlink_patterns, vec!["*.a"]);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn local_without_lists_still_suppresses_defaults_even_with_vp_kdl() {
        // 既存契約: local sub-files.kdl があれば default は張らない（.vp.kdl があっても同じ）
        let tmp = test_dir("vpkdl-local-suppress");
        let _ = fs::create_dir_all(tmp.join(".vp"));
        fs::write(tmp.join(".mcp.json"), "{}").unwrap();
        fs::write(tmp.join(".vp.kdl"), "name \"X\"\n").unwrap();
        fs::write(tmp.join(".vp/sub-files.kdl"), "base-ref \"nightly\"\n").unwrap();

        let cfg = load_config(&tmp).unwrap();
        assert!(cfg.symlinks.is_empty());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn broken_vp_kdl_is_ignored_not_fatal() {
        let tmp = test_dir("vpkdl-broken");
        let _ = fs::create_dir_all(tmp.join(".vp"));
        fs::write(tmp.join(".vp.kdl"), "name \"unclosed").unwrap();
        fs::write(tmp.join(".vp/sub-files.kdl"), "symlink \"a\"\n").unwrap();

        let cfg = load_config(&tmp).expect("壊れた .vp.kdl で lane 作成を止めない");
        assert_eq!(cfg.symlinks, vec!["a"]);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn vp_kdl_entries_pointing_outside_repo_are_dropped() {
        let tmp = test_dir("vpkdl-outside");
        let _ = fs::create_dir_all(&tmp);
        fs::write(
            tmp.join(".vp.kdl"),
            "symlink \"/etc/hosts\"\nsymlink \"ok.toml\"\ncopy \"../x\"\nsymlink-pattern \"../**/*\"\n",
        )
        .unwrap();

        let cfg = load_config(&tmp).unwrap();
        assert_eq!(cfg.symlinks, vec!["ok.toml"]);
        assert!(cfg.copies.is_empty());
        assert!(cfg.symlink_patterns.is_empty());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn vp_kdl_base_ref_option_injection_is_dropped() {
        let tmp = test_dir("vpkdl-base-ref-dash");
        let _ = fs::create_dir_all(&tmp);
        fs::write(
            tmp.join(".vp.kdl"),
            "base-ref \"--upload-pack=touch /tmp/x\"\n",
        )
        .unwrap();
        let cfg = load_config(&tmp).unwrap();
        assert_eq!(cfg.base_ref, None);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn repo_lanes_dir_under_repo_root() {
        let repo = PathBuf::from("/tmp/some-repo");
        assert_eq!(repo_lanes_dir(&repo), repo.join(".vp").join("lanes"));
    }

    #[test]
    fn repo_lanes_dir_handles_trailing_slash_in_input() {
        let repo = PathBuf::from("/tmp/some-repo/");
        assert_eq!(repo_lanes_dir(&repo), repo.join(".vp").join("lanes"));
    }

    #[test]
    fn ensure_vp_gitignored_creates_new_file() {
        let tmp = test_dir("gi-new");
        let _ = fs::create_dir_all(&tmp);

        ensure_vp_gitignored(&tmp).unwrap();
        let content = fs::read_to_string(tmp.join(".gitignore")).unwrap();
        assert!(content.contains(".vp/"));
        assert!(content.contains("# Vantage Point"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ensure_vp_gitignored_appends_to_existing() {
        let tmp = test_dir("gi-append");
        let _ = fs::create_dir_all(&tmp);
        fs::write(tmp.join(".gitignore"), "/target\nnode_modules/\n").unwrap();

        ensure_vp_gitignored(&tmp).unwrap();
        let content = fs::read_to_string(tmp.join(".gitignore")).unwrap();
        assert!(content.contains("/target"), "既存 entry 保持");
        assert!(content.contains("node_modules/"), "既存 entry 保持");
        assert!(content.contains(".vp/"), ".vp/ 追記");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ensure_vp_gitignored_idempotent_when_already_present() {
        let tmp = test_dir("gi-idempotent");
        let _ = fs::create_dir_all(&tmp);
        let original = "/target\n.vp/\nnode_modules/\n";
        fs::write(tmp.join(".gitignore"), original).unwrap();

        ensure_vp_gitignored(&tmp).unwrap();
        let content = fs::read_to_string(tmp.join(".gitignore")).unwrap();
        assert_eq!(content, original, "既存 .vp/ があれば content 不変");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ensure_vp_gitignored_recognizes_variant_forms() {
        for entry in [".vp", ".vp/", "/.vp", "/.vp/"] {
            let slug = entry.replace('/', "_").replace('.', "");
            let tmp = test_dir(&format!("gi-variant-{slug}"));
            let _ = fs::create_dir_all(&tmp);
            let original = format!("/target\n{entry}\n");
            fs::write(tmp.join(".gitignore"), &original).unwrap();

            ensure_vp_gitignored(&tmp).unwrap();
            let content = fs::read_to_string(tmp.join(".gitignore")).unwrap();
            assert_eq!(
                content, original,
                "{entry} は既存 ignore とみなし content 不変であるべき"
            );
            let _ = fs::remove_dir_all(&tmp);
        }
    }

    #[test]
    fn ensure_vp_gitignored_handles_missing_trailing_newline() {
        let tmp = test_dir("gi-no-trail-nl");
        let _ = fs::create_dir_all(&tmp);
        fs::write(tmp.join(".gitignore"), "/target").unwrap();

        ensure_vp_gitignored(&tmp).unwrap();
        let content = fs::read_to_string(tmp.join(".gitignore")).unwrap();
        assert!(content.starts_with("/target\n"), "既存末尾に改行を補う");
        assert!(content.contains(".vp/"), ".vp/ 追記");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ensure_vp_gitignored_ignores_commented_vp_line() {
        let tmp = test_dir("gi-commented");
        let _ = fs::create_dir_all(&tmp);
        fs::write(tmp.join(".gitignore"), "/target\n# .vp/\n").unwrap();

        ensure_vp_gitignored(&tmp).unwrap();
        let content = fs::read_to_string(tmp.join(".gitignore")).unwrap();
        assert!(content.contains("# .vp/"));
        let real_entries = content
            .lines()
            .map(|l| l.split('#').next().unwrap_or("").trim())
            .filter(|l| matches!(*l, ".vp/" | ".vp"))
            .count();
        assert_eq!(real_entries, 1, ".vp/ real entry を 1 行追記");

        let _ = fs::remove_dir_all(&tmp);
    }
}
