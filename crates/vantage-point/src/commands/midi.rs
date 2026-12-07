//! `vp midi` コマンドの実行ロジック
//!
//! 機材の使用権は lnx-server が SSOT。CLI は daemon 経由で lnx の状態を読み・切り替え、
//! Luau スクリプトと nanoKONTROL2 の SysEx 設定を扱う（物理 CoreMIDI ポートは直接開かない）。

use anyhow::Result;
use clap::Subcommand;

/// MIDI サブコマンド
#[derive(Subcommand)]
pub enum MidiCommands {
    /// 機材ごとの所有者・使用設定を JSON で表示
    Devices,
    /// 機材の使用を切り替える（vp midi devices で見た revision が必要）
    Use {
        device: String,
        #[arg(value_parser = ["on", "off"])]
        state: String,
        #[arg(long)]
        revision: u64,
        /// 別アプリからの切り替えを明示的に許可
        #[arg(long)]
        takeover: bool,
    },
    /// KORG nanoKONTROL2 の LNX 経由設定（KORG Kontrol Editor 不要）
    #[command(subcommand)]
    Nanokontrol(NanoKontrolCommands),
    /// Luau MIDI スクリプトの一覧・書き出し・構文チェック
    Scripts(ScriptsArgs),
}

/// KORG nanoKONTROL2 サブコマンド（すべて daemon の LNX 仮想ポート経由で実行）
#[derive(Subcommand)]
pub enum NanoKontrolCommands {
    /// 現在の Scene Common Parameters（Global Ch / Control Mode / LED Mode）を読み出す
    Status,
    /// LED Mode を external / internal に安全に書き換える（バックアップ + readback 検証つき）
    LedMode {
        #[arg(value_parser = ["external", "internal"])]
        mode: String,
    },
}

/// `vp midi scripts` 引数（サブコマンド省略時は list）
#[derive(clap::Args)]
pub struct ScriptsArgs {
    #[command(subcommand)]
    pub command: Option<ScriptsCommands>,
}

/// `vp midi scripts` サブコマンド
#[derive(Subcommand)]
pub enum ScriptsCommands {
    /// 設定ディレクトリと認識済み Luau スクリプトの状態一覧を表示
    List,
    /// 同梱ビルトインスクリプト（既定 nanokontrol2）を ~/.config/vp/midi/ へ書き出す
    Eject {
        /// ビルトイン名（既定: nanokontrol2）
        #[arg(default_value = "nanokontrol2")]
        name: String,
        /// 既存ファイルがある場合に上書きする
        #[arg(long)]
        force: bool,
    },
    /// 指定した .luau ファイルまたはスクリプト名をサンドボックスで構文・ロード検証する
    Check {
        /// ファイルパス、またはスクリプト名（例: nanokontrol2 / zenith2）
        target: String,
    },
}

/// `vp midi` を実行
pub fn execute(cmd: MidiCommands) -> Result<()> {
    match cmd {
        MidiCommands::Devices => midi_use_command(serde_json::json!({})),
        MidiCommands::Use {
            device,
            state,
            revision,
            takeover,
        } => midi_use_command(serde_json::json!({"set": {
            "gear_id": device, "enabled": state == "on", "expected_revision": revision, "takeover": takeover
        }})),
        MidiCommands::Nanokontrol(nk_cmd) => execute_nanokontrol(nk_cmd),
        MidiCommands::Scripts(args) => execute_scripts(args),
    }
}

/// `vp midi nanokontrol` — daemon の LNX 仮想ポート経由で KORG SysEx を実行する。
fn execute_nanokontrol(cmd: NanoKontrolCommands) -> Result<()> {
    let payload = match &cmd {
        NanoKontrolCommands::Status => serde_json::json!({ "op": "status" }),
        NanoKontrolCommands::LedMode { mode } => {
            serde_json::json!({ "op": "led_mode", "mode": mode })
        }
    };
    let response = std::thread::spawn(move || -> Result<serde_json::Value> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let client = crate::daemon::client::DaemonControlClient::connect(
                    vp_paths::default_daemon_port(),
                    1,
                )
                .await?;
                client.midi_nanokontrol(payload).await
            })
    })
    .join()
    .map_err(|_| anyhow::anyhow!("nanoKONTROL2 SysEx request thread failed"))??;

    match cmd {
        NanoKontrolCommands::Status => {
            let ch = response
                .get("global_channel")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let ctrl = response
                .get("control_mode")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let led = response
                .get("led_mode")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            println!("nanoKONTROL2 Scene Status (via LNX):");
            println!("  Global MIDI Ch : {} (raw={})", ch + 1, ch);
            println!(
                "  Control Mode   : {}",
                if ctrl == 0 {
                    "CC Mode (0)".into()
                } else {
                    format!("mode({ctrl})")
                }
            );
            println!("  LED Mode       : {led}");
        }
        NanoKontrolCommands::LedMode { .. } => {
            let msg = response
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("完了しました");
            let backup = response
                .get("backup_path")
                .and_then(|v| v.as_str())
                .unwrap_or("-");
            let prev = response
                .get("previous")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            let curr = response
                .get("current")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown");
            println!("nanoKONTROL2: {msg}");
            println!("  LED Mode : {prev} -> {curr}");
            println!("  Backup   : {backup}");
        }
    }
    Ok(())
}

