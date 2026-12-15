//! Pure discovery, frontmatter parsing, filtering, and preview helpers for the
//! Right EdgeRail `Skills` tab (per-agent Plugins & Skills inspector).
//!
//! All filesystem scanning in this module is synchronous and MUST be invoked on a
//! background blocking thread (`rt_handle.spawn_blocking(...)`), never directly on
//! the GPUI UI thread.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// Maximum bytes read from a `SKILL.md` / command `.md` preview file.
pub const MAX_SKILL_PREVIEW_BYTES: usize = 128 * 1024;

/// Maximum bytes read when parsing YAML frontmatter from a `SKILL.md` / command `.md` file.
const MAX_FRONTMATTER_READ_BYTES: usize = 16 * 1024;

/// Discovered plugin installed/configured for the focused AI agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPlugin {
    pub name: String,
    pub version: Option<String>,
    pub source_label: String,
    pub description: Option<String>,
    pub skill_names: Vec<String>,
    pub install_path: PathBuf,
}

/// Discovered skill or slash command available to the focused AI agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSkill {
    pub name: String,
    pub plugin: Option<String>,
    pub scope_label: String,
    pub description: Option<String>,
    pub skill_md_path: Option<PathBuf>,
}

impl DiscoveredSkill {
    /// Stable selection key within a snapshot.
    #[must_use]
    pub fn selection_key(&self) -> String {
        format!(
            "{}|{}|{}",
            self.scope_label,
            self.plugin.as_deref().unwrap_or(""),
            self.name
        )
    }
}

/// Complete discovery result for an active agent context.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentSkillsSnapshot {
    pub agent: String,
    pub is_shell: bool,
    pub plugins: Vec<DiscoveredPlugin>,
    pub skills: Vec<DiscoveredSkill>,
    pub scanned_at_label: String,
}

/// Input context for discovering an agent's plugins and skills.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDiscoveryContext {
    pub agent: String,
    pub repo_cwd: Option<PathBuf>,
    pub live_slash_commands: Vec<String>,
    pub live_command_docs: HashMap<String, String>,
}

/// Sub-view filter for the Rrail `Skills` tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SkillsViewFilter {
    #[default]
    All,
    Plugins,
    Skills,
}

impl SkillsViewFilter {
    pub const ALL: [Self; 3] = [Self::All, Self::Plugins, Self::Skills];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Plugins => "Plugins",
            Self::Skills => "Skills",
        }
    }

    #[must_use]
    pub const fn element_id(self) -> &'static str {
        match self {
            Self::All => "rrail-skills-view-all",
            Self::Plugins => "rrail-skills-view-plugins",
            Self::Skills => "rrail-skills-view-skills",
        }
    }
}

/// Parsed YAML frontmatter fields extracted from a `SKILL.md` or command `.md` file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrontmatterMeta {
    pub name: Option<String>,
    pub description: Option<String>,
}

/// Guard against stale async scan results overwriting a newer Reload / target switch.
#[must_use]
pub const fn should_apply_scan_result(current_gen: u64, result_gen: u64) -> bool {
    current_gen == result_gen
}

/// Normalize whitespace and truncate a UTF-8 string cleanly at a character boundary.
#[must_use]
pub fn truncate_utf8_chars(input: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let collapsed = input.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let mut out = String::new();
    for _ in 0..max_chars {
        match chars.next() {
            Some(c) => out.push(c),
            None => return collapsed,
        }
    }
    if chars.next().is_none() {
        return collapsed;
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    out.pop();
    out.push('…');
    out
}

/// Build the updated Chat Composer text when inserting a skill slash invocation.
#[must_use]
pub fn build_composer_skill_insertion(existing: &str, skill_name: &str) -> String {
    let trimmed_skill = skill_name.trim().trim_start_matches('/');
    if trimmed_skill.is_empty() {
        return existing.to_string();
    }
    let token = format!("/{trimmed_skill} ");
    if existing.trim().is_empty() {
        token
    } else if existing.ends_with(char::is_whitespace) {
        format!("{existing}{token}")
    } else {
        format!("{existing} {token}")
    }
}

/// Parse YAML frontmatter (`name`, `description`) from markdown content.
///
/// Supports quoted strings (`"..."`, `'...'`), YAML block scalars (`>`, `>-`, `|`, `|-`),
/// indented multiline values, CRLF line endings, and UTF-8 BOM.
#[must_use]
pub fn parse_markdown_frontmatter(content: &str) -> FrontmatterMeta {
    let stripped = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut lines = stripped.lines();
    let Some(first) = lines.next() else {
        return FrontmatterMeta::default();
    };
    if first.trim() != "---" {
        return FrontmatterMeta::default();
    }

    let mut fm_lines: Vec<&str> = Vec::new();
    let mut closed = false;
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            closed = true;
            break;
        }
        fm_lines.push(line);
    }
    if !closed {
        return FrontmatterMeta::default();
    }

    let mut meta = FrontmatterMeta::default();
    let mut i = 0;
    while i < fm_lines.len() {
        let line = fm_lines[i];
        // Only inspect top-level keys (not indented nested keys under e.g. `metadata:`).
        if line.starts_with(' ') || line.starts_with('\t') || line.trim().is_empty() {
            i += 1;
            continue;
        }
        if line.trim_start().starts_with('#') {
            i += 1;
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once(':') else {
            i += 1;
            continue;
        };
        let key = raw_key.trim();
        if key != "name" && key != "description" {
            i += 1;
            continue;
        }

        let val_trimmed = raw_val.trim();
        let (parsed, next_idx) = if is_yaml_block_indicator(val_trimmed) {
            let fold = val_trimmed.starts_with('>');
            collect_indented_block(&fm_lines, i + 1, fold)
        } else if val_trimmed.is_empty() {
            collect_indented_block(&fm_lines, i + 1, true)
        } else {
            let mut combined = unquote_yaml_scalar(val_trimmed);
            let mut j = i + 1;
            // Collect plain YAML multiline continuation lines when indented.
            if !val_trimmed.starts_with('"') && !val_trimmed.starts_with('\'') {
                while j < fm_lines.len() {
                    let cont = fm_lines[j];
                    if cont.starts_with(' ') || cont.starts_with('\t') {
                        let t = cont.trim();
                        if !t.is_empty() {
                            if !combined.is_empty() {
                                combined.push(' ');
                            }
                            combined.push_str(t);
                        }
                        j += 1;
                    } else {
                        break;
                    }
                }
            }
            (combined, j)
        };

        let cleaned = parsed.trim().to_string();
        if !cleaned.is_empty() {
            if key == "name" && meta.name.is_none() {
                meta.name = Some(cleaned);
            } else if key == "description" && meta.description.is_none() {
                meta.description = Some(cleaned);
            }
        }
        i = next_idx;
    }

    meta
}

