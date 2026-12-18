use anyhow::Result;
use clap::Subcommand;

use crate::cli::daemon_port;
use crate::daemon::client::DaemonControlClient;

#[derive(Subcommand, Debug)]
pub enum ReposCommands {
    /// 登録 repo 一覧を表示
    #[command(alias = "ls")]
    List,
    /// repo を追加 (path は dir、 省略時は cwd)
    Add {
        /// 表示名
        name: String,
        /// repoディレクトリ (省略時は cwd)
        path: Option<String>,
    },
    /// repo を削除 (path で特定)
    #[command(alias = "rm")]
    Remove { path: String },
    /// repo 名を変更
    Rename { path: String, name: String },
    /// repo の repo 自動起動を有効化
    Enable { path: String },
    /// repo の repo 自動起動を無効化
    Disable { path: String },
    /// Lanes サイドバー `ATLASES` への所属（repos.kdl の `atlas` 属性、Git commit 不要）
    ///
    /// `<atlas>...` を並べると所属を一括設定（先頭 = Primary、`.vp.kdl` を完全に上書き）。
    /// `--add` / `--remove` / `--primary` は今の実効の所属を起点に 1 つずつ編集する。
    /// `--off` で `.vp.kdl` に Atlas があっても解除、`--inherit` でローカル設定を消して
    /// `.vp.kdl` の `creo { atlas }` に戻す。どれも無ければ現在の設定を表示。
    Atlas {
        /// repo の path
        path: String,
        /// Atlas の ID・表示名・path slug（大小文字は区別しない。複数なら先頭が Primary）
        #[arg(conflicts_with_all = ["add", "remove", "primary", "off", "inherit"])]
        atlases: Vec<String>,
        /// 実効の所属の末尾に Atlas を足す
        #[arg(long, value_name = "ATLAS", conflicts_with_all = ["remove", "primary", "off", "inherit"])]
        add: Option<String>,
        /// 実効の所属から Atlas を外す（0 件になれば解除）
        #[arg(long, value_name = "ATLAS", conflicts_with_all = ["add", "primary", "off", "inherit"])]
        remove: Option<String>,
        /// Atlas を先頭（Primary）にする（無ければ先頭に足す）
        #[arg(long, value_name = "ATLAS", conflicts_with_all = ["add", "remove", "off", "inherit"])]
        primary: Option<String>,
        /// `.vp.kdl` に Atlas があっても昇格しない
        #[arg(long, conflicts_with_all = ["add", "remove", "primary", "inherit"])]
        off: bool,
        /// ローカル設定を消して `.vp.kdl` の `creo { atlas }` に従う
        #[arg(long, conflicts_with_all = ["add", "remove", "primary", "off"])]
        inherit: bool,
    },
    /// 並び順を変更 (path を順に列挙)
    Reorder { paths: Vec<String> },
    /// repo を起動する (旧 `vp sp start`)
    ///
    /// doc 44 P1 (fold-in): repo は daemon プロセス内で動くため、これは子プロセスの
    /// spawn ではなく daemon の registry への登録。既に起動済みなら no-op。
    Start {
        /// repo 名 (`vp repos list` の名前)
        name: String,
    },
    /// repo を停止する (旧 `vp sp stop`)
    Stop {
        /// repo 名
        name: String,
    },
}

