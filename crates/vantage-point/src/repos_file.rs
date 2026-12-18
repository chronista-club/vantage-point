use std::path::PathBuf;

use anyhow::{Context, Result};
use club_kdl::{KdlDeserialize, KdlSerialize};

#[derive(Debug, Clone, Default, KdlDeserialize, KdlSerialize)]
#[kdl(name = "repo")]
pub struct RepoEntry {
    #[kdl(property)]
    pub name: String,
    #[kdl(property)]
    pub path: String,
    #[kdl(property)]
    pub enabled: Option<bool>,
    /// Lanes サイドバー `ATLASES` への昇格のローカル設定（Git commit 不要で試せる正本）。
    /// 属性なし = `.vp.kdl` の `creo { atlas }` に従う / `atlas="a,b"`（カンマ区切り、先頭 = Primary）=
    /// その Atlas 群に所属（`.vp.kdl` を完全に上書き）/ `atlas=""` = `.vp.kdl` に Atlas があっても明示的に
    /// 昇格を解除する。意味は [`AtlasOverride`]。
    #[kdl(property)]
    pub atlas: Option<String>,
}

impl RepoEntry {
    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

/// repo ごとの Atlas 昇格のローカル設定（data）。`repos.kdl` の `atlas` 属性・daemon の `repos/list`・
/// GUI はすべてこの 3 状態を `Option<String>` で運ぶ（`None` = 継承、`Some("")` = 解除、それ以外 = 昇格。
/// 複数所属はカンマ区切りで先頭 = Primary。解釈の正本は [`vp_paths::atlas_list`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtlasOverride {
    /// `.vp.kdl` の `creo { atlas }` に従う。
    Inherit,
    /// `.vp.kdl` に関係なく昇格しない。
    OptOut,
    /// この Atlas 指定（ID・表示名・path slug）の列で昇格する（先頭 = Primary、空にはならない）。
    /// `.vp.kdl` の所属を足し合わせず、完全に上書きする。
    Promote(Vec<String>),
}

/// `vp repos atlas` の 1 操作（data）。[`AtlasOverride::apply`] で次のローカル設定を計算する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtlasEdit {
    /// 列を一括で置き換える（空なら `--off` と同じ）。
    Set(Vec<String>),
    /// 実効の列の末尾に足す。
    Add(String),
    /// 実効の列から外す。0 件になれば解除。
    Remove(String),
    /// 先頭（Primary）へ昇格する。無ければ先頭に足す。
    Primary(String),
    /// `.vp.kdl` に Atlas があっても昇格しない。
    Off,
    /// ローカル設定を消して `.vp.kdl` に戻す。
    Inherit,
}

impl AtlasOverride {
    /// `Option<String>` の運び形から読む（カンマで分け、前後の空白・空要素・重複を落とす。何も残らなければ解除）。
    #[must_use]
    pub fn from_raw(raw: Option<&str>) -> Self {
        match raw {
            None => Self::Inherit,
            Some(raw) => Self::from_list(vp_paths::atlas_list::parse_atlas_list(raw)),
        }
    }

    /// 列から作る（正規化して空なら解除）。
    #[must_use]
    pub fn from_list<S: AsRef<str>>(list: impl IntoIterator<Item = S>) -> Self {
        let list = vp_paths::atlas_list::normalize_atlas_list(list);
        if list.is_empty() {
            Self::OptOut
        } else {
            Self::Promote(list)
        }
    }

    /// 運び形へ戻す。
    #[must_use]
    pub fn into_raw(self) -> Option<String> {
        match self {
            Self::Inherit => None,
            Self::OptOut => Some(String::new()),
            Self::Promote(list) => Some(vp_paths::atlas_list::join_atlas_list(&list)),
        }
    }

