use std::collections::HashMap;
use std::path::{Path, PathBuf};

const MAX_LEN: usize = 96;

pub fn parse_description(text: &str) -> Option<String> {
    let raw = text
        .lines()
        .take(60)
        .find_map(|l| l.strip_prefix("description:"))?
        .trim();
    let unquoted = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(raw);
    let flat = unquoted.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return None;
    }
    Some(truncate(&flat, MAX_LEN))
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

fn sources(repo: &Path, home: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for base in [home.join(".claude"), repo.join(".claude")] {
        push_glob(&mut out, &base.join("skills"), 1, "SKILL.md");
        push_glob(&mut out, &base.join("commands"), 0, "");
    }
    let cache = home.join(".claude/plugins/cache");
    if let Ok(repos) = std::fs::read_dir(&cache) {
        for r in repos.flatten() {
            if let Ok(plugins) = std::fs::read_dir(r.path()) {
                for p in plugins.flatten() {
                    if let Ok(vers) = std::fs::read_dir(p.path()) {
                        for v in vers.flatten() {
                            push_glob(&mut out, &v.path().join("skills"), 1, "SKILL.md");
                        }
                    }
                }
            }
        }
    }
    out
}

fn push_glob(out: &mut Vec<PathBuf>, dir: &Path, depth: u8, file: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if depth == 1 {
            let f = p.join(file);
            if f.is_file() {
                out.push(f);
            }
        } else if p.extension().is_some_and(|x| x == "md") {
            out.push(p);
        }
    }
}

// slash_commands には bare 名と plugin:name が混在するため、両方を鍵にする。
pub fn skill_descriptions(repo: &Path) -> HashMap<String, String> {
    let Some(home) = dirs::home_dir() else {
        return HashMap::new();
    };
    let mut map = HashMap::new();
    for path in sources(repo, &home) {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(desc) = parse_description(&text) else {
            continue;
        };
        let name = if path.file_name().is_some_and(|f| f == "SKILL.md") {
            path.parent().and_then(|p| p.file_name())
        } else {
            path.file_stem()
        }
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
        if name.is_empty() {
            continue;
        }
        if let Some(plugin) = plugin_of(&path) {
            map.insert(format!("{plugin}:{name}"), desc.clone());
        }
        map.entry(name).or_insert(desc);
    }
    map
}

fn plugin_of(path: &Path) -> Option<String> {
    let parts: Vec<_> = path.iter().map(|s| s.to_string_lossy()).collect();
    let at = parts.iter().position(|p| p == "cache")?;
    parts.get(at + 2).map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_description_from_frontmatter() {
        let md = "---\nname: foo\ndescription: Do the thing\n---\n\n# body\n";
        assert_eq!(parse_description(md).as_deref(), Some("Do the thing"));
    }

    #[test]
    fn strips_quotes() {
        assert_eq!(
            parse_description("description: \"Commit, push\"\n").as_deref(),
            Some("Commit, push")
        );
        assert_eq!(
            parse_description("description: 'Commit, push'\n").as_deref(),
            Some("Commit, push")
        );
    }

    #[test]
    fn flattens_whitespace() {
        assert_eq!(
            parse_description("description:   a    b \n").as_deref(),
            Some("a b")
        );
    }

    #[test]
    fn truncates_on_char_boundary() {
        let long = "あ".repeat(200);
        let out = parse_description(&format!("description: {long}\n")).expect("説明");
        assert!(out.ends_with('…'));
        assert_eq!(out.chars().count(), MAX_LEN + 1);
    }

    #[test]
    fn no_description_is_none() {
        assert!(parse_description("---\nname: foo\n---\n").is_none());
        assert!(parse_description("description:   \n").is_none());
    }

    #[test]
    fn ignores_body_far_below() {
        let md = format!(
            "---\nname: foo\n---\n{}\ndescription: body one\n",
            "x\n".repeat(80)
        );
        assert!(parse_description(&md).is_none());
    }

    #[test]
    fn plugin_name_comes_from_cache_layout() {
        let p = Path::new("/h/.claude/plugins/cache/myrepo/myplugin/1.0.0/skills/foo/SKILL.md");
        assert_eq!(plugin_of(p).as_deref(), Some("myplugin"));
        assert!(plugin_of(Path::new("/h/.claude/skills/foo/SKILL.md")).is_none());
    }
}