fn is_yaml_block_indicator(s: &str) -> bool {
    matches!(s, ">" | ">-" | ">+" | "|" | "|-" | "|+")
}

fn collect_indented_block(lines: &[&str], start: usize, fold: bool) -> (String, usize) {
    let mut parts: Vec<&str> = Vec::new();
    let mut j = start;
    while j < lines.len() {
        let line = lines[j];
        if line.trim().is_empty() {
            if !parts.is_empty() {
                parts.push("");
            }
            j += 1;
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            parts.push(line.trim());
            j += 1;
        } else {
            break;
        }
    }
    while parts.last().is_some_and(|s| s.is_empty()) {
        parts.pop();
    }
    if fold {
        let joined = parts
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        (joined, j)
    } else {
        (parts.join("\n"), j)
    }
}

fn unquote_yaml_scalar(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push(' '),
                    Some('t') => out.push(' '),
                    Some('r') => {}
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        return out;
    }
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        let inner = &raw[1..raw.len() - 1];
        return inner.replace("''", "'");
    }
    raw.to_string()
}

/// Discover plugins and skills for the given agent using the current user's home directory.
#[must_use]
pub fn discover_agent_skills(ctx: &SkillDiscoveryContext) -> AgentSkillsSnapshot {
    let home = dirs::home_dir();
    discover_agent_skills_with_home(ctx, home.as_deref())
}

/// Deterministic discovery entrypoint accepting an explicit `home_dir` (for unit tests).
#[must_use]
pub fn discover_agent_skills_with_home(
    ctx: &SkillDiscoveryContext,
    home_dir: Option<&Path>,
) -> AgentSkillsSnapshot {
    let agent = ctx.agent.trim().to_ascii_lowercase();
    let scanned_at_label = chrono::Local::now().format("%H:%M:%S").to_string();

    if agent == "shell" {
        return AgentSkillsSnapshot {
            agent,
            is_shell: true,
            plugins: Vec::new(),
            skills: Vec::new(),
            scanned_at_label,
        };
    }

    let mut collector = DiscoveryCollector::default();
    let repo_cwd = ctx.repo_cwd.as_deref();

    match agent.as_str() {
        "claude" => {
            if let Some(home) = home_dir {
                discover_claude_plugins(&mut collector, home, repo_cwd);
            }
            if let Some(repo) = repo_cwd {
                collector.scan_skills_dir(&repo.join(".claude/skills"), None, "repo (.claude)");
                collector.scan_commands_dir(&repo.join(".claude/commands"), None, "repo (.claude)");
                collector.scan_skills_dir(&repo.join(".agents/skills"), None, "repo (.agents)");
            }
            if let Some(home) = home_dir {
                collector.scan_skills_dir(&home.join(".claude/skills"), None, "user (.claude)");
                collector.scan_commands_dir(&home.join(".claude/commands"), None, "user (.claude)");
                collector.scan_skills_dir(&home.join(".agents/skills"), None, "shared (.agents)");
            }
        }
        "agy" => {
            if let Some(repo) = repo_cwd {
                discover_flat_plugins_dir(
                    &mut collector,
                    &repo.join(".gemini/plugins"),
                    "repo",
                    AGY_MANIFEST_CANDIDATES,
                );
            }
            if let Some(home) = home_dir {
                discover_flat_plugins_dir(
                    &mut collector,
                    &home.join(".gemini/config/plugins"),
                    "agy-plugin",
                    AGY_MANIFEST_CANDIDATES,
                );
            }
            if let Some(repo) = repo_cwd {
                collector.scan_skills_dir(&repo.join(".gemini/skills"), None, "repo (.gemini)");
                collector.scan_skills_dir(
                    &repo.join(".antigravity/skills"),
                    None,
                    "repo (.antigravity)",
                );
                collector.scan_skills_dir(&repo.join(".agents/skills"), None, "repo (.agents)");
            }
            if let Some(home) = home_dir {
                collector.scan_skills_dir(&home.join(".gemini/skills"), None, "user (.gemini)");
                collector.scan_skills_dir(&home.join(".agents/skills"), None, "shared (.agents)");
                collector.scan_skills_dir(
                    &home.join(".gemini/antigravity-cli/builtin/skills"),
                    None,
                    "builtin",
                );
            }
        }
        "codex" => {
            if let Some(home) = home_dir {
                discover_codex_plugins(&mut collector, home);
            }
            if let Some(repo) = repo_cwd {
                collector.scan_skills_dir(&repo.join(".codex/skills"), None, "repo (.codex)");
                collector.scan_skills_dir(&repo.join(".agents/skills"), None, "repo (.agents)");
            }
            if let Some(home) = home_dir {
                collector.scan_skills_dir(&home.join(".codex/skills"), None, "user (.codex)");
                collector.scan_skills_dir(
                    &home.join(".codex/skills/.system"),
                    None,
                    "system (.codex)",
                );
                collector.scan_skills_dir(&home.join(".agents/skills"), None, "shared (.agents)");
            }
        }
        "opencode" => {
            if let Some(repo) = repo_cwd {
                collector.scan_skills_dir(&repo.join(".opencode/skills"), None, "repo (.opencode)");
                collector.scan_skills_dir(&repo.join(".agents/skills"), None, "repo (.agents)");
            }
            if let Some(home) = home_dir {
                collector.scan_skills_dir(
                    &home.join(".config/opencode/skills"),
                    None,
                    "user (.opencode)",
                );
                collector.scan_skills_dir(&home.join(".agents/skills"), None, "shared (.agents)");
            }
        }
        "grok" => {
            if let Some(repo) = repo_cwd {
                collector.scan_skills_dir(&repo.join(".grok/skills"), None, "repo (.grok)");
                collector.scan_skills_dir(&repo.join(".agents/skills"), None, "repo (.agents)");
            }
            if let Some(home) = home_dir {
                collector.scan_skills_dir(&home.join(".grok/skills"), None, "user (.grok)");
                collector.scan_skills_dir(&home.join(".agents/skills"), None, "shared (.agents)");
            }
        }
        "muse" => {
            if let Some(repo) = repo_cwd {
                collector.scan_skills_dir(&repo.join(".muse/skills"), None, "repo (.muse)");
                collector.scan_skills_dir(&repo.join(".agents/skills"), None, "repo (.agents)");
            }
            if let Some(home) = home_dir {
                collector.scan_skills_dir(&home.join(".muse/skills"), None, "user (.muse)");
                collector.scan_skills_dir(&home.join(".agents/skills"), None, "shared (.agents)");
            }
        }
        "vpcode" => {
            // repo の `.vp/` は VP が所有する置き場（lanes/ と sub-files.kdl だけ）なので skill を探さない。
            if let Some(repo) = repo_cwd {
                collector.scan_skills_dir(&repo.join(".agents/skills"), None, "repo (.agents)");
            }
            if let Some(home) = home_dir {
                collector.scan_skills_dir(&home.join(".config/vp/skills"), None, "user (.vp)");
                collector.scan_skills_dir(&home.join(".agents/skills"), None, "shared (.agents)");
            }
        }
        other => {
            let safe_slug = !other.is_empty()
                && other
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            if let Some(repo) = repo_cwd {
                if safe_slug {
                    let scope = format!("repo (.{other})");
                    collector.scan_skills_dir(&repo.join(format!(".{other}/skills")), None, &scope);
                }
                collector.scan_skills_dir(&repo.join(".agents/skills"), None, "repo (.agents)");
            }
            if let Some(home) = home_dir {
                if safe_slug {
                    let scope = format!("user (.{other})");
                    collector.scan_skills_dir(&home.join(format!(".{other}/skills")), None, &scope);
                }
                collector.scan_skills_dir(&home.join(".agents/skills"), None, "shared (.agents)");
            }
        }
    }

    collector.merge_live_slash_commands(&ctx.live_slash_commands, &ctx.live_command_docs);
    let (plugins, skills) = collector.finish();

    AgentSkillsSnapshot {
        agent,
        is_shell: false,
        plugins,
        skills,
        scanned_at_label,
    }
}

