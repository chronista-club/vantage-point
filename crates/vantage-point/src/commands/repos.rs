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
    /// Lanes サイドバー `ATLASES` への昇格（repos.kdl の `atlas` 属性、Git commit 不要）
    ///
    /// `<atlas>` を渡すと昇格、`--off` で `.vp.kdl` に Atlas があっても解除、`--inherit` で
    /// ローカル設定を消して `.vp.kdl` の `creo { atlas }` に戻す。どれも無ければ現在の設定を表示。
    Atlas {
        /// repo の path
        path: String,
        /// Atlas の ID・表示名・path slug（大小文字は区別しない）
        atlas: Option<String>,
        /// `.vp.kdl` に Atlas があっても昇格しない
        #[arg(long, conflicts_with_all = ["atlas", "inherit"])]
        off: bool,
        /// ローカル設定を消して `.vp.kdl` の `creo { atlas }` に従う
        #[arg(long, conflicts_with_all = ["atlas", "off"])]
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
            atlas,
            off,
            inherit,
        } => {
            let path = resolve_dir(Some(path))?;
            match atlas_command_value(atlas.as_deref(), off, inherit) {
                None => {
                    let list = client.repos_list().await?;
                    let raw = list
                        .iter()
                        .find(|p| p.get("path").and_then(|v| v.as_str()) == Some(path.as_str()))
                        .ok_or_else(|| anyhow::anyhow!("未登録の repo です: {}", path))?
                        .get("atlas")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    println!("{}", describe_atlas_override(raw.as_deref()));
                }
                Some(value) => {
                    client.repos_set_atlas(&path, value).await?;
                    println!("{}: {}", path, describe_atlas_override(value));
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

/// `vp repos atlas` の引数 → daemon に渡す値（calculation）。外側の `None` = 表示だけ。
fn atlas_command_value(atlas: Option<&str>, off: bool, inherit: bool) -> Option<Option<&str>> {
    if inherit {
        Some(None)
    } else if off {
        Some(Some(""))
    } else {
        atlas.map(Some)
    }
}

/// ローカル設定の運び形を人向けの 1 行にする（calculation）。
fn describe_atlas_override(raw: Option<&str>) -> String {
    match crate::repos_file::AtlasOverride::from_raw(raw) {
        crate::repos_file::AtlasOverride::Inherit => {
            "atlas: (.vp.kdl の creo { atlas } に従う)".to_string()
        }
        crate::repos_file::AtlasOverride::OptOut => {
            "atlas: (解除 — ATLASES に昇格しない)".to_string()
        }
        crate::repos_file::AtlasOverride::Promote(spec) => format!("atlas: {spec}"),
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
    fn atlas_command_value_maps_flags_to_three_states() {
        assert_eq!(atlas_command_value(None, false, false), None, "表示だけ");
        assert_eq!(
            atlas_command_value(Some("creo"), false, false),
            Some(Some("creo"))
        );
        assert_eq!(atlas_command_value(None, true, false), Some(Some("")));
        assert_eq!(atlas_command_value(None, false, true), Some(None));
    }

    #[test]
    fn describe_atlas_override_names_each_state() {
        assert!(describe_atlas_override(None).contains(".vp.kdl"));
        assert!(describe_atlas_override(Some("")).contains("解除"));
        assert_eq!(describe_atlas_override(Some("creo")), "atlas: creo");
    }
}
