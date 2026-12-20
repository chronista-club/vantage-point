//! R-Peek Plugin マニフェスト（`vp-rpeek` v1、lnx spec 04 REQ-RPEEK-001）の自動発見。
//!
//! - **calculation**: 走査ディレクトリの決定（[`manifest_dirs`]）、1 ファイルの解釈（[`parse_candidate`]）、
//!   同一 `plugin_id` の重複解決（[`resolve_duplicates`]）。
//! - **action**: ディレクトリを読んで上の計算に流す [`scan`]。ファイル数は数個なので同期で読む。
//!
//! 重複解決の規則: `endpoint-file` が実在する方を優先し、同条件なら `mtime` が新しい方（spec 04 は両条件を
//! 挙げるだけで順序を決めていない。順序は VP 側の判断で、壊れた / 古い endpoint を指す方を後回しにする）。
//! lnx の `manifest_output_paths` は非 Sandbox の既定起動で XDG と App Group の両方を出力先にする（書き出しは
//! ベストエフォート）ので、同じ plugin が 2 か所に並ぶことがある。

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use lnx_client::protocol::MACOS_APP_GROUP;
use lnx_client::rpeek::PluginManifest;

/// `<config>/rpeek-plugins/*.kdl` のサブディレクトリ名（`vp_paths::vp_config_dir()` の下）。
pub(crate) const XDG_PLUGIN_SUBDIR: &str = "rpeek-plugins";
/// macOS App Group 共有ディレクトリ内のサブディレクトリ名。
pub(crate) const APP_GROUP_PLUGIN_SUBDIR: &str = "vp-rpeek";

/// 発見できた 1 つのマニフェストと、その出どころ。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ManifestCandidate {
    pub manifest: PluginManifest,
    /// 読んだ `.kdl` のパス（表示・デバッグ用）。
    pub source: PathBuf,
    /// `.kdl` の更新時刻。取れなければ `None`（重複解決では最も古い扱い）。
    pub mtime: Option<SystemTime>,
    /// マニフェストの `endpoint-file` が実在するか（読んだ時点）。
    pub endpoint_exists: bool,
}

/// 1 回の走査結果。壊れたマニフェストは捨てずに理由を残す（UI の空状態で見せる）。
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct DiscoveryReport {
    /// `plugin_id` 昇順・重複解決済み。
    pub plugins: Vec<ManifestCandidate>,
    pub errors: Vec<(PathBuf, String)>,
}

/// 走査するディレクトリ（優先度順。重複解決は順序に依らない）。
///
/// `config_dir` は `vp_paths::vp_config_dir()`（XDG と `VP_PROFILE` の規約はそちらが正本）。
/// `home` が取れない環境では App Group を見ない。
#[must_use]
pub(crate) fn manifest_dirs(config_dir: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = vec![config_dir.join(XDG_PLUGIN_SUBDIR)];
    if let Some(home) = home {
        dirs.push(
            home.join("Library/Group Containers")
                .join(MACOS_APP_GROUP)
                .join(APP_GROUP_PLUGIN_SUBDIR),
        );
    }
    dirs
}

/// 1 ファイル分の KDL を候補にする。`endpoint_exists` は I/O を外から差し込む。
pub(crate) fn parse_candidate(
    text: &str,
    source: PathBuf,
    mtime: Option<SystemTime>,
    endpoint_exists: impl Fn(&Path) -> bool,
) -> Result<ManifestCandidate, String> {
    let manifest = PluginManifest::from_kdl(text).map_err(|e| e.to_string())?;
    let endpoint_exists = endpoint_exists(&manifest.endpoint_file);
    Ok(ManifestCandidate {
        manifest,
        source,
        mtime,
        endpoint_exists,
    })
}

/// `a` を `b` より優先するか（endpoint 実在 → mtime 新しい → パスの辞書順で決定的に）。
fn prefers(a: &ManifestCandidate, b: &ManifestCandidate) -> bool {
    (a.endpoint_exists, a.mtime, std::cmp::Reverse(&a.source))
        > (b.endpoint_exists, b.mtime, std::cmp::Reverse(&b.source))
}

/// 同一 `plugin_id` の候補を 1 つに絞り、`plugin_id` 昇順で返す。
#[must_use]
pub(crate) fn resolve_duplicates(candidates: Vec<ManifestCandidate>) -> Vec<ManifestCandidate> {
    let mut by_id: std::collections::BTreeMap<String, ManifestCandidate> =
        std::collections::BTreeMap::new();
    for cand in candidates {
        match by_id.get(&cand.manifest.plugin_id) {
            Some(existing) if !prefers(&cand, existing) => {}
            _ => {
                by_id.insert(cand.manifest.plugin_id.clone(), cand);
            }
        }
    }
    by_id.into_values().collect()
}

/// `dirs` の `*.kdl` を読み、重複解決まで行う（action）。存在しないディレクトリは黙って飛ばす。
pub(crate) fn scan(dirs: &[PathBuf]) -> DiscoveryReport {
    let mut candidates = Vec::new();
    let mut errors = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "kdl") && p.is_file())
            .collect();
        paths.sort();
        for path in paths {
            let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
            let parsed = std::fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|text| parse_candidate(&text, path.clone(), mtime, Path::is_file));
            match parsed {
                Ok(cand) => candidates.push(cand),
                Err(err) => errors.push((path, err)),
            }
        }
    }
    DiscoveryReport {
        plugins: resolve_duplicates(candidates),
        errors,
    }
}