const CLAUDE_MANIFEST_CANDIDATES: &[&str] = &[".claude-plugin/plugin.json", "plugin.json"];
const AGY_MANIFEST_CANDIDATES: &[&str] = &[
    "plugin.json",
    ".antigravity-plugin/plugin.json",
    ".claude-plugin/plugin.json",
];
const CODEX_MANIFEST_CANDIDATES: &[&str] = &[
    "plugin.json",
    ".codex-plugin/plugin.json",
    ".claude-plugin/plugin.json",
];

#[derive(Default)]
struct PluginManifestMeta {
    name: Option<String>,
    version: Option<String>,
    description: Option<String>,
}

fn read_plugin_manifest(install_path: &Path, candidates: &[&str]) -> Option<PluginManifestMeta> {
    for rel in candidates {
        let p = install_path.join(rel);
        let Ok(raw) = fs::read_to_string(&p) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(obj) = val.as_object() else {
            continue;
        };
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let version = obj
            .get("version")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let description = obj
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        return Some(PluginManifestMeta {
            name,
            version,
            description,
        });
    }
    None
}

fn discover_claude_plugins(
    collector: &mut DiscoveryCollector,
    home: &Path,
    repo_cwd: Option<&Path>,
) {
    let installed_path = home.join(".claude/plugins/installed_plugins.json");
    if let Ok(raw) = fs::read_to_string(&installed_path)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && let Some(plugins_obj) = val.get("plugins").and_then(Value::as_object)
    {
        for (plugin_key, raw_entries) in plugins_obj {
            let key_name = plugin_key
                .split('@')
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(plugin_key.as_str());
            let entries: Vec<&Value> = match raw_entries {
                Value::Array(arr) => arr.iter().collect(),
                Value::Object(_) => vec![raw_entries],
                _ => continue,
            };
            for entry in entries {
                let Some(obj) = entry.as_object() else {
                    continue;
                };
                let scope = obj.get("scope").and_then(Value::as_str).unwrap_or("user");
                if let Some(proj) = obj
                    .get("projectPath")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    && !repo_matches_project_path(repo_cwd, Path::new(proj))
                {
                    continue;
                }
                if scope == "project"
                    && obj
                        .get("projectPath")
                        .and_then(Value::as_str)
                        .is_none_or(|s| s.trim().is_empty())
                    && repo_cwd.is_none()
                {
                    continue;
                }
                let Some(install_str) = obj.get("installPath").and_then(Value::as_str) else {
                    continue;
                };
                let install_path = PathBuf::from(install_str);
                if !install_path.is_dir() {
                    continue;
                }
                let manifest = read_plugin_manifest(&install_path, CLAUDE_MANIFEST_CANDIDATES);
                let name = manifest
                    .as_ref()
                    .and_then(|m| m.name.clone())
                    .unwrap_or_else(|| key_name.to_string());
                let version = obj
                    .get("version")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| manifest.as_ref().and_then(|m| m.version.clone()));
                let description = manifest.and_then(|m| m.description);
                let source_label = if scope == "project" {
                    "claude-plugins (project)".to_string()
                } else {
                    "claude-plugins".to_string()
                };
                collector.add_plugin_from_dir(
                    name,
                    version,
                    source_label,
                    description,
                    install_path,
                );
            }
        }
        return;
    }

    // Fallback when `installed_plugins.json` is absent or malformed: read latest version per plugin in cache.
    discover_versioned_cache_plugins(
        collector,
        &home.join(".claude/plugins/cache"),
        "claude-plugins",
        CLAUDE_MANIFEST_CANDIDATES,
    );
}

fn discover_codex_plugins(collector: &mut DiscoveryCollector, home: &Path) {
    let plugins_root = home.join(".codex/plugins");
    if !plugins_root.is_dir() {
        return;
    }
    discover_versioned_cache_plugins(
        collector,
        &plugins_root.join("cache"),
        "codex-plugin",
        CODEX_MANIFEST_CANDIDATES,
    );
    let Ok(entries) = fs::read_dir(&plugins_root) else {
        return;
    };
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let name_str = fname.to_string_lossy();
        if is_hidden_name(&name_str) || name_str == "cache" {
            continue;
        }
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let manifest = read_plugin_manifest(&path, CODEX_MANIFEST_CANDIDATES);
        if manifest.is_none() && !path.join("skills").is_dir() {
            continue;
        }
        let name = manifest
            .as_ref()
            .and_then(|m| m.name.clone())
            .unwrap_or_else(|| name_str.into_owned());
        let version = manifest.as_ref().and_then(|m| m.version.clone());
        let description = manifest.and_then(|m| m.description);
        collector.add_plugin_from_dir(name, version, "codex-plugin".to_string(), description, path);
    }
}

