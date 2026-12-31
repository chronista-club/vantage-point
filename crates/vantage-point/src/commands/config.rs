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

const SETTABLE_KEYS: [(&str, KeyKind, &str); 7] = [
    (
        "log-level",
        KeyKind::Str,
        "ログ詳細度（trace|debug|info|warn|error）。空文字で未設定に戻す。反映には daemon 再起動が要る",
    ),
    (
        "idle-timeout-minutes",
        KeyKind::Uint,
        "アイドルとみなすまでの分数（既定 15）。now-line の「⏸N分」と engine 停止の両方に効く",
    ),
    (
        "default-agent",
        KeyKind::Str,
        "新しい lane の既定 agent（claude | codex | agy | grok）。空文字で未設定に戻す",
    ),
    (
        "default-model",
        KeyKind::Str,
        "既定 agent の、新しい lane / session での model（engine 別の既定プロファイルの model）。⚠️ その agent が model を受け付ける場合のみ設定できる",
    ),
    (
        "new-pane-order",
        KeyKind::List,
        "右 rail の + メニューと設定の表の engine の並び（カンマ区切り。例: agy,claude,shell。書かなかった engine は既定順で後ろに続く）。空文字で既定順。daemon 再起動不要",
    ),
    (
        "new-pane-hidden",
        KeyKind::SlotList,
        "右 rail の + メニューから隠す枠（engine/mode をカンマ区切り。mode は tui=Console / gui=Chat。例: codex/gui,grok/tui）。空文字で全部出す。daemon 再起動不要",
    ),
    (
        "quick-pane",
        KeyKind::Slot,
        "⌘D（非 Mac は Ctrl+Shift+D）で active lane に追加する枠（例: shell/tui）。none で割り当てなし、空文字で既定（shell/tui）。daemon 再起動不要",
    ),
];

#[derive(Debug, Clone, Copy, PartialEq)]
enum KeyKind {
    Str,
    Uint,
    /// カンマ区切りの文字列。
    List,
    /// `engine/mode` 1 つ（または `none`）。
    Slot,
    /// `engine/mode` のカンマ区切り。
    SlotList,
}

fn wire_field_of(key: &str) -> Option<(&'static str, KeyKind)> {
    match key {
        "log-level" => Some(("log_level", KeyKind::Str)),
        "idle-timeout-minutes" => Some(("idle_timeout_minutes", KeyKind::Uint)),
        "default-agent" => Some(("default_agent", KeyKind::Str)),
        "default-model" => Some(("default_model", KeyKind::Str)),
        "new-pane-order" => Some(("new_pane_order", KeyKind::List)),
        "new-pane-hidden" => Some(("new_pane_hidden", KeyKind::SlotList)),
        "quick-pane" => Some(("quick_pane", KeyKind::Slot)),
        _ => None,
    }
}

/// `engine/mode` を wire の `{ engine, mode }` へ。中身の妥当性（存在する engine か等）は daemon が判定する。
fn wire_slot(raw: &str) -> Result<serde_json::Value> {
    let (engine, mode) = raw
        .trim()
        .split_once('/')
        .map(|(e, m)| (e.trim(), m.trim()))
        .filter(|(e, m)| !e.is_empty() && !m.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("engine/mode の形で指定してください（例: shell/tui）: {raw:?}")
        })?;
    Ok(serde_json::json!({ "engine": engine, "mode": mode }))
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
        KeyKind::Slot if v == crate::settings_file::QUICK_PANE_NONE => {
            Ok(serde_json::Value::String(v.to_string()))
        }
        KeyKind::Slot => wire_slot(v),
        KeyKind::List => Ok(serde_json::Value::Array(
            v.split(',')
                .map(|s| serde_json::Value::String(s.trim().to_string()))
                .collect(),
        )),
        KeyKind::SlotList => v
            .split(',')
            .map(wire_slot)
            .collect::<Result<Vec<_>>>()
            .map(serde_json::Value::Array),
    }
}

fn slot_text(v: &serde_json::Value) -> Option<String> {
    Some(format!(
        "{}/{}",
        v.get("engine")?.as_str()?,
        v.get("mode")?.as_str()?
    ))
}