pub async fn execute(cmd: ReposCommands) -> Result<()> {
    let client = DaemonControlClient::connect(daemon_port(), 3)
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "daemon (port {}) に接続できません。 `vp daemon` で起動してください: {}",
                daemon_port(),
                e
            )
        })?;

    match cmd {
        ReposCommands::List => {
            let list = client.repos_list().await?;
            if list.is_empty() {
                println!("(登録 repo なし)");
            } else {
                for p in &list {
                    let name = p.get("name").and_then(|v| v.as_str()).unwrap_or("?");
                    let path = p.get("path").and_then(|v| v.as_str()).unwrap_or("?");
                    let enabled = p.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
                    let status = p
                        .get("process_status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let mark = if enabled { "●" } else { "○" };
                    let run = if status.eq_ignore_ascii_case("running") {
                        " [running]"
                    } else {
                        ""
                    };
                    println!("{} {}{}  {}", mark, name, run, path);
                }
            }
            Ok(())
        }
        ReposCommands::Add { name, path } => {
            let path = resolve_dir(path)?;
            client.repos_add(&name, &path).await?;
            println!("追加: {} → {}", name, path);
            Ok(())
        }
        ReposCommands::Remove { path } => {
            client.repos_remove(&path).await?;
            println!("削除: {}", path);
            Ok(())
        }
        ReposCommands::Rename { path, name } => {
            client.repos_rename(&path, &name).await?;
            println!("名称変更: {} → {}", path, name);
            Ok(())
        }
        ReposCommands::Enable { path } => {
            client.repos_set_enabled(&path, true).await?;
            println!("有効化: {}", path);
            Ok(())
        }
        ReposCommands::Disable { path } => {
            client.repos_set_enabled(&path, false).await?;
            println!("無効化: {}", path);
            Ok(())
        }
        ReposCommands::Atlas {
            path,
            atlases,
            add,
            remove,
            primary,
            off,
            inherit,
        } => {
            let path = resolve_dir(Some(path))?;
            let list = client.repos_list().await?;
            let current_raw = list
                .iter()
                .find(|p| p.get("path").and_then(|v| v.as_str()) == Some(path.as_str()))
                .ok_or_else(|| anyhow::anyhow!("未登録の repo です: {}", path))?
                .get("atlas")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let manifest = vp_paths::manifest::load_manifest_lenient(std::path::Path::new(&path))
                .map(|m| m.creo_atlases)
                .unwrap_or_default();
            match atlas_command_edit(atlases, add, remove, primary, off, inherit)? {
                None => {
                    println!(
                        "{}",
                        describe_atlas_override(current_raw.as_deref(), &manifest)
                    );
                }
                Some(edit) => {
                    let next = crate::repos_file::AtlasOverride::from_raw(current_raw.as_deref())
                        .apply(&manifest, edit)
                        .into_raw();
                    client.repos_set_atlas(&path, next.as_deref()).await?;
                    println!(
                        "{}: {}",
                        path,
                        describe_atlas_override(next.as_deref(), &manifest)
                    );
                }
            }
            Ok(())
        }
        ReposCommands::Reorder { paths } => {
            client.repos_reorder(&paths).await?;
            println!("並び替え: {} 件", paths.len());
            Ok(())
        }
        ReposCommands::Start { name } => {
            let resp = client.repos_start(&name).await?;
            let path = resp.get("path").and_then(|v| v.as_str()).unwrap_or("?");
            println!("起動: {} ({})", name, path);
            Ok(())
        }
        ReposCommands::Stop { name } => {
            client.repos_stop(&name).await?;
            println!("停止: {}", name);
            Ok(())
        }
    }
}

/// `vp repos atlas` の引数 → 1 操作（calculation）。`Ok(None)` = 表示だけ。
///
/// 位置引数は `repos.kdl` と同じくカンマ区切りも受ける（`a,b` = 2 つ）。`--add` / `--remove` / `--primary` は
/// 1 つの Atlas 指定なので、カンマ入りは弾く（Atlas 指定にカンマは使えない）。
fn atlas_command_edit(
    atlases: Vec<String>,
    add: Option<String>,
    remove: Option<String>,
    primary: Option<String>,
    off: bool,
    inherit: bool,
) -> Result<Option<crate::repos_file::AtlasEdit>> {
    use crate::repos_file::AtlasEdit;
    let single = |flag: &str, spec: String| -> Result<String> {
        if spec.contains(vp_paths::atlas_list::ATLAS_LIST_SEPARATOR) {
            anyhow::bail!(
                "--{flag} には Atlas を 1 つだけ指定してください（カンマは使えません）: {spec}"
            );
        }
        Ok(spec)
    };
    Ok(if inherit {
        Some(AtlasEdit::Inherit)
    } else if off {
        Some(AtlasEdit::Off)
    } else if let Some(spec) = add {
        Some(AtlasEdit::Add(single("add", spec)?))
    } else if let Some(spec) = remove {
        Some(AtlasEdit::Remove(single("remove", spec)?))
    } else if let Some(spec) = primary {
        Some(AtlasEdit::Primary(single("primary", spec)?))
    } else if !atlases.is_empty() {
        Some(AtlasEdit::Set(
            atlases
                .iter()
                .flat_map(|a| vp_paths::atlas_list::parse_atlas_list(a))
                .collect(),
        ))
    } else {
        None
    })
}

/// ローカル設定の運び形を人向けの 1 行にする（calculation）。継承中は `.vp.kdl` の実効の所属も添える。
fn describe_atlas_override(raw: Option<&str>, manifest: &[String]) -> String {
    use crate::repos_file::AtlasOverride;
    let list = |l: &[String]| -> String {
        match l.split_first() {
            None => String::new(),
            Some((primary, [])) => primary.clone(),
            Some((primary, rest)) => format!("{primary} (Primary), {}", rest.join(", ")),
        }
    };
    match AtlasOverride::from_raw(raw) {
        AtlasOverride::Inherit if manifest.is_empty() => {
            "atlas: (.vp.kdl の creo { atlas } に従う — 所属なし)".to_string()
        }
        AtlasOverride::Inherit => {
            format!(
                "atlas: (.vp.kdl の creo {{ atlas }} に従う) {}",
                list(manifest)
            )
        }
        AtlasOverride::OptOut => "atlas: (解除 — ATLASES に昇格しない)".to_string(),
        AtlasOverride::Promote(specs) => format!("atlas: {}", list(&specs)),
    }
}