fn discover_flat_plugins_dir(
    collector: &mut DiscoveryCollector,
    dir: &Path,
    source_label: &str,
    manifest_candidates: &[&str],
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let name_str = fname.to_string_lossy();
        if is_hidden_name(&name_str) {
            continue;
        }
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let manifest = read_plugin_manifest(&path, manifest_candidates);
        if manifest.is_none() && !path.join("skills").is_dir() && !path.join("commands").is_dir() {
            continue;
        }
        let name = manifest
            .as_ref()
            .and_then(|m| m.name.clone())
            .unwrap_or_else(|| name_str.into_owned());
        let version = manifest.as_ref().and_then(|m| m.version.clone());
        let description = manifest.and_then(|m| m.description);
        collector.add_plugin_from_dir(name, version, source_label.to_string(), description, path);
    }
}

/// Walk `<cache>/<marketplace>/<plugin>/<version>` and pick only the highest version dir per plugin.
fn discover_versioned_cache_plugins(
    collector: &mut DiscoveryCollector,
    cache_dir: &Path,
    source_label: &str,
    manifest_candidates: &[&str],
) {
    let Ok(marketplaces) = fs::read_dir(cache_dir) else {
        return;
    };
    for mkt in marketplaces.flatten() {
        let mkt_name = mkt.file_name();
        if is_hidden_name(&mkt_name.to_string_lossy()) || !mkt.path().is_dir() {
            continue;
        }
        let Ok(plugins) = fs::read_dir(mkt.path()) else {
            continue;
        };
        for plug in plugins.flatten() {
            let plug_fname = plug.file_name();
            let plug_name_str = plug_fname.to_string_lossy();
            if is_hidden_name(&plug_name_str) || !plug.path().is_dir() {
                continue;
            }
            let Ok(versions) = fs::read_dir(plug.path()) else {
                continue;
            };
            let mut best: Option<(String, PathBuf)> = None;
            for ver in versions.flatten() {
                let ver_fname = ver.file_name();
                let ver_str = ver_fname.to_string_lossy().into_owned();
                if is_hidden_name(&ver_str) || !ver.path().is_dir() {
                    continue;
                }
                let replace = match &best {
                    None => true,
                    Some((cur, _)) => {
                        compare_version_labels(&ver_str, cur) == std::cmp::Ordering::Greater
                    }
                };
                if replace {
                    best = Some((ver_str, ver.path()));
                }
            }
            if let Some((ver_str, install_path)) = best {
                let manifest = read_plugin_manifest(&install_path, manifest_candidates);
                let name = manifest
                    .as_ref()
                    .and_then(|m| m.name.clone())
                    .unwrap_or_else(|| plug_name_str.into_owned());
                let version = manifest
                    .as_ref()
                    .and_then(|m| m.version.clone())
                    .or(Some(ver_str));
                let description = manifest.and_then(|m| m.description);
                collector.add_plugin_from_dir(
                    name,
                    version,
                    source_label.to_string(),
                    description,
                    install_path,
                );
            }
        }
    }
}

fn parse_version_parts(s: &str) -> Vec<(Option<u64>, &str)> {
    s.split('.')
        .map(|seg| {
            let num_prefix: String = seg.chars().take_while(char::is_ascii_digit).collect();
            let num = num_prefix.parse::<u64>().ok();
            (num, seg)
        })
        .collect()
}

fn compare_version_labels(a: &str, b: &str) -> std::cmp::Ordering {
    let pa = parse_version_parts(a);
    let pb = parse_version_parts(b);
    let max_len = pa.len().max(pb.len());
    for idx in 0..max_len {
        let lhs = pa.get(idx).copied().unwrap_or((Some(0), ""));
        let rhs = pb.get(idx).copied().unwrap_or((Some(0), ""));
        let ord = match (lhs.0, rhs.0) {
            (Some(la), Some(rb)) => la.cmp(&rb).then_with(|| lhs.1.cmp(rhs.1)),
            _ => lhs.1.cmp(rhs.1),
        };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    a.cmp(b)
}

fn repo_matches_project_path(repo_cwd: Option<&Path>, project_path: &Path) -> bool {
    let Some(cwd) = repo_cwd else {
        return false;
    };
    let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let canon_proj = fs::canonicalize(project_path).unwrap_or_else(|_| project_path.to_path_buf());
    canon_cwd == canon_proj || canon_cwd.starts_with(&canon_proj)
}

fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.')
}

#[derive(Default)]
struct DiscoveryCollector {
    plugins: Vec<DiscoveredPlugin>,
    skills: Vec<DiscoveredSkill>,
    seen_plugins: HashSet<(String, PathBuf)>,
    seen_plugin_skills: HashSet<(String, String)>,
    seen_standalone_names: HashSet<String>,
    seen_canonical_skill_paths: HashSet<PathBuf>,
    all_skill_names_lower: HashSet<String>,
    all_plugin_skill_pairs_lower: HashSet<(String, String)>,
}