/// 表示用の値。new-pane 系は daemon が実効値で返す `new_pane` から読む（既定もここで複製しない）。
fn display_value(key: &str, settings: &serde_json::Value) -> Option<String> {
    let np = settings.get("new_pane");
    match key {
        "new-pane-order" => {
            let order: Vec<&str> = np?
                .get("order")?
                .as_array()?
                .iter()
                .filter_map(|v| v.as_str())
                .collect();
            Some(order.join(","))
        }
        "new-pane-hidden" => {
            let hidden: Vec<String> = np?
                .get("hidden")?
                .as_array()?
                .iter()
                .filter_map(slot_text)
                .collect();
            (!hidden.is_empty()).then(|| hidden.join(","))
        }
        "quick-pane" => {
            let np = np?;
            if np.get("quick_default").and_then(|v| v.as_bool()) == Some(true) {
                return None;
            }
            Some(np.get("quick").and_then(slot_text).unwrap_or_else(|| {
                format!("{}（割り当てなし）", crate::settings_file::QUICK_PANE_NONE)
            }))
        }
        _ => wire_field_of(key)
            .and_then(|(f, _)| settings.get(f))
            .map(|v| match v.as_str() {
                Some(s) => s.to_string(),
                None => v.to_string(),
            }),
    }
}

/// daemon の再起動なしで反映される key（+ メニューは次の展開から、開いている GUI の ⌘D は次の health poll で追随）。
fn applies_without_restart(key: &str) -> bool {
    matches!(key, "new-pane-order" | "new-pane-hidden" | "quick-pane")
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
        ConfigCommands::Set { key, .. } => {
            let (field, value) = target.expect("Set なら上で解決済み");
            let settings = client
                .settings_set(serde_json::json!({ field: value }))
                .await?;
            print_settings(&settings);
            if !applies_without_restart(&key) {
                println!();
                println!("⚠️ 反映には daemon の再起動が要ります: vp daemon restart");
            }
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
        match display_value(key, settings) {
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

    #[test]
    fn slot_values_become_wire_objects() {
        assert_eq!(
            wire_value(KeyKind::Slot, " shell/tui ").unwrap(),
            serde_json::json!({ "engine": "shell", "mode": "tui" })
        );
        assert_eq!(
            wire_value(KeyKind::Slot, "none").unwrap(),
            serde_json::json!("none")
        );
        assert_eq!(
            wire_value(KeyKind::Slot, "").unwrap(),
            serde_json::json!("")
        );
        assert!(wire_value(KeyKind::Slot, "shell").is_err());
        assert_eq!(
            wire_value(KeyKind::SlotList, "codex/gui, grok/tui").unwrap(),
            serde_json::json!([
                { "engine": "codex", "mode": "gui" },
                { "engine": "grok", "mode": "tui" }
            ])
        );
        assert_eq!(
            wire_value(KeyKind::SlotList, "").unwrap(),
            serde_json::json!("")
        );
        assert!(wire_value(KeyKind::SlotList, "codex/gui,").is_err());
        assert_eq!(
            wire_value(KeyKind::List, "agy, shell").unwrap(),
            serde_json::json!(["agy", "shell"])
        );
        assert_eq!(
            wire_value(KeyKind::List, "").unwrap(),
            serde_json::json!("")
        );
    }

    #[test]
    fn new_pane_display_reads_the_effective_values() {
        let settings = serde_json::json!({
            "new_pane": {
                "hidden": [{ "engine": "codex", "mode": "gui" }],
                "quick": null,
                "quick_default": false
            }
        });
        assert_eq!(
            display_value("new-pane-hidden", &settings).as_deref(),
            Some("codex/gui")
        );
        assert_eq!(
            display_value("quick-pane", &settings).as_deref(),
            Some("none（割り当てなし）")
        );
        let unset = serde_json::json!({
            "new_pane": { "hidden": [], "quick": { "engine": "shell", "mode": "tui" }, "quick_default": true }
        });
        assert_eq!(display_value("new-pane-hidden", &unset), None);
        assert_eq!(
            display_value("quick-pane", &unset),
            None,
            "未設定は (未設定) と出す"
        );
    }
}