/// 既定の走査（`vp_paths` の config と `$HOME`）。
pub(crate) fn scan_default() -> DiscoveryReport {
    let home = dirs::home_dir();
    scan(&manifest_dirs(&vp_paths::vp_config_dir(), home.as_deref()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn kdl(id: &str, endpoint: &str) -> String {
        format!(
            "plugin \"{id}\" title=\"T-{id}\" icon=\"plugs-connected\" shortcut=\"cmd-shift-d\" protocol-version=1 {{\n    endpoint-file \"{endpoint}\"\n    channel \"vp-rpeek\"\n    host-slot \"vp.midi_navigation\"\n}}\n"
        )
    }

    fn cand(
        id: &str,
        src: &str,
        endpoint_exists: bool,
        mtime_secs: Option<u64>,
    ) -> ManifestCandidate {
        parse_candidate(
            &kdl(id, &format!("/tmp/{src}/endpoint.json")),
            PathBuf::from(src),
            mtime_secs.map(|s| SystemTime::UNIX_EPOCH + Duration::from_secs(s)),
            |_| endpoint_exists,
        )
        .unwrap()
    }

    #[test]
    fn manifest_dirs_follow_vp_config_dir_and_app_group() {
        let dirs = manifest_dirs(Path::new("/x/.config/vp-dev"), Some(Path::new("/Users/a")));
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/x/.config/vp-dev/rpeek-plugins"),
                PathBuf::from(
                    "/Users/a/Library/Group Containers/3EQKG4B352.tech.anycreative.lnx/vp-rpeek"
                ),
            ]
        );
        assert_eq!(manifest_dirs(Path::new("/c/vp"), None).len(), 1);
    }

    #[test]
    fn duplicate_prefers_existing_endpoint_over_newer_mtime() {
        let resolved = resolve_duplicates(vec![
            cand("lnx", "new-missing", false, Some(200)),
            cand("lnx", "old-present", true, Some(100)),
        ]);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].source, PathBuf::from("old-present"));
    }

    #[test]
    fn duplicate_with_same_endpoint_state_prefers_newer_mtime_regardless_of_order() {
        for order in [[0, 1], [1, 0]] {
            let pool = [
                cand("lnx", "older", true, Some(100)),
                cand("lnx", "newer", true, Some(200)),
            ];
            let resolved = resolve_duplicates(order.iter().map(|&i| pool[i].clone()).collect());
            assert_eq!(resolved[0].source, PathBuf::from("newer"));
        }
        // mtime が取れない方は最も古い扱い
        let resolved = resolve_duplicates(vec![
            cand("lnx", "unknown", false, None),
            cand("lnx", "known", false, Some(1)),
        ]);
        assert_eq!(resolved[0].source, PathBuf::from("known"));
    }

    #[test]
    fn distinct_plugins_are_kept_and_sorted_by_id() {
        let resolved = resolve_duplicates(vec![
            cand("zeta", "z", true, Some(1)),
            cand("lnx", "l", true, Some(1)),
        ]);
        let ids: Vec<&str> = resolved
            .iter()
            .map(|c| c.manifest.plugin_id.as_str())
            .collect();
        assert_eq!(ids, ["lnx", "zeta"]);
    }

    #[test]
    fn invalid_kdl_is_reported_without_dropping_valid_neighbours() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("rpeek-plugins");
        std::fs::create_dir_all(&dir).unwrap();
        let endpoint = tmp.path().join("endpoint.json");
        std::fs::write(&endpoint, b"{}").unwrap();
        std::fs::write(dir.join("lnx.kdl"), kdl("lnx", endpoint.to_str().unwrap())).unwrap();
        std::fs::write(dir.join("broken.kdl"), "plugin \"x\" {{{ not kdl").unwrap();
        // 相対 endpoint-file は validate で弾かれる
        std::fs::write(
            dir.join("relative.kdl"),
            kdl("rel", "relative/endpoint.json"),
        )
        .unwrap();
        std::fs::write(dir.join("notes.txt"), "ignored").unwrap();

        let report = scan(&[dir.clone(), tmp.path().join("missing-dir")]);
        assert_eq!(report.plugins.len(), 1);
        assert_eq!(report.plugins[0].manifest.plugin_id, "lnx");
        assert!(report.plugins[0].endpoint_exists);
        let mut bad: Vec<String> = report
            .errors
            .iter()
            .map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        bad.sort();
        assert_eq!(bad, ["broken.kdl", "relative.kdl"]);
    }

    #[test]
    fn real_world_manifest_shape_parses() {
        let text = "plugin \"lnx\" title=\"Lnx\" icon=\"plugs-connected\" shortcut=\"cmd-shift-d\" protocol-version=1 {\n    endpoint-file \"/Users/alice/Library/Application Support/tech.anycreative.lnx-server/endpoint.json\"\n    channel \"vp-rpeek\"\n    host-slot \"vp.midi_navigation\"\n}\n";
        let c = parse_candidate(text, PathBuf::from("lnx.kdl"), None, |_| false).unwrap();
        assert_eq!(c.manifest.title, "Lnx");
        assert_eq!(c.manifest.shortcut.as_deref(), Some("cmd-shift-d"));
        assert_eq!(c.manifest.host_slots, ["vp.midi_navigation"]);
    }
}