// std の canonicalize は Windows で verbatim prefix を返し、永続値と spawn 引数に伝播する。
fn resolve_dir(path: Option<String>) -> Result<String> {
    let raw = match path {
        Some(p) => std::path::PathBuf::from(p),
        None => std::env::current_dir()?,
    };
    Ok(dunce::canonicalize(&raw)
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| raw.to_string_lossy().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_dir_has_no_verbatim_prefix() {
        let cwd = resolve_dir(None).expect("cwd");
        assert!(!cwd.starts_with(r"\\?\"), "verbatim prefix が付いた: {cwd}");

        let explicit = resolve_dir(Some(".".to_string())).expect("explicit");
        assert!(
            !explicit.starts_with(r"\\?\"),
            "verbatim prefix が付いた: {explicit}"
        );
    }

    #[test]
    fn atlas_command_edit_maps_args_to_one_edit() {
        use crate::repos_file::AtlasEdit;
        let none = || None::<String>;
        let edit = |a: Vec<String>,
                    add: Option<String>,
                    rm: Option<String>,
                    pr: Option<String>,
                    off: bool,
                    inherit: bool| {
            atlas_command_edit(a, add, rm, pr, off, inherit).expect("valid args")
        };
        assert_eq!(
            edit(vec![], none(), none(), none(), false, false),
            None,
            "表示だけ"
        );
        assert_eq!(
            edit(
                vec!["creo-memories".into(), "plugins".into()],
                none(),
                none(),
                none(),
                false,
                false
            ),
            Some(AtlasEdit::Set(vec![
                "creo-memories".into(),
                "plugins".into()
            ]))
        );
        assert_eq!(
            edit(vec![], Some("p".into()), none(), none(), false, false),
            Some(AtlasEdit::Add("p".into()))
        );
        assert_eq!(
            edit(vec![], none(), Some("p".into()), none(), false, false),
            Some(AtlasEdit::Remove("p".into()))
        );
        assert_eq!(
            edit(vec![], none(), none(), Some("p".into()), false, false),
            Some(AtlasEdit::Primary("p".into()))
        );
        assert_eq!(
            edit(vec![], none(), none(), none(), true, false),
            Some(AtlasEdit::Off)
        );
        assert_eq!(
            edit(vec![], none(), none(), none(), false, true),
            Some(AtlasEdit::Inherit)
        );
        assert_eq!(
            edit(
                vec!["creo, plugins".into(), "vp".into()],
                none(),
                none(),
                none(),
                false,
                false
            ),
            Some(AtlasEdit::Set(vec![
                "creo".into(),
                "plugins".into(),
                "vp".into()
            ])),
            "位置引数は repos.kdl と同じくカンマ区切りも受ける"
        );
        assert!(
            atlas_command_edit(vec![], Some("a,b".into()), None, None, false, false).is_err(),
            "--add は 1 つだけ（カンマ入りは弾く）"
        );
        assert!(atlas_command_edit(vec![], None, None, Some("a,b".into()), false, false).is_err());
    }

    #[test]
    fn atlas_command_args_conflict_with_each_other() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            cmd: ReposCommands,
        }
        let parse = |args: &[&str]| Cli::try_parse_from(args).map(|c| c.cmd);
        assert!(parse(&["vp", "atlas", "/r", "a", "b"]).is_ok());
        assert!(parse(&["vp", "atlas", "/r", "--add", "a"]).is_ok());
        assert!(parse(&["vp", "atlas", "/r", "a", "--add", "b"]).is_err());
        assert!(parse(&["vp", "atlas", "/r", "--add", "a", "--remove", "b"]).is_err());
        assert!(parse(&["vp", "atlas", "/r", "--off", "--inherit"]).is_err());
        assert!(parse(&["vp", "atlas", "/r", "--primary", "a", "--off"]).is_err());
    }

    #[test]
    fn describe_atlas_override_names_each_state() {
        assert!(describe_atlas_override(None, &[]).contains(".vp.kdl"));
        assert!(describe_atlas_override(None, &["vp".into()]).ends_with("vp"));
        assert!(describe_atlas_override(Some(""), &[]).contains("解除"));
        assert_eq!(describe_atlas_override(Some("creo"), &[]), "atlas: creo");
        assert_eq!(
            describe_atlas_override(Some("creo,plugins"), &["vp".into()]),
            "atlas: creo (Primary), plugins"
        );
    }
}