/// `vp midi scripts` の実行。
fn execute_scripts(args: ScriptsArgs) -> Result<()> {
    let dir = vp_midi_script::default_scripts_dir();
    match args.command.unwrap_or(ScriptsCommands::List) {
        ScriptsCommands::List => {
            // daemon が稼働していれば実行時エラーも含めた状態を取得、不在時はローカル解決へフォールバック
            let from_daemon = std::thread::spawn(move || -> Result<serde_json::Value> {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(async {
                        let client = crate::daemon::client::DaemonControlClient::connect(
                            vp_paths::default_daemon_port(),
                            1,
                        )
                        .await?;
                        client.midi_use(serde_json::json!({})).await
                    })
            })
            .join()
            .ok()
            .and_then(|r| r.ok());

            let (scripts_dir, summaries): (String, Vec<vp_midi_script::ScriptStatusSummary>) =
                if let Some(resp) = from_daemon
                    && let Some(arr) = resp.get("scripts")
                    && let Ok(parsed) = serde_json::from_value::<
                        Vec<vp_midi_script::ScriptStatusSummary>,
                    >(arr.clone())
                {
                    let d = resp
                        .get("scripts_dir")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned)
                        .unwrap_or_else(|| dir.display().to_string());
                    (d, parsed)
                } else {
                    let mut host = vp_midi_script::MidiScriptHost::new(dir.clone());
                    (dir.display().to_string(), host.status_summaries(&[]))
                };

            println!("MIDI Scripts dir: {scripts_dir}");
            if summaries.is_empty() {
                println!("  (スクリプトはありません)");
            } else {
                for s in summaries {
                    let src = match s.source {
                        vp_midi_script::ScriptSourceKind::User => "user",
                        vp_midi_script::ScriptSourceKind::Builtin => "builtin",
                    };
                    let status = match s.error {
                        Some(err) => format!("ERROR: {err}"),
                        None => "ok".to_string(),
                    };
                    println!("  {:<16} [{:<7}] {}  ({})", s.gear_id, src, s.path, status);
                }
            }
            Ok(())
        }
        ScriptsCommands::Eject { name, force } => {
            let dest = vp_midi_script::eject_builtin(&dir, &name, force)
                .map_err(|e| anyhow::anyhow!(e))?;
            println!("書き出しました: {}", dest.display());
            println!(
                "編集後に `vp midi scripts check {}` で検証できます。",
                dest.display()
            );
            Ok(())
        }
        ScriptsCommands::Check { target } => {
            let checked = check_script_target(&dir, &target)?;
            println!("OK: {checked}");
            Ok(())
        }
    }
}

/// ファイルパスまたはスクリプト名を解決し、`vp-midi-script` のサンドボックスで構文・ロード検証する。
fn check_script_target(scripts_dir: &std::path::Path, target: &str) -> Result<String> {
    let as_path = std::path::Path::new(target);
    let has_sep = target.contains('/') || target.contains('\\');
    if as_path.is_file() || has_sep {
        let source = std::fs::read_to_string(as_path)
            .map_err(|e| anyhow::anyhow!("スクリプトを読み込めません ({target}): {e}"))?;
        let chunk = format!("@{target}");
        vp_midi_script::check_script_source(&chunk, &source)
            .map_err(|e| anyhow::anyhow!("チェック失敗 ({target}): {e}"))?;
        return Ok(target.to_string());
    }
    if target.ends_with(".luau") {
        let in_dir = scripts_dir.join(target);
        if in_dir.parent() == Some(scripts_dir) && in_dir.is_file() {
            let source = std::fs::read_to_string(&in_dir).map_err(|e| {
                anyhow::anyhow!("スクリプトを読み込めません ({}): {e}", in_dir.display())
            })?;
            let chunk = format!("@{}", in_dir.display());
            vp_midi_script::check_script_source(&chunk, &source)
                .map_err(|e| anyhow::anyhow!("チェック失敗 ({}): {e}", in_dir.display()))?;
            return Ok(in_dir.display().to_string());
        }
    }
    let stem = target.strip_suffix(".luau").unwrap_or(target);

    let Some(resolved) = vp_midi_script::resolve_script(scripts_dir, stem, stem) else {
        anyhow::bail!(
            "スクリプトが見つかりません: '{target}'（検索先: {}）",
            scripts_dir.display()
        );
    };
    let display = resolved.display_path();
    let (chunk_name, source) = match resolved.location {
        vp_midi_script::ScriptLocation::User(path) => {
            let text = std::fs::read_to_string(&path).map_err(|e| {
                anyhow::anyhow!("スクリプトを読み込めません ({}): {e}", path.display())
            })?;
            (format!("@{}", path.display()), text)
        }
        vp_midi_script::ScriptLocation::Builtin { name, source } => {
            (format!("@builtin:{name}.luau"), source.to_string())
        }
    };
    vp_midi_script::check_script_source(&chunk_name, &source)
        .map_err(|e| anyhow::anyhow!("チェック失敗 ({display}): {e}"))?;
    Ok(display)
}

