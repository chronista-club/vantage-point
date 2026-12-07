use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LaneId(String);

impl LaneId {
    pub fn generate() -> Self {
        Self(uuid::Uuid::now_v7().to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    // 旧 wire の欠落は空 ID として受け、再送時も空 field を省いて旧 client との互換を保つ。
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<String> for LaneId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl fmt::Display for LaneId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

fn sanitize(part: &str) -> String {
    part.chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == '.' {
                '-'
            } else {
                c
            }
        })
        .collect()
}

pub fn id_file_in(base: &Path, repo: &str, lane: &str) -> PathBuf {
    base.join("lane_ids")
        .join(format!("{}__{}", sanitize(repo), sanitize(lane)))
}

pub fn load_or_create_in(base: &Path, repo: &str, lane: &str) -> LaneId {
    let path = id_file_in(base, repo, lane);
    if let Ok(raw) = std::fs::read_to_string(&path) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return LaneId::from(trimmed.to_string());
        }
    }
    let id = LaneId::generate();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::write(&path, id.as_str()) {
        tracing::warn!(
            "lane_id: 永続に失敗 (id は in-memory で続行、 次回再生成され得る) path={} err={}",
            path.display(),
            e
        );
    }
    id
}

pub fn load_or_create(repo: &str, lane: &str) -> LaneId {
    load_or_create_in(&crate::config::vp_state_dir(), repo, lane)
}

pub fn clear_in(base: &Path, repo: &str, lane: &str) -> std::io::Result<()> {
    match std::fs::remove_file(id_file_in(base, repo, lane)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_file_name_sanitizes_repo_and_lane() {
        let p = id_file_in(Path::new("/base"), "creo.memories", "root");
        assert_eq!(p, Path::new("/base/lane_ids/creo-memories__root"));
    }

    #[test]
    fn load_or_create_is_stable_across_calls() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let first = load_or_create_in(tmp.path(), "vp", "root");
        let second = load_or_create_in(tmp.path(), "vp", "root");
        assert_eq!(first, second, "同 lane は同じ安定 id を返す");
        assert!(!first.is_empty(), "生成された id は非空");
    }

    #[test]
    fn load_or_create_distinct_lanes_differ() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let a = load_or_create_in(tmp.path(), "vp", "root");
        let b = load_or_create_in(tmp.path(), "vp", "sub-foo");
        assert_ne!(a, b, "別 lane は別 id");
    }

    #[test]
    fn load_or_create_recovers_existing_id() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("lane_ids");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("vp__root"), "preset-stable-id").unwrap();
        let id = load_or_create_in(tmp.path(), "vp", "root");
        assert_eq!(id.as_str(), "preset-stable-id");
    }
}