    /// 実効の所属列（`.vp.kdl` の列 `manifest` と合わせて決まる。先頭 = Primary）。
    #[must_use]
    pub fn effective(&self, manifest: &[String]) -> Vec<String> {
        match self {
            Self::Inherit => vp_paths::atlas_list::normalize_atlas_list(manifest),
            Self::OptOut => Vec::new(),
            Self::Promote(list) => list.clone(),
        }
    }

    /// 1 操作を当てた次のローカル設定（calculation）。`--add` / `--remove` / `--primary` は実効の列を起点にする。
    /// 列が空になったときは、`.vp.kdl` に Atlas があれば明示的な解除（`OptOut`）、無ければローカル設定ごと消す
    /// （`Inherit` — `repos.kdl` を素に戻す。実効は同じ「所属なし」）。
    #[must_use]
    pub fn apply(&self, manifest: &[String], edit: AtlasEdit) -> Self {
        use vp_paths::atlas_list::{with_atlas_added, with_atlas_primary, with_atlas_removed};
        let current = self.effective(manifest);
        let next = match edit {
            AtlasEdit::Inherit => return Self::Inherit,
            AtlasEdit::Off => return Self::OptOut,
            AtlasEdit::Set(list) => return Self::from_list(list),
            AtlasEdit::Add(spec) => with_atlas_added(&current, &spec),
            AtlasEdit::Remove(spec) => with_atlas_removed(&current, &spec),
            AtlasEdit::Primary(spec) => with_atlas_primary(&current, &spec),
        };
        if !next.is_empty() {
            Self::Promote(next)
        } else if vp_paths::atlas_list::normalize_atlas_list(manifest).is_empty() {
            Self::Inherit
        } else {
            Self::OptOut
        }
    }
}

#[derive(Debug, Clone, Default, KdlDeserialize, KdlSerialize)]
#[kdl(document)]
pub struct ReposFile {
    #[kdl(children, name = "repo")]
    pub repos: Vec<RepoEntry>,
}

pub fn repos_file_path() -> PathBuf {
    crate::config::config_dir().join("repos.kdl")
}

impl ReposFile {
    pub fn load() -> Result<Self> {
        let mut pf = Self::load_raw()?;
        pf.strip_verbatim_paths();
        Ok(pf)
    }

    /// repos.kdl を verbatim prefix の正規化なしで読み込む (`sync` の移行判定用)。
    fn load_raw() -> Result<Self> {
        let path = repos_file_path();
        if !path.exists() {
            return Ok(Self::default());
        }
        let content = std::fs::read_to_string(&path)
            .with_context(|| format!("repos.kdl 読み込み失敗: {}", path.display()))?;
        if content.trim().is_empty() {
            return Ok(Self::default());
        }
        club_kdl::from_str(&content)
            .with_context(|| format!("repos.kdl パース失敗: {}", path.display()))
    }

    // 旧 Windows が保存した verbatim prefix は、同じディレクトリの二重登録を生むため読取時に正規化する。
    fn strip_verbatim_paths(&mut self) -> bool {
        let mut changed = false;
        for p in &mut self.repos {
            let stripped = crate::config::strip_verbatim_prefix(&p.path);
            if stripped.len() != p.path.len() {
                p.path = stripped.to_string();
                changed = true;
            }
        }
        changed
    }

    pub fn to_kdl(&self) -> Result<String> {
        club_kdl::to_string_pretty(self).context("repos.kdl シリアライズ失敗")
    }

    pub fn from_kdl(s: &str) -> Result<Self> {
        if s.trim().is_empty() {
            return Ok(Self::default());
        }
        let mut pf: Self = club_kdl::from_str(s).context("repos.kdl パース失敗")?;
        pf.strip_verbatim_paths();
        Ok(pf)
    }

    #[cfg(test)]
    pub fn save(&self) -> Result<()> {
        Ok(())
    }

