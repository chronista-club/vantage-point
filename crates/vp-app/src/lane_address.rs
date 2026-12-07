#[cfg(test)]
use ts_rs::TS;

pub use vp_paths::ROOT_LANE_NAME;

pub const LANE_SEGMENT: &str = "lane";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(TS), ts(export, export_to = "webview/src/generated/"))]
pub struct LaneAddressWire {
    #[serde(default)]
    pub repo: String,
    /// `default` は `name` を持たない旧 payload / 永続 state の互換（予約名に落ちる）。
    #[serde(default = "default_lane_name")]
    pub name: String,
    /// daemon が発行した address 文字列。⚠️ client は組み立てない（形式を知るのは daemon だけ）。
    /// 空なら旧 payload で、[`Self::key`] が旧形へ縮退する。
    #[serde(default)]
    pub key: String,
}

fn default_lane_name() -> String {
    ROOT_LANE_NAME.to_string()
}

/// 外部から来た lane token を address 文字列へ復元する（MCP / canvas の event が lane 名だけを載せるため）。
/// vp-app は `vantage-point` に依存できないので、client で形式を知るのはこの関数だけにする。
pub fn address_from_lane_token(repo: &str, token: &str) -> String {
    // 旧世代の予約名（main / root / conductor）も現予約名へ。古い呼び手が実在しない address を組んで空振りしないため。
    let name = vp_paths::canonical_lane_name(token);
    format!("{repo}/{LANE_SEGMENT}/{name}")
}

impl LaneAddressWire {
    pub fn key(&self) -> String {
        if self.key.is_empty() {
            return format!("{}/{}", self.repo, self.name);
        }
        self.key.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lane_address_wire_key_is_flat() {
        // ⚠️ key をわざと `name` と食い違わせている。一致させると「返しただけ」と「組み立て直した」を判別できない。
        let main = LaneAddressWire {
            repo: "vantage-point".into(),
            name: "root".into(),
            key: "vantage-point/lane/ISSUED-BY-DAEMON".into(),
        };
        assert_eq!(main.key(), "vantage-point/lane/ISSUED-BY-DAEMON");

        let legacy = LaneAddressWire {
            repo: "vp".into(),
            name: "foo".into(),
            key: String::new(),
        };
        assert_eq!(legacy.key(), "vp/foo");
    }

    #[test]
    fn legacy_wire_without_name_defaults_to_main() {
        let w: LaneAddressWire = serde_json::from_str(r#"{"repo":"vp","kind":"root"}"#).unwrap();
        assert_eq!(w.name, ROOT_LANE_NAME);
        // ⚠️ wire の contract なので直書きのまま（定数にすると予約名の変更に黙って追随してしまう）。
        assert_eq!(w.key(), "vp/lead");

        let p: LaneAddressWire =
            serde_json::from_str(r#"{"repo":"vp","kind":"sub","name":"foo"}"#).unwrap();
        assert_eq!(p.key(), "vp/foo");
    }
}

// ⚠️ 逆写像は `crates/vantage-point/src/repo/delivery_actor.rs::wire_agent_to_lane_display`。
// crate を跨ぐ対の関数なので、片方だけ直すと非対称に壊れる。

pub(crate) fn lane_key_to_wire_agent(address: &str) -> Option<String> {
    // lane address は `<repo>/lane/<name>`（旧形も永続 state に残る）、wire address（`agent@<repo>/<name>`）は
    // `lane` 分節を持たない別体系なので、最後の分節を lane 名として組み直す。
    let (repo, rest) = address.split_once('/')?;
    let name = rest.rsplit('/').next()?;
    if repo.is_empty() || name.is_empty() {
        return None;
    }
    // ⚠️ 旧世代の予約名（conductor / root / main）も lead とみなす。永続 state に残っており、弾くと wire が無音で届かなくなる。
    if name == crate::lane_address::ROOT_LANE_NAME
        || vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&name)
    {
        return Some(format!("agent@{repo}"));
    }
    // "<unnamed>" は spawning 中の placeholder で実在の wire agent ではない。
    if name == "<unnamed>" {
        return None;
    }
    Some(format!("agent@{repo}/{name}"))
}

#[cfg(test)]
mod lane_key_wire_agent_tests {
    use super::lane_key_to_wire_agent;
    use crate::lane_address::LaneAddressWire;

    #[test]
    fn maps_flat_lane_key_to_agent_address() {
        assert_eq!(
            lane_key_to_wire_agent("vp/root").as_deref(),
            Some("agent@vp")
        );
        assert_eq!(
            lane_key_to_wire_agent("vp/feat-api").as_deref(),
            Some("agent@vp/feat-api")
        );
    }

    #[test]
    fn accepts_key_produced_by_wire_type() {
        for (name, expected) in [("root", "agent@vp"), ("feat-api", "agent@vp/feat-api")] {
            let wire = LaneAddressWire {
                repo: "vp".into(),
                name: name.into(),
                key: format!("vp/lane/{name}"),
            };
            assert_eq!(
                lane_key_to_wire_agent(&wire.key()).as_deref(),
                Some(expected),
                "key()={} が変換できること",
                wire.key()
            );
        }
    }

    #[test]
    fn rejects_malformed_keys() {
        assert_eq!(lane_key_to_wire_agent("vp"), None);
        assert_eq!(lane_key_to_wire_agent("/root"), None);
        assert_eq!(lane_key_to_wire_agent("vp/"), None);
        assert_eq!(lane_key_to_wire_agent("vp/<unnamed>"), None);
        assert_eq!(lane_key_to_wire_agent("vp/lane/<unnamed>"), None);
    }

    #[test]
    fn accepts_every_address_generation() {
        for addr in ["vp/lane/foo", "vp/sub/foo", "vp/wing/foo", "vp/foo"] {
            assert_eq!(
                lane_key_to_wire_agent(addr).as_deref(),
                Some("agent@vp/foo"),
                "{addr} から宛先が引けない"
            );
        }
        for addr in ["vp/lane/root", "vp/root"] {
            assert_eq!(
                lane_key_to_wire_agent(addr).as_deref(),
                Some("agent@vp"),
                "{addr}: 開発起点は lane 部を省く"
            );
        }
    }
}
