use std::io::Write;
use std::path::{Path, PathBuf};

use crate::lane::session_store::sanitize;

pub fn file_in(base: &Path, dir: &str, repo: &str, label: &str) -> PathBuf {
    base.join(dir)
        .join(format!("{}__{}.jsonl", sanitize(repo), sanitize(label)))
}

pub fn append_in<T: serde::Serialize>(
    base: &Path,
    dir: &str,
    repo: &str,
    label: &str,
    value: &T,
) -> std::io::Result<()> {
    let path = file_in(base, dir, repo, label);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut line = serde_json::to_string(value).map_err(std::io::Error::other)?;
    line.push('\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(line.as_bytes())
}

pub fn read_all_in<T: serde::de::DeserializeOwned>(
    base: &Path,
    dir: &str,
    repo: &str,
    label: &str,
) -> Vec<T> {
    let path = file_in(base, dir, repo, label);
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<T>(line).ok())
        .collect()
}

pub fn clear_in(base: &Path, dir: &str, repo: &str, label: &str) -> std::io::Result<()> {
    let path = file_in(base, dir, repo, label);
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Row {
        n: u32,
    }

    #[test]
    fn roundtrip_skip_broken_and_idempotent_clear() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        append_in(tmp.path(), "t_store", "vp", "main#2", &Row { n: 1 }).expect("a1");
        append_in(tmp.path(), "t_store", "vp", "main#2", &Row { n: 2 }).expect("a2");
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(file_in(tmp.path(), "t_store", "vp", "main#2"))
                .expect("open");
            f.write_all(b"{\"n\": 3").expect("partial");
        }
        let rows: Vec<Row> = read_all_in(tmp.path(), "t_store", "vp", "main#2");
        assert_eq!(rows, vec![Row { n: 1 }, Row { n: 2 }], "壊れ行は skip");
        clear_in(tmp.path(), "t_store", "vp", "main#2").expect("clear");
        clear_in(tmp.path(), "t_store", "vp", "main#2").expect("clear 冪等");
        let empty: Vec<Row> = read_all_in(tmp.path(), "t_store", "vp", "main#2");
        assert!(empty.is_empty());
    }
}