impl DiscoveryCollector {
    fn add_plugin_from_dir(
        &mut self,
        name: String,
        version: Option<String>,
        source_label: String,
        description: Option<String>,
        install_path: PathBuf,
    ) {
        let canon = fs::canonicalize(&install_path).unwrap_or_else(|_| install_path.clone());
        let plugin_key = (name.to_ascii_lowercase(), canon);
        if !self.seen_plugins.insert(plugin_key) {
            return;
        }

        let scope_label = format!("plugin:{name}");
        let mut skill_names = Vec::new();
        self.scan_skills_dir_collecting(
            &install_path.join("skills"),
            Some(&name),
            &scope_label,
            &mut skill_names,
        );
        self.scan_commands_dir_collecting(
            &install_path.join("commands"),
            Some(&name),
            &scope_label,
            &mut skill_names,
        );
        skill_names.sort_by_key(|s| s.to_ascii_lowercase());
        skill_names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));

        self.plugins.push(DiscoveredPlugin {
            name,
            version,
            source_label,
            description,
            skill_names,
            install_path,
        });
    }

    fn scan_skills_dir(&mut self, dir: &Path, plugin: Option<&str>, scope_label: &str) {
        let mut ignored = Vec::new();
        self.scan_skills_dir_collecting(dir, plugin, scope_label, &mut ignored);
    }

    fn scan_skills_dir_collecting(
        &mut self,
        dir: &Path,
        plugin: Option<&str>,
        scope_label: &str,
        collected_names: &mut Vec<String>,
    ) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut subdirs: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if is_hidden_name(&name) {
                    return None;
                }
                let p = e.path();
                p.is_dir().then_some((name, p))
            })
            .collect();
        subdirs.sort_by_key(|a| a.0.to_ascii_lowercase());

        for (dir_name, subdir) in subdirs {
            let skill_md = subdir.join("SKILL.md");
            if !skill_md.is_file() {
                continue;
            }
            let meta = read_frontmatter_from_file(&skill_md);
            let name = meta.name.unwrap_or(dir_name);
            let inserted = self.push_skill(DiscoveredSkill {
                name: name.clone(),
                plugin: plugin.map(str::to_string),
                scope_label: scope_label.to_string(),
                description: meta.description,
                skill_md_path: Some(skill_md),
            });
            if inserted {
                collected_names.push(name);
            }
        }
    }

    fn scan_commands_dir(&mut self, dir: &Path, plugin: Option<&str>, scope_label: &str) {
        let mut ignored = Vec::new();
        self.scan_commands_dir_collecting(dir, plugin, scope_label, &mut ignored);
    }

    fn scan_commands_dir_collecting(
        &mut self,
        dir: &Path,
        plugin: Option<&str>,
        scope_label: &str,
        collected_names: &mut Vec<String>,
    ) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut files: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let fname = e.file_name().to_string_lossy().into_owned();
                if is_hidden_name(&fname) {
                    return None;
                }
                let p = e.path();
                if !p.is_file() {
                    return None;
                }
                let ext = p.extension()?.to_str()?;
                if !ext.eq_ignore_ascii_case("md") {
                    return None;
                }
                let stem = p.file_stem()?.to_string_lossy().into_owned();
                Some((stem, p))
            })
            .collect();
        files.sort_by_key(|a| a.0.to_ascii_lowercase());

        for (stem, path) in files {
            let meta = read_frontmatter_from_file(&path);
            let name = meta.name.unwrap_or(stem);
            let inserted = self.push_skill(DiscoveredSkill {
                name: name.clone(),
                plugin: plugin.map(str::to_string),
                scope_label: scope_label.to_string(),
                description: meta.description,
                skill_md_path: Some(path),
            });
            if inserted {
                collected_names.push(name);
            }
        }
    }

    fn push_skill(&mut self, skill: DiscoveredSkill) -> bool {
        let name_lower = skill.name.to_ascii_lowercase();
        if let Some(ref path) = skill.skill_md_path {
            let canon = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            if !self.seen_canonical_skill_paths.insert(canon) {
                return false;
            }
        }

        match &skill.plugin {
            Some(plug) => {
                let key = (plug.to_ascii_lowercase(), name_lower.clone());
                if !self.seen_plugin_skills.insert(key.clone()) {
                    return false;
                }
                self.all_plugin_skill_pairs_lower.insert(key);
            }
            None => {
                if !self.seen_standalone_names.insert(name_lower.clone()) {
                    return false;
                }
            }
        }

        self.all_skill_names_lower.insert(name_lower);
        self.skills.push(skill);
        true
    }

    fn merge_live_slash_commands(
        &mut self,
        slash_commands: &[String],
        command_docs: &HashMap<String, String>,
    ) {
        for raw_cmd in slash_commands {
            let normalized = raw_cmd.trim().trim_start_matches('/');
            if normalized.is_empty() {
                continue;
            }
            let lower = normalized.to_ascii_lowercase();
            if self.all_skill_names_lower.contains(&lower) {
                continue;
            }
            // Skip `<plugin>:<skill>` or `<plugin>/<skill>` if already discovered under that plugin.
            if let Some((plug, sk)) = normalized
                .split_once(':')
                .or_else(|| normalized.split_once('/'))
                && self
                    .all_plugin_skill_pairs_lower
                    .contains(&(plug.to_ascii_lowercase(), sk.to_ascii_lowercase()))
            {
                continue;
            }
            let doc = command_docs
                .get(raw_cmd)
                .or_else(|| command_docs.get(normalized))
                .or_else(|| command_docs.get(&format!("/{normalized}")))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

            self.push_skill(DiscoveredSkill {
                name: normalized.to_string(),
                plugin: None,
                scope_label: "live session".to_string(),
                description: doc,
                skill_md_path: None,
            });
        }
    }

    fn finish(mut self) -> (Vec<DiscoveredPlugin>, Vec<DiscoveredSkill>) {
        self.plugins.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.install_path.cmp(&b.install_path))
        });
        self.skills.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.plugin.cmp(&b.plugin))
                .then_with(|| a.scope_label.cmp(&b.scope_label))
        });
        (self.plugins, self.skills)
    }
}

fn read_frontmatter_from_file(path: &Path) -> FrontmatterMeta {
    let Ok(file) = File::open(path) else {
        return FrontmatterMeta::default();
    };
    let mut buf = Vec::new();
    if file
        .take(MAX_FRONTMATTER_READ_BYTES as u64)
        .read_to_end(&mut buf)
        .is_err()
    {
        return FrontmatterMeta::default();
    }
    let text = String::from_utf8_lossy(&buf);
    parse_markdown_frontmatter(&text)
}

/// Filter plugins by case-insensitive query against name, description, source, version, or skill names.
#[must_use]
pub fn filter_plugins<'a>(
    plugins: &'a [DiscoveredPlugin],
    query: &str,
) -> Vec<&'a DiscoveredPlugin> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return plugins.iter().collect();
    }
    plugins
        .iter()
        .filter(|p| {
            p.name.to_ascii_lowercase().contains(&q)
                || p.source_label.to_ascii_lowercase().contains(&q)
                || p.version
                    .as_deref()
                    .is_some_and(|v| v.to_ascii_lowercase().contains(&q))
                || p.description
                    .as_deref()
                    .is_some_and(|d| d.to_ascii_lowercase().contains(&q))
                || p.skill_names
                    .iter()
                    .any(|s| s.to_ascii_lowercase().contains(&q))
        })
        .collect()
}