/// `vp midi devices` / `vp midi use` — daemon の `devices/midi-use` を呼び、lnx の状態を JSON で表示する。
fn midi_use_command(payload: serde_json::Value) -> Result<()> {
    let response = std::thread::spawn(move || -> Result<serde_json::Value> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let client = crate::daemon::client::DaemonControlClient::connect(
                    vp_paths::default_daemon_port(),
                    1,
                )
                .await?;
                client.midi_use(payload).await
            })
    })
    .join()
    .map_err(|_| anyhow::anyhow!("MIDI request thread failed"))??;
    println!("{}", serde_json::to_string_pretty(&response)?);
    Ok(())
}

#[cfg(test)]
mod midi_use_cli_tests {
    use super::*;
    use clap::Parser;
    #[derive(Parser)]
    struct Args {
        #[command(subcommand)]
        command: MidiCommands,
    }
    #[test]
    fn per_device_change_requires_observed_revision_and_explicit_takeover() {
        assert!(Args::try_parse_from(["midi", "use", "roto", "on"]).is_err());
        let parsed =
            Args::try_parse_from(["midi", "use", "roto", "on", "--revision", "3", "--takeover"])
                .unwrap();
        assert!(
            matches!(parsed.command, MidiCommands::Use { device, state, revision: 3, takeover: true } if device == "roto" && state == "on")
        );
        let parsed =
            Args::try_parse_from(["midi", "use", "roto", "off", "--revision", "4"]).unwrap();
        assert!(matches!(
            parsed.command,
            MidiCommands::Use {
                revision: 4,
                takeover: false,
                ..
            }
        ));
    }

    #[test]
    fn nanokontrol_and_scripts_subcommands_parse_and_check_validates_luau() {
        let parsed = Args::try_parse_from(["midi", "nanokontrol", "status"]).unwrap();
        assert!(matches!(
            parsed.command,
            MidiCommands::Nanokontrol(NanoKontrolCommands::Status)
        ));

        let parsed = Args::try_parse_from(["midi", "nanokontrol", "led-mode", "external"]).unwrap();
        assert!(matches!(
            parsed.command,
            MidiCommands::Nanokontrol(NanoKontrolCommands::LedMode { ref mode }) if mode == "external"
        ));
        assert!(Args::try_parse_from(["midi", "nanokontrol", "led-mode", "bogus"]).is_err());

        // `vp midi scripts` (引数なし = list) / `eject` / `check`
        let parsed = Args::try_parse_from(["midi", "scripts"]).unwrap();
        assert!(matches!(
            parsed.command,
            MidiCommands::Scripts(ScriptsArgs { command: None })
        ));
        let parsed = Args::try_parse_from(["midi", "scripts", "eject", "--force"]).unwrap();
        assert!(matches!(
            parsed.command,
            MidiCommands::Scripts(ScriptsArgs {
                command: Some(ScriptsCommands::Eject { ref name, force: true })
            }) if name == "nanokontrol2"
        ));
        let parsed = Args::try_parse_from(["midi", "scripts", "check", "nanokontrol2"]).unwrap();
        assert!(matches!(
            parsed.command,
            MidiCommands::Scripts(ScriptsArgs {
                command: Some(ScriptsCommands::Check { ref target })
            }) if target == "nanokontrol2"
        ));

        // check_script_target の実動作検証（ビルトイン OK / 構文エラーで Err）
        let dir = tempfile::tempdir().unwrap();
        assert!(check_script_target(dir.path(), "nanokontrol2").is_ok());

        let bad_file = dir.path().join("broken.luau");
        std::fs::write(&bad_file, "function on_midi(\n  invalid syntax here").unwrap();
        let err = check_script_target(dir.path(), bad_file.to_str().unwrap()).unwrap_err();
        assert!(err.to_string().contains("broken.luau"), "{err}");
    }
}