    /// repos.kdl に書き出す。 atomic write (temp → rename) で partial read を防ぐ。
    #[cfg(not(test))]
    pub fn save(&self) -> Result<()> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};

        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

        let path = repos_file_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("config dir 作成失敗: {}", parent.display()))?;
        }
        let body = club_kdl::to_string_pretty(self).context("repos.kdl シリアライズ失敗")?;

        // 固定 tmp 名では並行 save が rename 元を奪い合うため、PID と連番で分ける。
        let tmp = path.with_file_name(format!(
            "repos.kdl.{}.{}.tmp",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed),
        ));
        {
            let mut f = std::fs::File::create(&tmp)
                .with_context(|| format!("repos.kdl temp 作成失敗: {}", tmp.display()))?;
            f.write_all(body.as_bytes())
                .context("repos.kdl temp 書き込み失敗")?;
            f.sync_all().context("repos.kdl temp fsync 失敗")?;
        }
        if let Err(e) = std::fs::rename(&tmp, &path) {
            // rename にコケたら temp が残るので掃除 (leak 防止)。
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("repos.kdl rename 失敗: {}", path.display()));
        }
        Ok(())
    }
}

fn prune_ghosts_with<F: Fn(&str) -> bool>(pf: &mut ReposFile, dir_exists: F) -> Vec<String> {
    let mut removed = Vec::new();
    pf.repos.retain(|p| {
        if dir_exists(&p.path) {
            true
        } else {
            removed.push(p.name.clone());
            false
        }
    });
    removed
}

#[cfg(test)]
fn notify_daemon_reload() {}

#[cfg(not(test))]
fn notify_daemon_reload() {
    crate::daemon_client::notify_daemon_reload();
}

#[derive(Debug, Default)]
pub struct SyncOutcome {
    pub removed: Vec<String>,
}

impl SyncOutcome {
    pub fn changed(&self) -> bool {
        !self.removed.is_empty()
    }
}