/// Filter skills by optional plugin filter and case-insensitive query against name, plugin, scope, or description.
#[must_use]
pub fn filter_skills<'a>(
    skills: &'a [DiscoveredSkill],
    query: &str,
    selected_plugin: Option<&str>,
) -> Vec<&'a DiscoveredSkill> {
    let q = query.trim().to_ascii_lowercase();
    skills
        .iter()
        .filter(|s| {
            if let Some(plug) = selected_plugin
                && s.plugin.as_deref() != Some(plug)
            {
                return false;
            }
            if q.is_empty() {
                return true;
            }
            s.name.to_ascii_lowercase().contains(&q)
                || s.scope_label.to_ascii_lowercase().contains(&q)
                || s.plugin
                    .as_deref()
                    .is_some_and(|p| p.to_ascii_lowercase().contains(&q))
                || s.description
                    .as_deref()
                    .is_some_and(|d| d.to_ascii_lowercase().contains(&q))
        })
        .collect()
}

/// Read a `SKILL.md` / command `.md` file for the Rrail preview panel with a bounded byte cap.
///
/// MUST be executed on a background blocking thread (`spawn_blocking`).
pub fn read_skill_preview_file(path: &Path) -> Result<String, String> {
    let file = File::open(path).map_err(|e| format!("ファイルを開けません: {e}"))?;
    let mut buf = Vec::new();
    file.take((MAX_SKILL_PREVIEW_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("読み込みに失敗しました: {e}"))?;

    let truncated = buf.len() > MAX_SKILL_PREVIEW_BYTES;
    if truncated {
        buf.truncate(MAX_SKILL_PREVIEW_BYTES);
        // Back off to a valid UTF-8 boundary so `from_utf8_lossy` doesn't emit a spurious U+FFFD at the cut.
        while !buf.is_empty() && std::str::from_utf8(&buf).is_err() {
            let len = buf.len();
            if len > MAX_SKILL_PREVIEW_BYTES.saturating_sub(4) {
                buf.pop();
            } else {
                break;
            }
        }
    }

    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        text.push_str("\n\n…（ファイルサイズ上限のため途中まで表示）");
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::tempdir;

    fn write_file(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn frontmatter_parses_quoted_multiline_and_japanese() {
        let md = "\u{feff}---\r\nname: \"santa-method\"\r\ndescription: >-\r\n  多 agent 敵対的検証と\r\n  収束 loop を回す。\r\n---\r\n# Body\r\n";
        let meta = parse_markdown_frontmatter(md);
        assert_eq!(meta.name.as_deref(), Some("santa-method"));
        assert_eq!(
            meta.description.as_deref(),
            Some("多 agent 敵対的検証と 収束 loop を回す。")
        );

        let single_quoted = "---\nname: 'it''s-ok'\ndescription: \"Use when: \\\"foo\\\"\"\n---\n";
        let meta2 = parse_markdown_frontmatter(single_quoted);
        assert_eq!(meta2.name.as_deref(), Some("it's-ok"));
        assert_eq!(meta2.description.as_deref(), Some("Use when: \"foo\""));

        let no_fm = "# Plain markdown without frontmatter\nJust text.";
        assert_eq!(
            parse_markdown_frontmatter(no_fm),
            FrontmatterMeta::default()
        );
    }

    #[test]
    fn frontmatter_ignores_nested_metadata_name() {
        let md = "---\nname: archify\nmetadata:\n  name: nested-should-be-ignored\n  version: \"2.17\"\ndescription: Top-level desc\n---\n";
        let meta = parse_markdown_frontmatter(md);
        assert_eq!(meta.name.as_deref(), Some("archify"));
        assert_eq!(meta.description.as_deref(), Some("Top-level desc"));
    }

    #[test]
    fn truncate_utf8_chars_handles_multibyte_boundaries_safely() {
        let jp = "日本語のスキル説明文です";
        let cut = truncate_utf8_chars(jp, 6);
        assert_eq!(cut, "日本語のス…");
        assert_eq!(cut.chars().count(), 6);
        assert_eq!(truncate_utf8_chars("short", 10), "short");
        assert_eq!(truncate_utf8_chars("a   b\n\tc", 20), "a b c");
        assert_eq!(truncate_utf8_chars("abc", 0), "");
        assert_eq!(truncate_utf8_chars("abc", 1), "…");
    }

    #[test]
    fn claude_cache_fallback_picks_latest_semver_when_installed_json_missing() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        write_file(
            &home.join(".claude/plugins/cache/mkt/my-plug/0.9.0/plugin.json"),
            r#"{"name":"my-plug","version":"0.9.0","description":"Old"}"#,
        );
        write_file(
            &home.join(".claude/plugins/cache/mkt/my-plug/0.10.0/plugin.json"),
            r#"{"name":"my-plug","version":"0.10.0","description":"Newer"}"#,
        );
        write_file(
            &home.join(".claude/plugins/cache/mkt/my-plug/0.10.0/skills/hello/SKILL.md"),
            "---\nname: hello\ndescription: Hi\n---\n",
        );

        let ctx = SkillDiscoveryContext {
            agent: "claude".to_string(),
            repo_cwd: None,
            live_slash_commands: Vec::new(),
            live_command_docs: HashMap::new(),
        };
        let snap = discover_agent_skills_with_home(&ctx, Some(&home));
        assert_eq!(snap.plugins.len(), 1);
        assert_eq!(snap.plugins[0].version.as_deref(), Some("0.10.0"));
        assert_eq!(snap.plugins[0].description.as_deref(), Some("Newer"));
        assert_eq!(snap.skills.len(), 1);
        assert_eq!(snap.skills[0].name, "hello");
    }

    #[test]
    fn opencode_and_other_agents_discover_own_and_shared_skills() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");

        write_file(
            &home.join(".config/opencode/skills/oc-skill/SKILL.md"),
            "---\nname: oc-skill\ndescription: OpenCode skill\n---\n",
        );
        write_file(
            &home.join(".agents/skills/shared-one/SKILL.md"),
            "---\nname: shared-one\ndescription: Shared skill\n---\n",
        );

        let ctx = SkillDiscoveryContext {
            agent: "opencode".to_string(),
            repo_cwd: Some(repo),
            live_slash_commands: Vec::new(),
            live_command_docs: HashMap::new(),
        };
        let snap = discover_agent_skills_with_home(&ctx, Some(&home));
        let names: Vec<&str> = snap.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["oc-skill", "shared-one"]);
    }

    #[test]
    fn vpcode_does_not_treat_repo_dot_vp_as_a_skill_home() {
        // `.vp/` は VP が所有する置き場（lanes/ と sub-files.kdl だけ）。repo の skill は `.agents/skills/`。
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        write_file(
            &repo.join(".vp/skills/stray/SKILL.md"),
            "---\nname: stray\ndescription: .vp に置かれた skill\n---\n",
        );
        write_file(
            &repo.join(".agents/skills/repo-one/SKILL.md"),
            "---\nname: repo-one\ndescription: repo shared skill\n---\n",
        );

        let ctx = SkillDiscoveryContext {
            agent: "vpcode".to_string(),
            repo_cwd: Some(repo),
            live_slash_commands: Vec::new(),
            live_command_docs: HashMap::new(),
        };
        let snap = discover_agent_skills_with_home(&ctx, Some(&home));
        let names: Vec<&str> = snap.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["repo-one"]);
    }

    #[test]
    fn claude_discovery_uses_installed_plugins_json_ignores_orphans_and_trash() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();

        // Active version 0.38.0 and orphan old version 0.36.0 in cache
        let v38 = home.join(".claude/plugins/cache/chronista/chronista-style/0.38.0");
        let v36 = home.join(".claude/plugins/cache/chronista/chronista-style/0.36.0");
        write_file(
            &v38.join(".claude-plugin/plugin.json"),
            r#"{"name":"chronista-style","version":"0.38.0","description":"Chronista workflow"}"#,
        );
        write_file(
            &v38.join("skills/codeflow/SKILL.md"),
            "---\nname: codeflow\ndescription: Spark to GO flow\n---\n# Codeflow",
        );
        // Same name in commands/ should not duplicate skills/codeflow
        write_file(
            &v38.join("commands/codeflow.md"),
            "---\ndescription: command duplicate\n---\n",
        );
        write_file(
            &v38.join("commands/spark.md"),
            "---\ndescription: Quick spark pack\n---\n",
        );
        write_file(
            &v36.join("skills/old-orphan/SKILL.md"),
            "---\nname: old-orphan\ndescription: Should not appear\n---\n",
        );

        // Project-scoped plugin for a DIFFERENT repo should be excluded
        let other_plug = home.join(".claude/plugins/cache/official/ralph/1.0.0");
        write_file(
            &other_plug.join("skills/ralph/SKILL.md"),
            "---\nname: ralph\ndescription: Other repo only\n---\n",
        );

        let installed = serde_json::json!({
            "version": 2,
            "plugins": {
                "chronista-style@chronista": [{
                    "scope": "user",
                    "installPath": v38.to_string_lossy(),
                    "version": "0.38.0"
                }],
                "ralph@official": [{
                    "scope": "project",
                    "projectPath": tmp.path().join("other-repo").to_string_lossy(),
                    "installPath": other_plug.to_string_lossy(),
                    "version": "1.0.0"
                }]
            }
        });
        write_file(
            &home.join(".claude/plugins/installed_plugins.json"),
            &installed.to_string(),
        );

        // User skills including `.trash` which must be ignored
        write_file(
            &home.join(".claude/skills/.trash/deleted/SKILL.md"),
            "---\nname: deleted\n---\n",
        );
        write_file(
            &home.join(".claude/skills/mbx/SKILL.md"),
            "---\nname: mbx\ndescription: Fast Rust checks\n---\n",
        );
        write_file(
            &home.join(".agents/skills/archify/SKILL.md"),
            "---\nname: archify\ndescription: Architecture diagrams\n---\n",
        );

        let mut docs = HashMap::new();
        docs.insert(
            "compact".to_string(),
            "Compact conversation context".to_string(),
        );
        let ctx = SkillDiscoveryContext {
            agent: "claude".to_string(),
            repo_cwd: Some(repo),
            live_slash_commands: vec![
                "/codeflow".to_string(),
                "chronista-style:spark".to_string(),
                "/compact".to_string(),
            ],
            live_command_docs: docs,
        };

        let snap = discover_agent_skills_with_home(&ctx, Some(&home));
        assert!(!snap.is_shell);
        assert_eq!(snap.plugins.len(), 1);
        assert_eq!(snap.plugins[0].name, "chronista-style");
        assert_eq!(snap.plugins[0].version.as_deref(), Some("0.38.0"));
        assert_eq!(
            snap.plugins[0].description.as_deref(),
            Some("Chronista workflow")
        );
        assert_eq!(snap.plugins[0].skill_names, vec!["codeflow", "spark"]);

        let names: Vec<&str> = snap.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["archify", "codeflow", "compact", "mbx", "spark"]
        );
        assert!(!names.contains(&"old-orphan"));
        assert!(!names.contains(&"deleted"));
        assert!(!names.contains(&"ralph"));

        let compact = snap.skills.iter().find(|s| s.name == "compact").unwrap();
        assert_eq!(compact.scope_label, "live session");
        assert_eq!(
            compact.description.as_deref(),
            Some("Compact conversation context")
        );
    }

    #[test]
    fn agy_discovery_reads_plugins_builtin_and_shared_skills() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");

        write_file(
            &home.join(".gemini/config/plugins/team-bucciarati/plugin.json"),
            r#"{"name":"team-bucciarati","version":"0.24.0","description":"Stand quality team"}"#,
        );
        write_file(
            &home.join(".gemini/config/plugins/team-bucciarati/skills/santa-method/SKILL.md"),
            "---\nname: santa-method\ndescription: Adversarial verification\n---\n",
        );
        write_file(
            &home.join(".gemini/antigravity-cli/builtin/skills/antigravity_guide/SKILL.md"),
            "---\nname: antigravity-guide\ndescription: AGY guide\n---\n",
        );
        write_file(
            &home.join(".agents/skills/security-audit/SKILL.md"),
            "---\nname: security-audit\ndescription: Security audit\n---\n",
        );
        write_file(
            &repo.join(".gemini/skills/local-helper/SKILL.md"),
            "---\nname: local-helper\ndescription: Repo helper\n---\n",
        );

        let ctx = SkillDiscoveryContext {
            agent: "agy".to_string(),
            repo_cwd: Some(repo),
            live_slash_commands: Vec::new(),
            live_command_docs: HashMap::new(),
        };
        let snap = discover_agent_skills_with_home(&ctx, Some(&home));
        assert_eq!(snap.plugins.len(), 1);
        assert_eq!(snap.plugins[0].name, "team-bucciarati");
        assert_eq!(snap.plugins[0].version.as_deref(), Some("0.24.0"));
        assert_eq!(snap.plugins[0].skill_names, vec!["santa-method"]);

        let by_name: HashMap<&str, &DiscoveredSkill> =
            snap.skills.iter().map(|s| (s.name.as_str(), s)).collect();
        assert_eq!(
            by_name["santa-method"].scope_label,
            "plugin:team-bucciarati"
        );
        assert_eq!(by_name["antigravity-guide"].scope_label, "builtin");
        assert_eq!(by_name["security-audit"].scope_label, "shared (.agents)");
        assert_eq!(by_name["local-helper"].scope_label, "repo (.gemini)");
    }

    #[test]
    fn codex_discovery_reads_system_repo_shared_and_deduplicates() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let repo = tmp.path().join("repo");

        write_file(
            &repo.join(".codex/skills/dup-skill/SKILL.md"),
            "---\nname: dup-skill\ndescription: Repo version wins\n---\n",
        );
        write_file(
            &home.join(".agents/skills/dup-skill/SKILL.md"),
            "---\nname: dup-skill\ndescription: Shared duplicate\n---\n",
        );
        write_file(
            &home.join(".codex/skills/.system/skill-creator/SKILL.md"),
            "---\nname: skill-creator\ndescription: Built-in codex system skill\n---\n",
        );
        write_file(
            &home.join(".codex/plugins/.staging/ignored/plugin.json"),
            r#"{"name":"ignored"}"#,
        );
        write_file(
            &home.join(".codex/plugins/cache/curated/plugin-creator/0.1.9/plugin.json"),
            r#"{"name":"plugin-creator","version":"0.1.9"}"#,
        );
        write_file(
            &home.join(".codex/plugins/cache/curated/plugin-creator/0.1.12/plugin.json"),
            r#"{"name":"plugin-creator","version":"0.1.12","description":"Latest semver"}"#,
        );

        let ctx = SkillDiscoveryContext {
            agent: "codex".to_string(),
            repo_cwd: Some(repo),
            live_slash_commands: Vec::new(),
            live_command_docs: HashMap::new(),
        };
        let snap = discover_agent_skills_with_home(&ctx, Some(&home));
        assert_eq!(snap.plugins.len(), 1);
        assert_eq!(snap.plugins[0].name, "plugin-creator");
        assert_eq!(snap.plugins[0].version.as_deref(), Some("0.1.12"));

        assert_eq!(snap.skills.len(), 2);
        let dup = snap.skills.iter().find(|s| s.name == "dup-skill").unwrap();
        assert_eq!(dup.scope_label, "repo (.codex)");
        assert_eq!(dup.description.as_deref(), Some("Repo version wins"));

        let sys = snap
            .skills
            .iter()
            .find(|s| s.name == "skill-creator")
            .unwrap();
        assert_eq!(sys.scope_label, "system (.codex)");
    }

    #[test]
    fn shell_agent_marks_is_shell_without_scanning() {
        let ctx = SkillDiscoveryContext {
            agent: "shell".to_string(),
            repo_cwd: None,
            live_slash_commands: vec!["/help".to_string()],
            live_command_docs: HashMap::new(),
        };
        let snap = discover_agent_skills_with_home(&ctx, None);
        assert!(snap.is_shell);
        assert!(snap.plugins.is_empty());
        assert!(snap.skills.is_empty());
    }

    #[test]
    fn filtering_and_scan_gen_guard_and_composer_insertion() {
        let plugins = vec![
            DiscoveredPlugin {
                name: "chronista-style".into(),
                version: Some("0.38.0".into()),
                source_label: "claude-plugins".into(),
                description: Some("Workflow skills".into()),
                skill_names: vec!["codeflow".into(), "spark".into()],
                install_path: PathBuf::from("/tmp/p1"),
            },
            DiscoveredPlugin {
                name: "team-bucciarati".into(),
                version: Some("0.24.0".into()),
                source_label: "agy-plugin".into(),
                description: Some("Quality stands".into()),
                skill_names: vec!["santa-method".into()],
                install_path: PathBuf::from("/tmp/p2"),
            },
        ];
        let skills = vec![
            DiscoveredSkill {
                name: "codeflow".into(),
                plugin: Some("chronista-style".into()),
                scope_label: "plugin:chronista-style".into(),
                description: Some("Spark to GO".into()),
                skill_md_path: None,
            },
            DiscoveredSkill {
                name: "santa-method".into(),
                plugin: Some("team-bucciarati".into()),
                scope_label: "plugin:team-bucciarati".into(),
                description: Some("Adversarial review".into()),
                skill_md_path: None,
            },
        ];

        assert_eq!(filter_plugins(&plugins, "spark").len(), 1);
        assert_eq!(
            filter_plugins(&plugins, "bucciarati")[0].name,
            "team-bucciarati"
        );
        assert_eq!(filter_skills(&skills, "adversarial", None).len(), 1);
        assert_eq!(filter_skills(&skills, "", Some("chronista-style")).len(), 1);
        assert_eq!(
            filter_skills(&skills, "santa", Some("chronista-style")).len(),
            0
        );

        assert!(should_apply_scan_result(5, 5));
        assert!(!should_apply_scan_result(6, 5));

        assert_eq!(build_composer_skill_insertion("", "codeflow"), "/codeflow ");
        assert_eq!(
            build_composer_skill_insertion("hello", "/codeflow"),
            "hello /codeflow "
        );
        assert_eq!(
            build_composer_skill_insertion("hello ", "spark"),
            "hello /spark "
        );
    }

    #[test]
    fn read_skill_preview_file_reads_and_truncates_large_files_safely() {
        let tmp = tempdir().unwrap();
        let small = tmp.path().join("small.md");
        write_file(&small, "# Hello\n日本語テスト");
        assert_eq!(
            read_skill_preview_file(&small).unwrap(),
            "# Hello\n日本語テスト"
        );

        let large = tmp.path().join("large.md");
        let repeated = "あ".repeat(MAX_SKILL_PREVIEW_BYTES / 2);
        write_file(&large, &repeated);
        let preview = read_skill_preview_file(&large).unwrap();
        assert!(preview.contains("途中まで表示"));
    }
}
