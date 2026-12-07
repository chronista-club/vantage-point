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

pub fn load_config(repo_root: &Path) -> Result<SubConfig, String> {
    let Some(config_path) = find_sub_config(repo_root) else {
        let symlinks = default_symlinks(repo_root);
        if !symlinks.is_empty() {
            tracing::info!(
                "zero-config sub: auto-symlinking {} default file(s): {}",
                symlinks.len(),
                symlinks.join(", ")
            );
        }
        return Ok(SubConfig {
            symlinks,
            copies: vec![],
            symlink_patterns: vec![],
            post_setup: None,
            base_ref: None,
        });
    };
    let content = fs::read_to_string(&config_path).map_err(|e| e.to_string())?;
    let raw: RawConfig = club_kdl::from_str(&content).map_err(|e| e.to_string())?;
    Ok(raw.into())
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