impl ReposFile {
    pub fn sync() -> Result<SyncOutcome> {
        let mut pf = ReposFile::load_raw()?;

        let migrated = pf.strip_verbatim_paths();

        let outcome = SyncOutcome {
            removed: prune_ghosts_with(&mut pf, |path| std::path::Path::new(path).is_dir()),
        };

        if outcome.changed() || migrated {
            pf.save()?;
            notify_daemon_reload();
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_kdl_strips_verbatim_prefix() {
        let pf = ReposFile {
            repos: vec![
                RepoEntry {
                    name: "vantage-point".to_string(),
                    path: r"\\?\C:\Users\mito\repos\vantage-point".to_string(),
                    enabled: None,
                    atlas: None,
                },
                RepoEntry {
                    name: "on-share".to_string(),
                    path: r"\\?\UNC\server\share\proj".to_string(),
                    enabled: None,
                    atlas: None,
                },
            ],
        };
        let back = ReposFile::from_kdl(&pf.to_kdl().expect("serialize")).expect("parse");
        assert_eq!(back.repos[0].path, r"C:\Users\mito\repos\vantage-point");
        assert_eq!(back.repos[1].path, r"\\?\UNC\server\share\proj");
    }

    #[test]
    fn strip_verbatim_paths_reports_change() {
        let mut clean = ReposFile {
            repos: vec![RepoEntry {
                name: "vp".to_string(),
                path: "/Users/makoto/repos/vp".to_string(),
                enabled: None,
                atlas: None,
            }],
        };
        assert!(!clean.strip_verbatim_paths());

        let mut dirty = ReposFile {
            repos: vec![RepoEntry {
                name: "vp".to_string(),
                path: r"\\?\C:\vp".to_string(),
                enabled: None,
                atlas: None,
            }],
        };
        assert!(dirty.strip_verbatim_paths());
        assert_eq!(dirty.repos[0].path, r"C:\vp");
    }

    #[test]
    fn repos_file_round_trip() {
        let pf = ReposFile {
            repos: vec![
                RepoEntry {
                    name: "vantage-point".to_string(),
                    path: "/Users/makoto/repos/vantage-point".to_string(),
                    enabled: None,
                    atlas: None,
                },
                RepoEntry {
                    name: "creo-memories".to_string(),
                    path: "/Users/makoto/repos/creo-memories".to_string(),
                    enabled: Some(false),
                    atlas: None,
                },
            ],
        };
        let kdl = club_kdl::to_string_pretty(&pf).expect("serialize");
        let back: ReposFile = club_kdl::from_str(&kdl).expect("parse");
        assert_eq!(back.repos.len(), 2);
        assert_eq!(back.repos[0].name, "vantage-point");
        assert_eq!(back.repos[1].name, "creo-memories");
        assert_eq!(back.repos[1].path, "/Users/makoto/repos/creo-memories");
        assert!(back.repos[0].is_enabled());
        assert!(!back.repos[1].is_enabled());
    }

    fn compat_sample() -> ReposFile {
        ReposFile {
            repos: vec![
                RepoEntry {
                    name: "vantage-point".into(),
                    path: "/Users/makoto/repos/vantage-point".into(),
                    enabled: None,
                    atlas: None,
                },
                RepoEntry {
                    name: "creo \"memories\"".into(),
                    path: r"C:\Users\mako\repos\creo".into(),
                    enabled: Some(false),
                    atlas: None,
                },
                RepoEntry {
                    name: "日本語 repo".into(),
                    path: "/tmp/a b/tab\there".into(),
                    enabled: Some(true),
                    atlas: None,
                },
            ],
        }
    }

    fn assert_same_repos(got: &ReposFile, want: &ReposFile) {
        assert_eq!(got.repos.len(), want.repos.len());
        for (g, w) in got.repos.iter().zip(&want.repos) {
            assert_eq!((&g.name, &g.path, g.enabled), (&w.name, &w.path, w.enabled));
        }
    }

    // club-kdl 0.12.0 が書き出した互換性検証用の実物。
    const WRITTEN_BY_CLUB_KDL_012: &str = concat!(
        "repo name=vantage-point path=\"/Users/makoto/repos/vantage-point\" slot=0\n",
        "repo name=\"creo \\\"memories\\\"\" path=\"C:\\\\Users\\\\mako\\\\repos\\\\creo\" enabled=#false slot=3\n",
        "repo name=\"日本語 repo\" path=\"/tmp/a b/tab\\there\" enabled=#true\n",
    );

    const WRITTEN_NOW: &str = concat!(
        "repo name=vantage-point path=\"/Users/makoto/repos/vantage-point\"\n",
        "repo name=\"creo \\\"memories\\\"\" path=\"C:\\\\Users\\\\mako\\\\repos\\\\creo\" enabled=#false\n",
        "repo name=\"日本語 repo\" path=\"/tmp/a b/tab\\there\" enabled=#true\n",
    );

    #[test]
    fn reads_repos_kdl_written_by_club_kdl_012() {
        assert_same_repos(
            &ReposFile::from_kdl(WRITTEN_BY_CLUB_KDL_012).unwrap(),
            &compat_sample(),
        );
    }

    #[test]
    fn repos_kdl_output_matches_club_kdl_012() {
        assert_eq!(compat_sample().to_kdl().unwrap(), WRITTEN_NOW);
        assert_eq!(
            WRITTEN_NOW,
            WRITTEN_BY_CLUB_KDL_012
                .replace(" slot=0", "")
                .replace(" slot=3", ""),
            "0.12 版との差は slot の有無だけ"
        );
    }

    #[test]
    fn atlas_override_round_trips_through_repos_kdl() {
        let pf = ReposFile {
            repos: vec![
                RepoEntry {
                    name: "inherit".into(),
                    path: "/repos/a".into(),
                    ..Default::default()
                },
                RepoEntry {
                    name: "promoted".into(),
                    path: "/repos/b".into(),
                    atlas: Some("vantage-point".into()),
                    ..Default::default()
                },
                RepoEntry {
                    name: "opted-out".into(),
                    path: "/repos/c".into(),
                    atlas: Some(String::new()),
                    ..Default::default()
                },
                RepoEntry {
                    name: "multi".into(),
                    path: "/repos/d".into(),
                    atlas: Some("creo-memories,plugins".into()),
                    ..Default::default()
                },
            ],
        };
        let kdl = pf.to_kdl().unwrap();
        // 複数所属も 1 行形式のまま（カンマ区切りの 1 属性）
        assert!(
            kdl.lines()
                .any(|l| l.contains("/repos/d") && l.contains("creo-memories,plugins")),
            "{kdl}"
        );
        // 継承は属性を書かない（既存の repos.kdl の見た目を変えない）
        assert!(kdl.lines().next().is_some_and(|l| !l.contains("atlas")));
        assert!(kdl.contains("atlas=vantage-point") || kdl.contains("atlas=\"vantage-point\""));
        let back = ReposFile::from_kdl(&kdl).unwrap();
        assert_eq!(back.repos[0].atlas, None);
        assert_eq!(back.repos[1].atlas.as_deref(), Some("vantage-point"));
        assert_eq!(back.repos[2].atlas.as_deref(), Some(""));
        assert_eq!(
            back.repos[3].atlas.as_deref(),
            Some("creo-memories,plugins")
        );
    }

    #[test]
    fn atlas_override_from_raw_distinguishes_three_states() {
        assert_eq!(AtlasOverride::from_raw(None), AtlasOverride::Inherit);
        assert_eq!(AtlasOverride::from_raw(Some("")), AtlasOverride::OptOut);
        assert_eq!(AtlasOverride::from_raw(Some("  ")), AtlasOverride::OptOut);
        assert_eq!(AtlasOverride::from_raw(Some(" , ")), AtlasOverride::OptOut);
        assert_eq!(
            AtlasOverride::from_raw(Some(" creo ")),
            AtlasOverride::Promote(vec!["creo".into()])
        );
        for v in [
            AtlasOverride::Inherit,
            AtlasOverride::OptOut,
            AtlasOverride::Promote(vec!["x".into()]),
            AtlasOverride::Promote(vec!["creo-memories".into(), "plugins".into()]),
        ] {
            assert_eq!(AtlasOverride::from_raw(v.clone().into_raw().as_deref()), v);
        }
    }

    #[test]
    fn atlas_override_reads_comma_list_with_primary_first_and_dedup() {
        let v = AtlasOverride::from_raw(Some(" creo-memories, plugins ,Creo-Memories,"));
        assert_eq!(
            v,
            AtlasOverride::Promote(vec!["creo-memories".into(), "plugins".into()])
        );
        assert_eq!(v.into_raw().as_deref(), Some("creo-memories,plugins"));
    }

    #[test]
    fn atlas_override_effective_overrides_manifest_completely() {
        let manifest = vec!["vp".to_string(), "plugins".to_string()];
        assert_eq!(AtlasOverride::Inherit.effective(&manifest), manifest);
        assert!(AtlasOverride::OptOut.effective(&manifest).is_empty());
        assert_eq!(
            AtlasOverride::Promote(vec!["creo".into()]).effective(&manifest),
            vec!["creo"],
            "ローカル設定は .vp.kdl と足し合わせない"
        );
    }

    #[test]
    fn atlas_edit_add_remove_primary_start_from_the_effective_list() {
        let manifest = vec!["vp".to_string()];
        let inherit = AtlasOverride::Inherit;
        assert_eq!(
            inherit.apply(&manifest, AtlasEdit::Add("plugins".into())),
            AtlasOverride::Promote(vec!["vp".into(), "plugins".into()])
        );
        assert_eq!(
            inherit.apply(&manifest, AtlasEdit::Primary("plugins".into())),
            AtlasOverride::Promote(vec!["plugins".into(), "vp".into()])
        );
        let both = AtlasOverride::Promote(vec!["vp".into(), "plugins".into()]);
        assert_eq!(
            both.apply(&manifest, AtlasEdit::Remove("VP".into())),
            AtlasOverride::Promote(vec!["plugins".into()]),
            "Primary を外すと次が Primary に繰り上がる"
        );
        assert_eq!(
            both.apply(&manifest, AtlasEdit::Primary("plugins".into())),
            AtlasOverride::Promote(vec!["plugins".into(), "vp".into()])
        );
        assert_eq!(
            AtlasOverride::OptOut.apply(&manifest, AtlasEdit::Add("creo".into())),
            AtlasOverride::Promote(vec!["creo".into()])
        );
    }

    #[test]
    fn atlas_edit_removing_the_last_entry_opts_out_or_clears() {
        // .vp.kdl に Atlas がある → 明示的な解除
        assert_eq!(
            AtlasOverride::Inherit.apply(&["vp".to_string()], AtlasEdit::Remove("vp".into())),
            AtlasOverride::OptOut
        );
        // .vp.kdl に Atlas が無い → ローカル設定ごと消す（実効は同じ「所属なし」）
        assert_eq!(
            AtlasOverride::Promote(vec!["creo".into()])
                .apply(&[], AtlasEdit::Remove("creo".into())),
            AtlasOverride::Inherit
        );
    }

    #[test]
    fn atlas_edit_set_off_inherit() {
        let m = vec!["vp".to_string()];
        let cur = AtlasOverride::Promote(vec!["creo".into()]);
        assert_eq!(
            cur.apply(
                &m,
                AtlasEdit::Set(vec!["a".into(), " A ".into(), "b".into()])
            ),
            AtlasOverride::Promote(vec!["a".into(), "b".into()])
        );
        assert_eq!(cur.apply(&m, AtlasEdit::Set(vec![])), AtlasOverride::OptOut);
        assert_eq!(cur.apply(&m, AtlasEdit::Off), AtlasOverride::OptOut);
        assert_eq!(cur.apply(&m, AtlasEdit::Inherit), AtlasOverride::Inherit);
    }

    #[test]
    fn empty_repos_file_round_trip() {
        let pf = ReposFile::default();
        let kdl = club_kdl::to_string_pretty(&pf).expect("serialize");
        let back: ReposFile = club_kdl::from_str(&kdl).unwrap_or_default();
        assert_eq!(back.repos.len(), 0);
    }

    #[test]
    fn prune_ghosts_with_removes_only_nonexistent_dirs() {
        let mut pf = ReposFile {
            repos: vec![
                RepoEntry {
                    name: "alive-a".into(),
                    path: "/repos/a".into(),
                    enabled: None,
                    atlas: None,
                },
                RepoEntry {
                    name: "ghost".into(),
                    path: "/repos/gone".into(),
                    enabled: None,
                    atlas: None,
                },
                RepoEntry {
                    name: "alive-b".into(),
                    path: "/repos/b".into(),
                    enabled: None,
                    atlas: None,
                },
            ],
        };
        let removed = prune_ghosts_with(&mut pf, |path| path != "/repos/gone");
        assert_eq!(removed, vec!["ghost".to_string()]);
        assert_eq!(pf.repos.len(), 2);
        assert_eq!(pf.repos[0].name, "alive-a");
        assert_eq!(pf.repos[1].name, "alive-b");
    }

    #[test]
    fn prune_ghosts_with_keeps_all_when_all_exist() {
        let mut pf = ReposFile {
            repos: vec![RepoEntry {
                name: "a".into(),
                path: "/repos/a".into(),
                enabled: None,
                atlas: None,
            }],
        };
        let removed = prune_ghosts_with(&mut pf, |_| true);
        assert!(removed.is_empty());
        assert_eq!(pf.repos.len(), 1);
    }
}
