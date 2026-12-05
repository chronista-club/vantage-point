//! Owned virtual ports only. No physical-name fallback when the service is absent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OwnedPorts {
    pub device_id: String,
    pub profile_id: String,
    pub lease: String,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
}
#[derive(Default)]
pub(crate) struct MidiAccess {
    pub owned: Vec<OwnedPorts>,
}
impl MidiAccess {
    pub fn replace(&mut self, next: Vec<OwnedPorts>) -> Vec<String> {
        let released = self
            .owned
            .iter()
            .filter(|old| !next.contains(old))
            .map(|p| p.device_id.clone())
            .collect();
        self.owned = next;
        released
    }
    pub fn input(&self, name: &str) -> Option<String> {
        self.port(name, true)
    }
    pub fn output(&self, name: &str) -> Option<String> {
        self.port(name, false)
    }
    fn matches_port(port: &str, name: &str) -> bool {
        port == name
            || port
                .split_once(" | ")
                .is_some_and(|(_, physical)| physical == name)
    }
    fn port(&self, name: &str, input: bool) -> Option<String> {
        self.owned
            .iter()
            .flat_map(|p| if input { &p.inputs } else { &p.outputs })
            .find(|port| Self::matches_port(port.as_str(), name))
            .cloned()
    }
    /// ポート名（仮想名または物理表示名）から所有中の `(gear_id, profile_id)` を引く。
    pub fn gear_for_port(&self, name: &str) -> Option<(String, String)> {
        self.owned.iter().find_map(|p| {
            let matched = p
                .inputs
                .iter()
                .chain(p.outputs.iter())
                .any(|port| Self::matches_port(port.as_str(), name));
            matched.then(|| (p.device_id.clone(), p.profile_id.clone()))
        })
    }
    /// device の出力 port（lease 中に service が作る仮想 port の名）。lease 外 / 未知の device は空
    pub fn outputs_for(&self, device_id: &str) -> Vec<String> {
        self.owned
            .iter()
            .filter(|p| p.device_id == device_id)
            .flat_map(|p| p.outputs.iter().cloned())
            .collect()
    }
    pub fn permits_input(&self, name: &str) -> bool {
        self.owned
            .iter()
            .any(|p| p.inputs.iter().any(|n| n == name))
    }
    pub fn permits_output(&self, name: &str) -> bool {
        self.owned
            .iter()
            .any(|p| p.outputs.iter().any(|n| n == name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn outputs_for_lists_only_the_leased_device_ports() {
        let mut access = MidiAccess::default();
        access.replace(vec![OwnedPorts {
            device_id: "roto".into(),
            profile_id: "roto".into(),
            lease: "t".into(),
            inputs: vec!["Lnx/vp/x:3/1 | Roto-Control".into()],
            outputs: vec!["Lnx/vp/x:3/2 | Roto-Control".into()],
        }]);
        assert_eq!(
            access.outputs_for("roto"),
            vec!["Lnx/vp/x:3/2 | Roto-Control".to_string()]
        );
        assert_eq!(
            access.gear_for_port("Roto-Control"),
            Some(("roto".into(), "roto".into()))
        );
        assert!(access.outputs_for("lpd8").is_empty());
    }
    #[test]
    fn ownership_is_exact_and_release_does_not_affect_other_devices() {
        let mut access = MidiAccess::default();
        assert_eq!(access.input("LPD8"), None);
        access.replace(vec![
            OwnedPorts {
                device_id: "lpd8".into(),
                profile_id: "lpd8".into(),
                lease: "a".into(),
                inputs: vec!["Lnx/vp/a/1 | LPD8".into()],
                outputs: vec!["Lnx/vp/a/2 | LPD8".into()],
            },
            OwnedPorts {
                device_id: "xtouch".into(),
                profile_id: "xtouch".into(),
                lease: "b".into(),
                inputs: vec!["Lnx/vp/b/3 | X-Touch INT".into()],
                outputs: vec![],
            },
        ]);
        assert_eq!(access.input("LPD8").as_deref(), Some("Lnx/vp/a/1 | LPD8"));
        assert_eq!(access.input("Lnx/ladyland/c/1 | LPD8"), None);
        assert_eq!(access.input("LPD"), None);
        let mut next = access.owned.clone();
        next.retain(|p| p.device_id != "lpd8");
        let released = access.replace(next);
        assert_eq!(released, vec!["lpd8"]);
        assert_eq!(access.input("LPD8"), None);
        assert!(access.input("X-Touch INT").is_some());
    }
    #[test]
    fn changed_generation_or_ports_requires_releasing_old_connections() {
        let old = OwnedPorts {
            device_id: "roto".into(),
            profile_id: "roto".into(),
            lease: "a".into(),
            inputs: vec!["Lnx/vp/a/1 | Roto".into()],
            outputs: vec!["Lnx/vp/a/2 | Roto".into()],
        };
        let mut access = MidiAccess::default();
        assert!(access.replace(vec![old.clone()]).is_empty());
        assert!(access.replace(vec![old.clone()]).is_empty());
        let mut new = old;
        new.lease = "b".into();
        assert_eq!(access.replace(vec![new]), vec!["roto"]);
        access.replace(vec![]);
        assert!(access.owned.is_empty());
    }
}
