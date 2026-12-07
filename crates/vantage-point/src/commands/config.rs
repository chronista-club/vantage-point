use anyhow::Result;

use crate::config::Config;

pub fn execute(config: &Config) -> Result<()> {
    println!("Config file: {}", Config::config_path().display());
    println!();

    let (repos, source) = match fetch_repos_from_thedaemon() {
        Some(repos) => (repos, "daemon API"),
        None => {
            let repos: Vec<(String, String)> = config
                .repos
                .iter()
                .map(|p| (p.name.clone(), p.path.clone()))
                .collect();
            (repos, "repos.kdl (daemon offline)")
        }
    };

    println!("Source: {}", source);
    println!();

    if repos.is_empty() {
        println!("No repos registered.");
    } else {
        let running = fetch_running_processes();

        println!("Registered repos:");
        println!("  #  NAME                STATUS    PATH");
        println!("  ─  ────                ──────    ────");
        for (i, (name, path)) in repos.iter().enumerate() {
            let status = if running.iter().any(|r| r == path) {
                "●"
            } else {
                "○"
            };
            let path_display = if path.len() > 40 {
                format!("...{}", &path[path.len() - 37..])
            } else {
                path.clone()
            };
            println!("  {}  {:18}  {:>6}   {}", i + 1, name, status, path_display);
        }
        println!();
        println!("● = repo running, ○ = stopped");
    }

    Ok(())
}

fn fetch_repos_from_thedaemon() -> Option<Vec<(String, String)>> {
    crate::daemon_client::list_repos_blocking()
}

fn fetch_running_processes() -> Vec<String> {
    crate::daemon_client::list_processes_blocking()
        .unwrap_or_default()
        .iter()
        .filter_map(|p| p.get("repo_path")?.as_str().map(String::from))
        .collect()
}

const SETTABLE_KEYS: [(&str, KeyKind, &str); 4] = [
    (
        "log-level",
        KeyKind::Str,
        "ログ詳細度（trace|debug|info|warn|error）。空文字で未設定に戻す。反映には daemon 再起動が要る",
    ),
    (
        "idle-timeout-minutes",
        KeyKind::Uint,
        "アイドルとみなすまでの分数（既定 5）。now-line の「⏸N分」と engine 停止の両方に効く",
    ),
    (
        "default-agent",
        KeyKind::Str,
        "新しい lane の既定 agent（claude | codex | agy | grok）。空文字で未設定に戻す",
    ),
    (
        "default-model",
        KeyKind::Str,
        "新しい lane の既定 model。⚠️ その agent が model を受け付ける場合のみ設定できる",
    ),
];

#[derive(Debug, Clone, Copy, PartialEq)]
enum KeyKind {
    Str,
    Uint,
}

fn wire_field_of(key: &str) -> Option<(&'static str, KeyKind)> {
    match key {
        "log-level" => Some(("log_level", KeyKind::Str)),
        "idle-timeout-minutes" => Some(("idle_timeout_minutes", KeyKind::Uint)),
        "default-agent" => Some(("default_agent", KeyKind::Str)),
        "default-model" => Some(("default_model", KeyKind::Str)),
        _ => None,
    }
}

/// CLI の文字列値を wire に載せる JSON へ。**空文字は「未設定に戻す」**なので型に関係なく
/// 空文字のまま送る（daemon 側が消し方として解釈する）。
fn wire_value(kind: KeyKind, raw: &str) -> Result<serde_json::Value> {
    let v = raw.trim();
    if v.is_empty() {
        return Ok(serde_json::Value::String(String::new()));
    }
    match kind {
        KeyKind::Str => Ok(serde_json::Value::String(v.to_string())),
        KeyKind::Uint => v
            .parse::<u64>()
            .map(|n| serde_json::json!(n))
            .map_err(|_| anyhow::anyhow!("数値で指定してください: {raw:?}")),
    }
}

/// `vp config` の subcommand（user 設定 = 「好み」の層、doc 59）。
#[derive(clap::Subcommand, Debug)]
pub enum ConfigCommands {
    /// user 設定（settings.kdl）を表示
    Get,
    /// user 設定を書き換える（daemon が書く）
    Set {
        /// 設定 key（例: log-level）
        key: String,
        /// 値。**空文字を渡すと未設定に戻る**（= 組み込み既定に倒れる）
        value: String,
    },
}

// daemon は未知 field を無視するため、CLI で弾かないと typo が成功に見える。
fn resolve_key(key: &str) -> Result<(&'static str, KeyKind)> {
    wire_field_of(key).ok_or_else(|| {
        let known = SETTABLE_KEYS
            .iter()
            .map(|(k, _, _)| *k)
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::anyhow!("未知の設定 key: {key:?}（使えるのは: {known}）")
    })
}

pub async fn execute_settings(cmd: ConfigCommands) -> Result<()> {
    let target = match &cmd {
        ConfigCommands::Set { key, value } => {
            let (field, kind) = resolve_key(key)?;
            Some((field, wire_value(kind, value)?))
        }
        ConfigCommands::Get => None,
    };

    let client = crate::daemon::client::DaemonControlClient::connect(crate::cli::daemon_port(), 3)
        .await
        .map_err(|e| {
            anyhow::anyhow!(
                "daemon (port {}) に接続できません。 `vp daemon start` で起動してください: {}",
                crate::cli::daemon_port(),
                e
            )
        })?;

    match cmd {
        ConfigCommands::Get => {
            let settings = client.settings_get().await?;
            print_settings(&settings);
        }
        ConfigCommands::Set { .. } => {
            let (field, value) = target.expect("Set なら上で解決済み");
            let settings = client
                .settings_set(serde_json::json!({ field: value }))
                .await?;
            print_settings(&settings);
            println!();
            println!("⚠️ 反映には daemon の再起動が要ります: vp daemon restart");
        }
    }
    Ok(())
}

fn print_settings(settings: &serde_json::Value) {
    println!(
        "Settings file: {}",
        crate::settings_file::settings_file_path().display()
    );
    println!();
    for (key, _, help) in SETTABLE_KEYS {
        let value = wire_field_of(key)
            .and_then(|(f, _)| settings.get(f))
            .map(|v| match v.as_str() {
                Some(s) => s.to_string(),
                None => v.to_string(),
            });
        match value {
            Some(v) => println!("  {key} = {v}"),
            None => println!("  {key} = (未設定)"),
        }
        println!("      {help}");
    }
}

#[cfg(test)]
mod settings_tests {
    use super::*;

    #[test]
    fn known_key_resolves_to_wire_field() {
        assert_eq!(resolve_key("log-level").unwrap().0, "log_level");
    }

    #[test]
    fn unknown_key_is_rejected_with_the_list_of_valid_keys() {
        let err = resolve_key("log_level").unwrap_err().to_string();
        assert!(err.contains("log_level"), "打った key を出す: {err}");
        assert!(err.contains("log-level"), "正しい綴りを出す: {err}");
    }

    #[test]
    fn every_settable_key_resolves() {
        for (key, kind, _) in SETTABLE_KEYS {
            let resolved = wire_field_of(key).unwrap_or_else(|| panic!("解決できない key: {key}"));
            assert_eq!(resolved.1, kind, "型が食い違う key: {key}");
        }
    }
}
