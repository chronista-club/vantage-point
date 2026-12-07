use std::fmt;

use serde::{Deserialize, Serialize};

pub use vp_paths::ROOT_LANE_NAME;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize)]
pub struct LaneAddress {
    pub repo: String,
    /// 旧形式の永続 descriptor は root だけ `name` を欠くので、欠落時は予約名に落として読む。
    #[serde(default = "default_lane_name")]
    pub name: String,
}

fn default_lane_name() -> String {
    ROOT_LANE_NAME.to_string()
}

impl LaneAddress {
    pub fn new(repo: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            repo: repo.into(),
            name: name.into(),
        }
    }

    pub fn root(repo: impl Into<String>) -> Self {
        Self::new(repo, ROOT_LANE_NAME)
    }

    pub fn sub(repo: impl Into<String>, name: impl Into<String>) -> Self {
        Self::new(repo, name)
    }

    pub fn is_root(&self) -> bool {
        self.name == ROOT_LANE_NAME
    }

    /// lane 削除時の wire 離脱（`leave_all_threads`）もこの形で引くので、ずれると別人を離脱させる。
    pub fn wire_agent_address(&self) -> String {
        if self.is_root() {
            format!("agent@{}", self.repo)
        } else {
            format!("agent@{}/{}", self.repo, self.name)
        }
    }

    /// 永続・wire の鍵（`<repo>/lane/<name>`）。`Display` はここへ委譲するだけで、表示の都合で永続形を変えない。
    pub fn canonical(&self) -> String {
        format!("{}/{}/{}", self.repo, LANE_SEGMENT, self.name)
    }
}

/// client が address を組み立てずに済むよう `canonical()` を `key` として載せる。読み側は `key` を無視する。
impl Serialize for LaneAddress {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = ser.serialize_struct("LaneAddress", 3)?;
        st.serialize_field("repo", &self.repo)?;
        st.serialize_field("name", &self.name)?;
        st.serialize_field("key", &self.canonical())?;
        st.end()
    }
}

pub const LANE_SEGMENT: &str = "lane";

impl fmt::Display for LaneAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical())
    }
}

pub fn parse_address(s: &str) -> Option<LaneAddress> {
    // DB / session.json に残る旧予約名を root に寄せる（`normalize_legacy_lane_addresses` が既存行をこれで書き換える）。
    fn name_or_root(repo: &str, name: &str) -> LaneAddress {
        if vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&name) {
            LaneAddress::root(repo)
        } else {
            LaneAddress::new(repo, name)
        }
    }
    let parts: Vec<&str> = s.splitn(3, '/').collect();
    match parts.as_slice() {
        // `<repo>/<name>` と `<repo>/sub|wing/<name>` は永続 state / wire に残る旧形として受理する。
        [repo, name] if !repo.is_empty() && !name.is_empty() => Some(name_or_root(repo, name)),
        [repo, LANE_SEGMENT, name] if !repo.is_empty() && !name.is_empty() => {
            Some(name_or_root(repo, name))
        }
        [repo, "sub" | "wing", name] if !repo.is_empty() && !name.is_empty() => {
            Some(name_or_root(repo, name))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_agent_address_matches_mailbox_form() {
        assert_eq!(
            LaneAddress::root("vantage-point").wire_agent_address(),
            "agent@vantage-point",
            "root は lane 部を持たない"
        );
        assert_eq!(
            LaneAddress::sub("vantage-point".to_string(), "research".to_string())
                .wire_agent_address(),
            "agent@vantage-point/research"
        );
    }

    #[test]
    fn lane_address_canonical_has_lane_segment() {
        assert_eq!(LaneAddress::root("vp").canonical(), "vp/lane/lead");
        assert_eq!(LaneAddress::sub("vp", "foo").canonical(), "vp/lane/foo");
        assert_eq!(LaneAddress::root("vp").to_string(), "vp/lane/lead");
    }

    #[test]
    fn wire_carries_daemon_issued_key() {
        let json = serde_json::to_value(LaneAddress::sub("vp", "foo")).expect("serialize");
        assert_eq!(json["key"], "vp/lane/foo", "key が載っていない: {json}");
        assert_eq!(json["repo"], "vp", "描画用の部品も残す");
        assert_eq!(json["name"], "foo");
    }

    #[test]
    fn deserialize_ignores_key_and_rebuilds_from_parts() {
        let v = serde_json::json!({ "repo": "vp", "name": "foo", "key": "うそ/lane/うそ" });
        let addr: LaneAddress = serde_json::from_value(v).expect("deserialize");
        assert_eq!(addr, LaneAddress::sub("vp", "foo"));
        assert_eq!(addr.canonical(), "vp/lane/foo");
    }

    #[test]
    fn legacy_lane_address_deserializes() {
        let main: LaneAddress = serde_json::from_str(r#"{"repo":"vp","kind":"main"}"#).unwrap();
        assert_eq!(main, LaneAddress::root("vp"));
        assert!(main.is_root());

        let sub: LaneAddress =
            serde_json::from_str(r#"{"repo":"vp","kind":"sub","name":"foo"}"#).unwrap();
        assert_eq!(sub, LaneAddress::new("vp", "foo"));
        assert!(!sub.is_root());

        let flat: LaneAddress = serde_json::from_str(r#"{"repo":"vp","name":"bar"}"#).unwrap();
        assert_eq!(flat, LaneAddress::new("vp", "bar"));
    }
}
