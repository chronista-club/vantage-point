//! `vp midi` コマンドの実行ロジック
//!
//! MIDI入力モニタリングとLPD8コントローラー設定を統合管理する。

use anyhow::Result;
use clap::Subcommand;

use crate::midi::lpd8_identity::Lpd8Model;

/// MIDI サブコマンド
#[derive(Subcommand)]
pub enum MidiCommands {
    /// MIDI入力モニタリング開始
    Monitor {
        /// 接続するMIDIポート番号
        #[arg(short, long)]
        port: Option<usize>,
        /// アクション送信先のdaemon ポート (PR-α-3 / VP-113 で 33000 → 32000 に変更、
        /// MidiCapability が machine 階層に移管済)。 旧 `--process-port` flag は alias 維持。
        #[arg(short = 'P', long, alias = "process-port", default_value = "32000")]
        daemon_port: u16,
    },
    /// 利用可能なMIDI入力ポート一覧
    Ports,
    /// VP が MIDI 機材を握るのをやめ、他アプリ（ladyland 等）へ譲る
    ///
    /// CoreMIDI の物理 port は単一 owner なので、daemon が握っている間は他アプリが同じ
    /// 機材を開けない。**この状態は daemon 再起動をまたいで保つ**（開発中に `app:swap` で
    /// daemon を入れ替えても port を奪い返さない）。戻すのは `vp midi on`。
    Off,
    /// VP が MIDI 機材を握り直す（`vp midi off` の対）
    On,
    /// 艦隊スイッチの状態を表示する（VP が握っているか / device 数）
    Status,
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
    /// LPD8コントローラー設定
    #[command(subcommand)]
    Lpd8(Lpd8Commands),
    /// X-Touch（MCU mode）操作
    #[command(subcommand)]
    Xtouch(XtouchCommands),
    /// ROTO-CONTROL 操作
    #[command(subcommand)]
    Roto(RotoCommands),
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

/// ROTO-CONTROL サブコマンド
#[derive(Subcommand)]
pub enum RotoCommands {
    /// 実機 smoke テスト（DAW_START → 8 track に名前+色 → 8 knob に parameter learn）
    Demo {
        /// MIDIポート名のパターン（部分一致。実機の CoreMIDI 名は "Roto-Control"）
        #[arg(long, default_value = "Roto")]
        port: String,
    },
    /// knob モーターを BPM 同期でアニメーションさせる（wave/pulse/chase/bounce の 4 パターン）
    Anim {
        /// MIDIポート名のパターン（部分一致）
        #[arg(long, default_value = "Roto")]
        port: String,
        /// テンポ
        #[arg(long, default_value = "120")]
        bpm: u16,
        /// 継続秒数
        #[arg(long, default_value = "32")]
        secs: u64,
    },
    /// 入力 watch（機材操作 → 論理 ControlEvent を表示、E2 input flow の smoke）
    Watch {
        /// MIDIポート名のパターン（部分一致）
        #[arg(long, default_value = "Roto")]
        port: String,
        /// 観察秒数
        #[arg(long, default_value = "30")]
        secs: u64,
    },
    /// handshake 観察（DAW_START を送り、ROTO からの応答 SysEx を hex で表示）
    Probe {
        /// MIDIポート名のパターン（部分一致）
        #[arg(long, default_value = "Roto")]
        port: String,
        /// 観察秒数
        #[arg(long, default_value = "5")]
        secs: u64,
    },
    /// B2: ROTO の ← / → で vp-app の active Lane を prev/next 切替（Unison-native）
    ///
    /// transport ◄ (CC36)=prev / ► (CC37)=next（or 右 button 0/1）。現 repo の local repo に
    /// QUIC 接続し、「lanes」channel で lane list を購読、`switch_lane` QUIC method で発火する。
    ///
    /// ⚠️ daemon 稼働中は DeviceRegistry 🧲 が ROTO を持続所有する（接続 + 自動再接続）ため、
    /// CoreMIDI 物理 port の単一 owner 制約により本コマンドは port 取得に失敗する。daemon を
    /// 起動していない場合の前景デバッグ用途として残す（loop body は daemon 版と共有）。
    Control {
        /// MIDIポート名のパターン（部分一致）
        #[arg(long, default_value = "Roto")]
        port: String,
        /// 接続先 daemon ポート（cross-project lane view の集約元）
        #[arg(long, default_value = "32000")]
        daemon_port: u16,
        /// 継続秒数
        #[arg(long, default_value = "600")]
        secs: u64,
    },
}

/// LPD8 サブコマンド
#[derive(Subcommand)]
pub enum Lpd8Commands {
    /// VP用設定をLPD8に書き込む
    Write {
        /// MIDIポート名のパターン（部分一致）
        #[arg(long, default_value = "LPD8")]
        port: String,
        /// 書き込み先プログラム番号（1-4）
        #[arg(short, long, default_value = "1", conflicts_with = "all")]
        program: u8,
        /// 4 program 全部に書く（mk2 のみ）
        #[arg(long)]
        all: bool,
    },
    /// アクティブプログラムを切り替える
    Switch {
        /// プログラム番号（1-4）
        program: u8,
        /// MIDIポート名のパターン
        #[arg(long, default_value = "LPD8")]
        port: String,
    },
    /// 利用可能なMIDI出力ポート一覧
    Ports,
    /// 実機 smoke テスト（DeviceProfile 経由で pad に lane 色を投影）
    Demo {
        /// MIDIポート名のパターン（部分一致）
        #[arg(long, default_value = "LPD8")]
        port: String,
    },
}

/// X-Touch サブコマンド
#[derive(Subcommand)]
pub enum XtouchCommands {
    /// 実機 smoke テスト（handshake → 8 strip に名前+色 → フェーダー階段）
    Demo {
        /// MIDIポート名のパターン（部分一致）
        #[arg(long, default_value = "X-Touch")]
        port: String,
    },
    /// モーターフェーダーを波打たせる（連続送信の throughput 検証兼用）
    Wave {
        /// MIDIポート名のパターン（部分一致）
        #[arg(long, default_value = "X-Touch")]
        port: String,
        /// 継続秒数
        #[arg(long, default_value = "20")]
        secs: u64,
    },
}

/// `vp midi` を実行
pub fn execute(cmd: MidiCommands) -> Result<()> {
    match cmd {
        MidiCommands::Monitor { port, daemon_port } => {
            let mut config = crate::midi::MidiConfig::default();
            config
                .note_actions
                .insert(36, crate::midi::MidiAction::OpenWebUI { port: None });
            config
                .note_actions
                .insert(37, crate::midi::MidiAction::CancelChat { port: None });
            config
                .note_actions
                .insert(38, crate::midi::MidiAction::ResetSession { port: None });

            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(crate::midi::run_midi_interactive(port, config, daemon_port))
        }
        MidiCommands::Ports => {
            crate::midi::print_ports();
            Ok(())
        }
        MidiCommands::Off => set_midi_switch(Some(false)),
        MidiCommands::On => set_midi_switch(Some(true)),
        MidiCommands::Status => set_midi_switch(None),
        MidiCommands::Devices => midi_use_command(serde_json::json!({})),
        MidiCommands::Use {
            device,
            state,
            revision,
            takeover,
        } => midi_use_command(serde_json::json!({"set": {
            "gear_id": device, "enabled": state == "on", "expected_revision": revision, "takeover": takeover
        }})),
        MidiCommands::Lpd8(lpd8_cmd) => execute_lpd8(lpd8_cmd),
        MidiCommands::Xtouch(xtouch_cmd) => execute_xtouch(xtouch_cmd),
        MidiCommands::Roto(roto_cmd) => execute_roto(roto_cmd),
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

/// 艦隊スイッチ（`vp midi off|on|status`）— VP が MIDI 機材を握るか、他アプリへ譲るか。
///
/// `enabled = None` は読むだけ（status）。
///
/// ## daemon 不在のときも「効く」
///
/// port を実際に離せるのは daemon だけだが、**スイッチの永続値は file が持つ**ので、
/// daemon が止まっていても書ける（次に起動した daemon がそれを見て握らない）。
/// 「daemon が居ないから設定できません」は user から見て理不尽なので、その場合も
/// 保存だけは通し、**何が起きたかを言葉で分ける**（握っているものは無い、と伝える）。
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

fn set_midi_switch(enabled: Option<bool>) -> Result<()> {
    use crate::daemon_client::MidiSwitchCall;
    match (enabled, crate::daemon_client::midi_switch_blocking(enabled)) {
        // daemon が応じた = 実際に port の握り直し / 解放まで済んでいる
        (_, MidiSwitchCall::Applied(resp)) => {
            let on = resp
                .get("enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let devices = resp.get("devices").and_then(|v| v.as_u64()).unwrap_or(0);
            let state = if on {
                "ON  (VP が握っている)"
            } else {
                "OFF (他アプリへ譲っている)"
            };
            println!("MIDI  {state}   device {devices} 台");
            if !on {
                println!("      戻すには `vp midi on`");
            }
            Ok(())
        }
        // daemon 不在で status → 保存値だけが言えること。**推測で「握っている」と言わない**
        (None, MidiSwitchCall::DaemonAbsent) => {
            let saved = crate::devices::load_midi_enabled();
            let state = if saved { "ON" } else { "OFF" };
            println!("MIDI  {state} (保存値)   daemon 停止中 — 今は誰も握っていません");
            Ok(())
        }
        // daemon 不在で切替 → file だけ書く（次の daemon 起動から効く）
        (Some(v), MidiSwitchCall::DaemonAbsent) => {
            crate::devices::save_midi_enabled(v);
            let state = if v { "ON" } else { "OFF" };
            println!("MIDI  {state} を保存しました（daemon 停止中 — 次の起動から効きます）");
            Ok(())
        }
        // ⚠️ daemon は居るが応じない（版ズレ = このスイッチを知らない daemon / midi 無し build）。
        // **まだ握られている**ので「離れました」と読める言い方をしない。保存はして次回に備える。
        (v, MidiSwitchCall::DaemonRefused(err)) => {
            if let Some(v) = v {
                crate::devices::save_midi_enabled(v);
            }
            eprintln!("daemon がこのスイッチに応じませんでした: {err}");
            eprintln!("  → 稼働中の daemon はまだ MIDI を握っています。");
            eprintln!(
                "     daemon がこの版より古い可能性があります（`vp daemon restart` で入れ替わります）。"
            );
            if v.is_some() {
                eprintln!("  → 設定自体は保存したので、次に起動した daemon から効きます。");
            }
            Ok(())
        }
    }
}

/// ROTO との MIDI 接続一式（受信 connection は drop すると切れるため保持して返す）
#[allow(clippy::type_complexity)]
fn roto_open(
    port: &str,
) -> Result<(
    midir::MidiInputConnection<()>,
    std::sync::mpsc::Receiver<Vec<u8>>,
    midir::MidiOutputConnection,
    String,
)> {
    let mut midi_in = midir::MidiInput::new("vp-midi-roto")?;
    midi_in.ignore(midir::Ignore::None);
    let in_ports = midi_in.ports();
    let in_port = in_ports
        .iter()
        .find(|p| {
            midi_in
                .port_name(p)
                .map(|name| name.contains(port))
                .unwrap_or(false)
        })
        .ok_or_else(|| anyhow::anyhow!("No MIDI input port matching '{}'", port))?;
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    let conn_in = midi_in
        .connect(
            in_port,
            "vp-roto",
            move |_timestamp, bytes, _| {
                let _ = tx.send(bytes.to_vec());
            },
            (),
        )
        .map_err(|e| anyhow::anyhow!("MIDI input connect failed: {}", e))?;
    let (conn_out, port_name) = crate::midi::open_output(Some(port))?;
    Ok((conn_in, rx, conn_out, port_name))
}

/// ROTO からのメッセージへの定型応答（keepalive）。
/// hello (02 0A 02) → ping + meter threshold、0A 0C → 0A 0D（Bitwig 拡張準拠）。
/// 応答した場合 true を返す。
pub(crate) fn roto_autorespond(
    bytes: &[u8],
    conn_out: &mut midir::MidiOutputConnection,
) -> Result<bool> {
    const HELLO: [u8; 8] = [0xF0, 0x00, 0x22, 0x03, 0x02, 0x0A, 0x02, 0xF7];
    const QUERY_0C: [u8; 8] = [0xF0, 0x00, 0x22, 0x03, 0x02, 0x0A, 0x0C, 0xF7];
    const METER_THRESHOLD: [u8; 10] = [0xF0, 0x00, 0x22, 0x03, 0x02, 0x0C, 0x0B, 0x2F, 0x73, 0xF7];
    if bytes == HELLO {
        conn_out.send(&crate::gear_profile::roto::ping())?;
        conn_out.send(&METER_THRESHOLD)?;
        return Ok(true);
    }
    if bytes == QUERY_0C {
        conn_out.send(&[0xF0, 0x00, 0x22, 0x03, 0x02, 0x0A, 0x0D, 0xF7])?;
        return Ok(true);
    }
    Ok(false)
}

/// ROTO 受信 SysEx を人間可読ラベルに解読する（decompile の `handleRotoUpdate`
/// dispatch 準拠）。`F0 00 22 03 02 <type> <cmd> ...` の (type, cmd) を操作名に対応づける。
/// SysEx でなければ `None`。左キーの nav/mode 操作はここで識別する。
fn roto_sysex_label(bytes: &[u8]) -> Option<String> {
    if !bytes.starts_with(&[0xF0, 0x00, 0x22, 0x03, 0x02]) || bytes.len() < 7 {
        return None;
    }
    let (ty, cmd) = (bytes[5], bytes[6]);
    let arg = bytes.get(7).copied().unwrap_or(0);
    // 注意: 0A 02 (hello) / 0A 0C (query) は watch では roto_autorespond が
    // 先行キャッチして届かない。テーブルは仕様書としての完全性のため両者も載せる
    let label = match (ty, cmd) {
        (0x0A, 0x02) => "general: hello/keepalive".into(),
        (0x0A, 0x06) => "general: track offset".into(),
        (0x0A, 0x09) => format!(
            "general: selectTrack (knob {} 触れ → track 選択)",
            bytes.get(8).copied().unwrap_or(0)
        ),
        (0x0A, 0x0A) => "general: transport mode へ切替".into(),
        (0x0A, 0x0C) => "general: query (→ 0D 応答)".into(),
        (0x0A, 0x0E) => "general: firmware version 通知".into(),
        (0x0A, 0x14) => "general: plugin param page (prev)".into(),
        (0x0A, 0x15) => "general: plugin param page (next)".into(),
        (0x0B, 0x01) => "plugin: plugin mode へ".into(),
        (0x0B, 0x04) => "plugin: bank navigate".into(),
        (0x0B, 0x07) => "plugin: select plugin".into(),
        (0x0B, 0x09) => "plugin: learn mode toggle".into(),
        (0x0B, 0x0B) => "plugin: activate parameter".into(),
        (0x0B, 0x0C) => "plugin: activate plugin".into(),
        (0x0B, 0x0D) => "plugin: lock device".into(),
        (0x0B, 0x10) => "plugin: select remote page".into(),
        (0x0B, 0x11) => "plugin: confirm learned".into(),
        (0x0B, 0x12) => "plugin: toggle remote page".into(),
        (0x0C, 0x01) => "mixer: update (keepalive)".into(),
        (0x0C, 0x02) => format!("mixer: track control = {}", arg),
        (0x0C, 0x05) => format!("mixer: master control = {}", arg),
        (0x0C, 0x06) => "mixer: focus track toggle".into(),
        _ => format!("? type={:02X} cmd={:02X}", ty, cmd),
    };
    Some(label)
}

/// ROTO-CONTROL サブコマンドを実行
fn execute_roto(cmd: RotoCommands) -> Result<()> {
    use crate::gear_profile::{GearProfile, ParamSpec, Rgb, roto::RotoProfile};
    use std::time::{Duration, Instant};

    // demo / anim 共通の虹 8 色（83 色パレットへの量子化を通る）
    let demo_colors = [
        Rgb::new(255, 0, 0),     // 赤
        Rgb::new(255, 128, 0),   // 橙
        Rgb::new(255, 255, 0),   // 黄
        Rgb::new(0, 255, 0),     // 緑
        Rgb::new(0, 255, 255),   // シアン
        Rgb::new(0, 0, 255),     // 青
        Rgb::new(160, 0, 255),   // 紫
        Rgb::new(255, 255, 255), // 白
    ];

    match cmd {
        RotoCommands::Demo { port } => {
            let (_conn_in, rx, mut conn_out, port_name) = roto_open(&port)?;

            let mut profile = RotoProfile::default();
            for msg in profile.handshake() {
                conn_out.send(&msg)?;
            }
            println!("DAW_START 送信（{}）→ hello 応答ループ開始", port_name);

            // projection メッセージを準備。track 表示の枠付きバッチ
            // （track 数 → offset → 更新 × N → end detail）は profile が組むので、
            // 8 track ぶん shadow を更新して最後のバッチだけ送る
            let mut projection = Vec::new();
            for (i, color) in demo_colors.iter().enumerate() {
                projection =
                    profile.project_track(i as u8, &format!("Lane {}", i + 1), *color, false);
            }
            // knob learn は track バッチの後に（値は 0/7〜7/7 の階段）
            for i in 0..8u8 {
                let spec = ParamSpec::continuous(format!("Param {}", i + 1), i as f32 / 7.0);
                projection.extend(profile.learn_parameter(i, &spec));
            }

            // hello に応答しつつ device の通知を観察。最初の hello 応答から
            // 1.5 秒後に projection を送り、その後も keepalive を続ける（計 15 秒）
            let start = Instant::now();
            let mut first_hello: Option<Instant> = None;
            let mut repoed = false;
            while start.elapsed() < Duration::from_secs(15) {
                if let Ok(bytes) = rx.recv_timeout(Duration::from_millis(100)) {
                    if roto_autorespond(&bytes, &mut conn_out)? {
                        if first_hello.is_none() {
                            println!("hello 受信 → ping + meter threshold で応答（以後毎回）");
                            first_hello = Some(Instant::now());
                        }
                    } else if bytes.first() == Some(&0xF0) {
                        // 定型応答対象外の SysEx = device 状態通知。観察用に表示
                        let hex: Vec<String> = bytes.iter().map(|b| format!("{:02X}", b)).collect();
                        println!("受信: {}", hex.join(" "));
                    }
                }
                if !repoed && first_hello.is_some_and(|t| t.elapsed() > Duration::from_millis(1500))
                {
                    for msg in &projection {
                        conn_out.send(msg)?;
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    println!(
                        "projection 送信（{} messages）— track 表示と knob learn を確認してください",
                        projection.len()
                    );
                    repoed = true;
                }
            }
            if first_hello.is_none() {
                println!("hello が来ませんでした — ROTO の mode / 接続を確認してください");
            }
            Ok(())
        }
        RotoCommands::Anim { port, bpm, secs } => {
            use crate::gear_profile::roto::knob_position;
            use std::f32::consts::{PI, TAU};

            let (_conn_in, rx, mut conn_out, port_name) = roto_open(&port)?;

            let profile_handshake = RotoProfile::default().handshake();
            for msg in profile_handshake {
                conn_out.send(&msg)?;
            }
            println!("DAW_START 送信（{}）→ 接続確立中...", port_name);

            // hello に応答しながら接続成立を待つ（最初の hello から 1.5 秒）
            let start = Instant::now();
            let mut first_hello: Option<Instant> = None;
            while start.elapsed() < Duration::from_secs(10) {
                if let Ok(bytes) = rx.recv_timeout(Duration::from_millis(100)) {
                    roto_autorespond(&bytes, &mut conn_out)?;
                    if first_hello.is_none() && bytes.first() == Some(&0xF0) {
                        first_hello = Some(Instant::now());
                    }
                }
                if first_hello.is_some_and(|t| t.elapsed() > Duration::from_millis(1500)) {
                    break;
                }
            }

            // 背景として track 表示（Lane 名 + 虹色）を乗せる
            let mut profile = RotoProfile::default();
            let mut backdrop = Vec::new();
            for (i, color) in demo_colors.iter().enumerate() {
                backdrop =
                    profile.project_track(i as u8, &format!("Lane {}", i + 1), *color, false);
            }
            for msg in &backdrop {
                conn_out.send(msg)?;
                std::thread::sleep(Duration::from_millis(1));
            }

            println!(
                "knob アニメーション開始: BPM {}、{} 秒（wave → pulse → chase → bounce を 8 拍ごとに切替）",
                bpm, secs
            );

            let beat_dur = 60.0 / bpm as f32;
            let pattern_names = ["WAVE", "PULSE", "CHASE", "BOUNCE"];
            let t0 = Instant::now();
            // 差分送信用 cache（knob: [hi, lo] × 8、button LED: 2 列 × 8）
            let mut last_sent = [[0xFFu8; 2]; 8];
            let mut last_button = [[0xFFu8; 8]; 2];
            let mut last_beat_index = usize::MAX;
            let mut last_pattern = usize::MAX;
            while t0.elapsed() < Duration::from_secs(secs) {
                // keepalive（hello / 0A 0C への応答を続けないと接続が切れる）
                while let Ok(bytes) = rx.try_recv() {
                    roto_autorespond(&bytes, &mut conn_out)?;
                }

                let beat = t0.elapsed().as_secs_f32() / beat_dur;
                let beat_index = beat as usize;
                let pattern = (beat_index / 8) % 4;
                let chase_pos = (beat * 2.0) as usize % 8; // 8 分音符の彗星位置

                // knob 値をパターンごとに計算（button の振付でも使う）
                let mut values = [0.0f32; 8];
                for (i, v) in values.iter_mut().enumerate() {
                    let k = i as f32;
                    *v = match pattern {
                        // wave: 1 小節（4 拍）で knob 列を一周する波
                        0 => 0.5 + 0.5 * (TAU * (beat / 4.0) - k * TAU / 8.0).sin(),
                        // pulse: 拍頭で全 knob が跳ねて 3 乗カーブで減衰
                        1 => (1.0 - beat.fract()).powi(3),
                        // chase: 8 分音符で彗星が一周（距離に応じた残光つき）
                        2 => {
                            let raw = (i as i32 - chase_pos as i32).unsigned_abs();
                            let dist = raw.min(8 - raw) as f32;
                            (1.0 - 0.35 * dist).max(0.05)
                        }
                        // bounce: 奇数/偶数 knob が 2 拍周期でシーソー
                        _ => {
                            0.5 + 0.45
                                * (TAU * beat / 2.0 + if i % 2 == 0 { 0.0 } else { PI }).sin()
                        }
                    };
                }

                // knob モーター（差分のみ）
                for (i, v) in values.iter().enumerate() {
                    let value = (16383.0 * v.clamp(0.0, 1.0)).round() as u16;
                    let hi_lo = [(value >> 7) as u8, (value & 0x7F) as u8];
                    if last_sent[i] != hi_lo {
                        for msg in knob_position(i as u8, *v) {
                            conn_out.send(&msg)?;
                        }
                        last_sent[i] = hi_lo;
                    }
                }

                // LCD: 毎拍 虹色を 1 つ回転、パターン切替時は表示名も切替
                if beat_index != last_beat_index {
                    let name_changed = pattern != last_pattern;
                    let mut batch = Vec::new();
                    for i in 0..8usize {
                        let color = demo_colors[(i + beat_index) % 8];
                        let name = if name_changed {
                            pattern_names[pattern].to_string()
                        } else {
                            format!("{} {}", pattern_names[pattern], i + 1)
                        };
                        batch = profile.project_track(i as u8, &name, color, false);
                    }
                    for msg in &batch {
                        conn_out.send(msg)?;
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    last_beat_index = beat_index;
                    last_pattern = pattern;
                }

                // button LED（CC 20–27 = 本体列 / 28–35 = transport 列、0 or 127）
                for (row, row_cache) in last_button.iter_mut().enumerate() {
                    for (i, cache) in row_cache.iter_mut().enumerate() {
                        let on = match pattern {
                            // wave: knob の山に追従（transport 列は谷）
                            0 => {
                                if row == 0 {
                                    values[i] > 0.6
                                } else {
                                    values[i] < 0.4
                                }
                            }
                            // pulse: 本体列は拍頭、transport 列は 8 分裏で点滅
                            1 => {
                                if row == 0 {
                                    beat.fract() < 0.25
                                } else {
                                    (beat * 2.0).fract() < 0.25
                                }
                            }
                            // chase: 彗星と対角の 2 点が追いかける
                            2 => {
                                if row == 0 {
                                    i == chase_pos
                                } else {
                                    i == 7 - chase_pos
                                }
                            }
                            // bounce: 奇偶 × 列で市松に交互
                            _ => (i + row) % 2 == ((beat / 2.0) as usize) % 2,
                        };
                        let v = if on { 127 } else { 0 };
                        if *cache != v {
                            let cc = if row == 0 { 20 } else { 28 } + i as u8;
                            conn_out.send(&[0xBF, cc, v])?;
                            *cache = v;
                        }
                    }
                }

                std::thread::sleep(Duration::from_millis(33)); // 約 30fps
            }

            // 終了: 全 knob を 0 に戻し、button LED を消灯
            for i in 0..8u8 {
                for msg in knob_position(i, 0.0) {
                    conn_out.send(&msg)?;
                }
                conn_out.send(&[0xBF, 20 + i, 0])?;
                conn_out.send(&[0xBF, 28 + i, 0])?;
            }
            std::thread::sleep(Duration::from_millis(100));
            println!("anim 終了（全 knob を 0 に戻しました）");
            Ok(())
        }
        RotoCommands::Watch { port, secs } => {
            use crate::gear_input::{GearInput, roto::RotoInput};

            let (_conn_in, rx, mut conn_out, port_name) = roto_open(&port)?;

            // 入力は接続成立後に来る。demo/anim と同じ handshake シーケンスを踏む
            let mut profile = RotoProfile::default();
            for msg in profile.handshake() {
                conn_out.send(&msg)?;
            }
            println!("DAW_START 送信（{}）→ 接続確立中...", port_name);

            // 接続成立後に送る projection を用意（track 表示 + 8 knob の learn）。
            // knob は learn で active になるまで入力 CC を送らない（ccInsBlocked）ため、
            // これを送って knob を起こさないと watch で何も拾えない（実機検証 2026-06-13）。
            let mut projection = Vec::new();
            for i in 0..8u8 {
                projection = profile.project_track(
                    i,
                    &format!("Lane {}", i + 1),
                    crate::gear_profile::Rgb::new(0, 200, 255),
                    false,
                );
            }
            for i in 0..8u8 {
                let spec = ParamSpec::continuous(format!("Param {}", i + 1), 0.5);
                projection.extend(profile.learn_parameter(i, &spec));
            }

            let start = Instant::now();
            let mut input = RotoInput::default();
            let mut event_count = 0usize;
            let mut activated = false;
            while start.elapsed() < Duration::from_secs(secs) {
                let Ok(bytes) = rx.recv_timeout(Duration::from_millis(100)) else {
                    continue;
                };
                // MIDI realtime（clock 0xF8 等の 1 byte system message）は無視
                if bytes.len() == 1 && bytes[0] >= 0xF8 {
                    continue;
                }
                // handshake/keepalive の SysEx は自動応答（接続を維持）
                if roto_autorespond(&bytes, &mut conn_out)? {
                    continue;
                }
                // 定型応答対象外の最初の SysEx（実機では firmware version 0A 0E が先着）で
                // projection を送って knob を起こす（learn しないと入力 CC が来ない）
                if !activated && bytes.first() == Some(&0xF0) {
                    activated = true;
                    for msg in &projection {
                        conn_out.send(msg)?;
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    println!(
                        "接続成立 + knob 起動 — ROTO の knob を回す / touch する / button を押すと ControlEvent が出ます"
                    );
                    continue;
                }
                // channel message を論理 ControlEvent へ
                if let Some(event) = input.parse(&bytes) {
                    event_count += 1;
                    println!("[{:>3}] {:?}", event_count, event);
                } else if let Some(label) = roto_sysex_label(&bytes) {
                    // 受信 SysEx をラベル解読（左キー nav/mode はここで識別）。
                    // mixer update (0C 01) は keepalive ノイズなので抑制
                    if !bytes.starts_with(&[0xF0, 0x00, 0x22, 0x03, 0x02, 0x0C, 0x01]) {
                        println!("      (sysex: {})", label);
                    }
                } else {
                    // SysEx 以外の未対応受信は生 hex で表示（実機の実 byte 確認用）
                    let hex: Vec<String> = bytes.iter().map(|b| format!("{:02X}", b)).collect();
                    println!("      raw: {}", hex.join(" "));
                }
            }
            println!("watch 終了（{} events）", event_count);
            Ok(())
        }
        RotoCommands::Probe { port, secs } => {
            use std::sync::mpsc;

            // 入力 port を pattern で解決（SysEx を観察するため ignore を解除する）
            let mut midi_in = midir::MidiInput::new("vp-midi-probe")?;
            midi_in.ignore(midir::Ignore::None);
            let in_ports = midi_in.ports();
            let in_port = in_ports
                .iter()
                .find(|p| {
                    midi_in
                        .port_name(p)
                        .map(|name| name.contains(&port))
                        .unwrap_or(false)
                })
                .ok_or_else(|| anyhow::anyhow!("No MIDI input port matching '{}'", port))?;

            let (tx, rx) = mpsc::channel::<Vec<u8>>();
            let _conn_in = midi_in
                .connect(
                    in_port,
                    "vp-roto-probe",
                    move |_timestamp, bytes, _| {
                        let _ = tx.send(bytes.to_vec());
                    },
                    (),
                )
                .map_err(|e| anyhow::anyhow!("MIDI input connect failed: {}", e))?;

            // DAW_START を送って応答を観察する（doc 20 §6/§10 残課題 2 の実機検証）
            let profile = RotoProfile::default();
            crate::midi::send_batch(Some(&port), &profile.handshake())?;
            println!("DAW_START 送信 → {} 秒間 受信を観察します...", secs);

            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
            let mut count = 0usize;
            while std::time::Instant::now() < deadline {
                if let Ok(bytes) = rx.recv_timeout(std::time::Duration::from_millis(200)) {
                    count += 1;
                    let hex: Vec<String> = bytes.iter().map(|b| format!("{:02X}", b)).collect();
                    println!("[{:>3}] {}", count, hex.join(" "));
                }
            }
            println!("受信 {} 件", count);
            Ok(())
        }
        RotoCommands::Control {
            port,
            daemon_port,
            secs,
        } => execute_roto_control(port, daemon_port, secs),
    }
}

/// ROTO MIDI を開き、入力 byte 列を **tokio mpsc** で渡す（async control loop 用、B2）。
/// `roto_open` の std mpsc 版に対し、midir の sync callback から `UnboundedSender::send`
/// （非 async・別スレッド可）で async ループへ bridge する。
#[allow(clippy::type_complexity)]
pub(crate) fn roto_open_async(
    port: &str,
) -> Result<(
    midir::MidiInputConnection<()>,
    tokio::sync::mpsc::UnboundedReceiver<Vec<u8>>,
    midir::MidiOutputConnection,
    String,
)> {
    let mut midi_in = midir::MidiInput::new("vp-midi-roto-control")?;
    midi_in.ignore(midir::Ignore::None);
    let in_ports = midi_in.ports();
    let in_port = in_ports
        .iter()
        .find(|p| {
            midi_in
                .port_name(p)
                .map(|name| name.contains(port))
                .unwrap_or(false)
        })
        .ok_or_else(|| anyhow::anyhow!("No MIDI input port matching '{}'", port))?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let conn_in = midi_in
        .connect(
            in_port,
            "vp-roto-control",
            move |_timestamp, bytes, _| {
                let _ = tx.send(bytes.to_vec());
            },
            (),
        )
        .map_err(|e| anyhow::anyhow!("MIDI input connect failed: {}", e))?;
    let (conn_out, port_name) = crate::midi::open_output(Some(port))?;
    let display_name = port_name
        .split_once(" | ")
        .map_or(port_name.as_str(), |(_, name)| name)
        .to_owned();
    Ok((conn_in, rx, conn_out, display_name))
}

/// local repo に Unison QUIC 接続（mcp.rs の connect_quic と同等、private 再実装）。
/// ⚠️ mcp.rs::connect_quic と trust_anchors を揃えること（PR-3 で SkipVerification →
/// InternalMeshKeypair に差し替え予定。mcp.rs を変えたらここも同期）。
pub(crate) async fn connect_quic_local(port: u16) -> Result<unison::ProtocolClient> {
    let addr = format!("[::1]:{}", port);
    let transport = unison::network::quic::QuicClient::builder()
        .trust_anchors(unison::network::TrustAnchors::SkipVerification)
        .build()
        .map_err(|e| anyhow::anyhow!("Unison client build: {}", e))?;
    let client = unison::ProtocolClient::new(transport);
    client
        .connect(&addr)
        .await
        .map_err(|e| anyhow::anyhow!("Unison connect {}: {}", addr, e))?;
    Ok(client)
}

/// cross-project view の 1 lane。daemon `list_all_lanes` の flat 化結果。
#[derive(Clone, PartialEq)]
pub(crate) struct RotoLane {
    /// switch_lane 送信先 repo path（daemon repo-proxy handshake の stable identifier）。
    /// L0 portless: repo port 直結は撤去、daemon が path_key に正規化して当該 repo へ forward する。
    pub(crate) repo_path: String,
    /// switch_lane payload の lane token（"root" or sub 名）
    pub(crate) token: String,
    /// LCD 表示用の compact ラベル（≤13 文字、repo + lane）
    pub(crate) label: String,
    /// 選択追跡の一意キー `"{repo_path}:{token}"`（repo 再起動で port が変わっても安定）
    pub(crate) key: String,
}

/// LCD 13 文字制約に収まる compact ラベルを作る。
/// repo を distinguish したいので repo 優先（8 文字）+ ":" + lane（4 文字）。
fn compact_lane_label(repo: &str, token: &str) -> String {
    let proj: String = repo.chars().take(8).collect();
    let lane: String = token.chars().take(4).collect();
    format!("{}:{}", proj, lane)
}

/// daemon `list_all_lanes` 応答（`{repos: [{repo_name, port, lanes:[LaneInfo]}]}`）を
/// flat な `Vec<RotoLane>` に変換。
///
/// **順序は server が決める** — server は repo_order (= sidebar 順) で repos を、
/// 各 repo 内は lane_registry 順 (= main 先頭 + sub 作成順) で lanes を送る。
/// client は再ソートせず、その順序をそのまま保つ（物理 controller の位置 = sidebar の位置）。
pub(crate) fn parse_node_lanes(v: &serde_json::Value) -> Vec<RotoLane> {
    let Some(repos) = v.get("repos").and_then(|p| p.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for p in repos {
        let Some(repo) = p.get("repo_name").and_then(|n| n.as_str()) else {
            continue;
        };
        // L0 portless: switch_lane は repo_path で daemon repo-proxy handshake する
        // （build_node_lanes が repo_path を emit、repo port には依存しない）。
        let Some(repo_path) = p.get("repo_path").and_then(|n| n.as_str()) else {
            continue;
        };
        let Some(lanes) = p.get("lanes").and_then(|l| l.as_array()) else {
            continue;
        };
        for lane in lanes {
            // doc 44 P2 のフラット化で `LaneKind` は撤去され、lane は `address.name` の
            // **1 本**で表される（開発起点は予約名 = `ROOT_LANE_NAME`）。
            //
            // ⚠️ 旧実装は `lane.get("kind")` を必須にしており、field が消えた後は
            // **全 lane が `continue` で捨てられて ROTO の cross-project 一覧が恒久的に空**
            // だった。emitter（`build_node_lanes`）は `LaneInfo` をそのまま serialize するので、
            // 型から field が消えても parser 側はコンパイラに怒られない
            // （「型フラット化の文字列取り残し」— JSON 直読みはコンパイラが黙る）。
            let Some(token) = lane
                .get("address")
                .and_then(|a| a.get("name"))
                .and_then(|n| n.as_str())
                .map(|s| s.to_string())
            else {
                continue;
            };
            out.push(RotoLane {
                label: compact_lane_label(repo, &token),
                key: format!("{}:{}", repo_path, token),
                repo_path: repo_path.to_string(),
                token,
            });
        }
    }
    out
}

/// lane 選択アクション。
#[derive(Clone, Copy)]
pub(crate) enum LaneNav {
    /// ◄ ページを前へ（8 lane 単位）
    PagePrev,
    /// ► ページを次へ（8 lane 単位）
    PageNext,
    /// track ボタンによる直接選択（0-7 = 現ページ内の slot index）。
    Direct(usize),
}

/// ROTO button index → LaneNav の解決。
///
/// MIX モードの track button 0-7 (CC20-27) = LCD 直下の物理ボタン → 現ページ内 Direct select。
/// transport ◄/► (CC36/37) = ページ送り（8 lane を超えるリストの切替）。
pub(crate) fn roto_lane_nav(index: u8) -> Option<LaneNav> {
    match index {
        0..=7 => Some(LaneNav::Direct(index as usize)),
        16 => Some(LaneNav::PagePrev),
        17 => Some(LaneNav::PageNext),
        _ => None,
    }
}

/// cross-project ROTO control: daemon (32000) から全 repo の Lane を集約し、
/// 8 slot LCD + paging で選択する（Unison-native）。
///
/// 設計: async control loop。`block_on` は最外 1 回のみ。midir(sync) → tokio mpsc bridge。
/// `select!` で MIDI 入力 / `list_all_lanes` poll を同時に await。
/// - track button 0-7 = 現ページ内の lane を選択 → 対象 repo に `switch_lane` を直接送る
/// - transport ◄/► (CC36/37) = ページ送り（8 lane を超えるリストの切替、view のみ）
///
/// switch_lane は repo scope のまま（各 repo の active lane は各 repo が保持）。ROTO は対象
/// lane の repo port へ QUIC で直接届ける（per-port channel を lazy cache）。daemon に
/// relay を足さない最小設計。
fn execute_roto_control(port: String, daemon_port: u16, secs: u64) -> Result<()> {
    use crate::commands::roto_control::{
        LoopExit, QuicLaneSource, QuicSwitchSink, RotoView, roto_control_loop,
    };
    use crate::gear_profile::{GearProfile, roto::RotoProfile};
    use std::time::Duration;

    let (_conn_in, mut midi_rx, mut conn_out, port_name) = roto_open_async(&port)?;

    // handshake（MIDI out、sync）— demo/anim/watch と同じ DAW_START シーケンス
    let mut profile = RotoProfile::default();
    for msg in profile.handshake() {
        conn_out.send(&msg)?;
    }
    println!(
        "DAW_START 送信（{}）→ daemon :{} に接続中（track button で選択 / ◄► でページ送り）",
        port_name, daemon_port
    );

    // CLI 版: self-heal は不要（secs 経過で終了）なので Bracket は被せず、
    // QuicLaneSource(daemon-repo QUIC) + QuicSwitchSink で shared loop を直接回す。
    // 通常の VP navigation は input-only MIDI mode。この明示的な CLI だけが DAW loop を使う。
    let rt = tokio::runtime::Runtime::new()?;
    let exit = rt.block_on(async move {
        // daemon(ProtocolClient) は daemon_ch を生かすため block 終端まで保持する。
        let daemon = connect_quic_local(daemon_port).await?;
        let daemon_ch = daemon
            .open_channel("daemon-repo")
            .await
            .map_err(|e| anyhow::anyhow!("open daemon-repo channel: {}", e))?;

        let mut lane_source = QuicLaneSource { daemon_ch };
        let mut switch = QuicSwitchSink::new();
        let mut view = RotoView::default();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        // CLI は self-heal しないので shutdown token は未使用のダミー。
        let shutdown = tokio_util::sync::CancellationToken::new();

        // CLI 前景 = feedback 注入路なし（sender を即 drop した dummy channel で arm を止める）
        let (_dummy_tx, mut dummy_feedback_rx) =
            tokio::sync::watch::channel::<Option<Vec<Vec<u8>>>>(None);
        drop(_dummy_tx);
        let exit = roto_control_loop(
            &mut profile,
            &mut midi_rx,
            &mut conn_out,
            &mut view,
            &mut lane_source,
            &mut switch,
            Some(deadline),
            shutdown,
            None, // CLI 前景 = EventBus 不在（fleet 配線は daemon 経路のみ）
            &mut dummy_feedback_rx,
        )
        .await?;
        drop(daemon);
        Ok::<LoopExit, anyhow::Error>(exit)
    })?;
    match exit {
        LoopExit::Deadline => println!("roto control 終了（{} 秒経過）", secs),
        LoopExit::Disconnected => println!("ROTO 切断で終了"),
        LoopExit::Fatal(message) => println!("roto control 終了（{message}）"),
        _ => println!("roto control 終了"),
    }
    Ok(())
}

/// 現ページの 8 slot を `(label, is_active)` に展開する（projection 入力）。
/// `selected` と一致する lane を active 表示。roto_control の共有 loop が使う。
pub(crate) fn page_slots(
    lanes: &[RotoLane],
    page: usize,
    selected: Option<&str>,
) -> Vec<(String, bool)> {
    let start = page * 8;
    lanes
        .iter()
        .skip(start)
        .take(8)
        .map(|l| (l.label.clone(), Some(l.key.as_str()) == selected))
        .collect()
}

/// 8 slot を ROTO LCD に projection する。`slots[i] = (label, is_active)`。
/// active slot は別色でハイライト。不足分（< 8）は空欄。
///
/// 最適化: `project_track` は 1 call ごとに全 track の枠付きバッチを返すため、
/// shadow 更新は全 slot で行うが **送信は最後の 1 バッチのみ**（完全な state を含む）。
/// `learn_parameter` は初回のみ必要（knob activation 用）。
pub(crate) fn roto_repo_slots(
    profile: &mut crate::gear_profile::roto::RotoProfile,
    slots: &[(String, bool)],
    color_active: crate::gear_profile::Rgb,
    color_inactive: crate::gear_profile::Rgb,
) -> Vec<Vec<u8>> {
    use crate::gear_profile::GearProfile;

    // 全 slot の shadow を更新し、最後の batch だけ保持する
    let mut last_batch = Vec::new();
    for i in 0..8u8 {
        let (name, color) = if let Some((label, active)) = slots.get(i as usize) {
            let c = if *active {
                color_active
            } else {
                color_inactive
            };
            (label.as_str(), c)
        } else {
            ("", crate::gear_profile::Rgb::new(0, 0, 0))
        };
        last_batch = profile.project_track(i, name, color, false);
    }
    last_batch
}

/// 初回接続時の完全 projection（track 表示 + knob activation）。
/// `learn_parameter` は knob を active にするために初回のみ必要。
pub(crate) fn roto_repo_slots_full(
    profile: &mut crate::gear_profile::roto::RotoProfile,
    slots: &[(String, bool)],
    color_active: crate::gear_profile::Rgb,
    color_inactive: crate::gear_profile::Rgb,
) -> Vec<Vec<u8>> {
    use crate::gear_profile::{GearProfile, ParamSpec};

    let mut msgs = roto_repo_slots(profile, slots, color_active, color_inactive);
    // learn_parameter で knob を active にする（入力が来るようになる）
    for i in 0..8u8 {
        let label = slots.get(i as usize).map(|(l, _)| l.as_str()).unwrap_or("");
        let spec = ParamSpec::continuous(label, 0.5);
        msgs.extend(profile.learn_parameter(i, &spec));
    }
    msgs
}

/// X-Touch サブコマンドを実行
fn execute_xtouch(cmd: XtouchCommands) -> Result<()> {
    use crate::gear_profile::{GearProfile, ParamSpec, Rgb, xtouch::XTouchProfile};

    match cmd {
        XtouchCommands::Demo { port } => {
            // scribble strip 固定 8 色（doc 21 §3）を 1 strip 1 色で一巡させる
            let demo_colors = [
                Rgb::new(0, 0, 0),       // Off
                Rgb::new(255, 0, 0),     // Red
                Rgb::new(0, 255, 0),     // Green
                Rgb::new(255, 255, 0),   // Yellow
                Rgb::new(0, 0, 255),     // Blue
                Rgb::new(255, 0, 255),   // Purple
                Rgb::new(0, 255, 255),   // Cyan
                Rgb::new(255, 255, 255), // White
            ];

            let mut profile = XTouchProfile::default();
            let mut messages = profile.handshake();
            for (i, color) in demo_colors.iter().enumerate() {
                let index = i as u8;
                messages.extend(profile.project_track(
                    index,
                    &format!("Lane {}", i + 1),
                    *color,
                    false,
                ));
                // フェーダーを 0/7 〜 7/7 の階段に（モーター動作の目視確認用）
                let spec = ParamSpec::continuous(format!("Param {}", i + 1), i as f32 / 7.0);
                messages.extend(profile.learn_parameter(index, &spec));
            }

            let count = messages.len();
            match crate::midi::send_batch(Some(&port), &messages) {
                Ok(()) => {
                    println!("X-Touch demo を送信しました（{} messages）", count);
                    println!();
                    println!("実機で確認すること:");
                    println!("  LCD 上段: Lane 1〜Lane 8 の表示");
                    println!("  LCD 下段: Param 1〜Param 8 の表示");
                    println!("  strip 色: Off→Red→Green→Yellow→Blue→Purple→Cyan→White");
                    println!("  フェーダー: 左から右へ階段状に上昇");
                    println!("  V-Pot ring: 値に応じた塗り表示");
                    Ok(())
                }
                Err(e) => {
                    eprintln!("送信エラー: {}", e);
                    eprintln!("ポート確認: vp midi ports でポート一覧を表示できます");
                    std::process::exit(1);
                }
            }
        }
        XtouchCommands::Wave { port, secs } => {
            use crate::gear_profile::xtouch::fader_position;
            use std::f32::consts::TAU;

            let (mut conn, port_name) = crate::midi::open_output(Some(&port))?;
            println!(
                "X-Touch wave 開始: {}（{} 秒、Ctrl-C で中断）",
                port_name, secs
            );

            let start = std::time::Instant::now();
            let frame = std::time::Duration::from_millis(33); // 約 30fps
            while start.elapsed().as_secs() < secs {
                let t = start.elapsed().as_secs_f32();
                for i in 0..8u8 {
                    // 0.4Hz の sine 波が左から右へ strip を流れる（strip 間で 1/8 周期ずらす）
                    let phase = t * TAU * 0.4 - (i as f32) * (TAU / 8.0);
                    let value = 0.5 + 0.5 * phase.sin();
                    conn.send(&fader_position(i, value))?;
                }
                std::thread::sleep(frame);
            }

            // 終了時は全フェーダーを下げて静止させる
            for i in 0..8u8 {
                conn.send(&fader_position(i, 0.0))?;
            }
            // CoreMIDI の非同期送信が流れ切るのを待ってから接続を閉じる
            std::thread::sleep(std::time::Duration::from_millis(100));
            println!("wave 終了（全フェーダーを 0 に戻しました）");
            Ok(())
        }
    }
}

/// `vp midi lpd8 switch` が mk2 で「本体操作が要る」ときの終了コード（送信失敗の 1 と区別する）
const SWITCH_NEEDS_HAND_EXIT: i32 = 2;

/// identity request で機種を判定する。判定できなければ経路を選べないので終了する
fn detect_model_or_exit(port: &str) -> Lpd8Model {
    match crate::midi::detect_lpd8_model(port) {
        Ok(model) => model,
        Err(e) => {
            eprintln!("{}", e);
            eprintln!("ポート確認: vp midi lpd8 ports");
            std::process::exit(1);
        }
    }
}

/// 初代 LPD8（model 0x75）へ VP 設定を送る。応答を確かめる経路は無いので「送信」と言う
fn write_original(port: &str, program: u8) -> Result<()> {
    println!("LPD8 Program {} にVP設定を送信中...", program);
    let vp_program = crate::midi::lpd8::Program::vp_default();
    let sysex = vp_program.to_sysex(program - 1);
    match crate::midi::send_sysex(Some(port), &sysex) {
        Ok(()) => {
            println!(
                "VP設定をLPD8 Program {} に送信しました（確認はできません）",
                program
            );
            println!();
            println!("PAD設定:");
            println!("  PAD 1-8 (Note 36-43): Lane ピン #1〜#8（sidebar で割り当て）");
            Ok(())
        }
        Err(e) => {
            eprintln!("送信エラー: {}", e);
            std::process::exit(1);
        }
    }
}

/// LPD8 mk2（model 0x4C）の program 1 本に VP 配置を書く。失敗したら非 0 で終了する。
///
/// 書く中身は機材の今の内容に依存させず、`BASE_PROGRAM` に VP の割り当て
/// （pad note 36+i / knob CC 70+i）を重ねた定数から組む。読み出しは backup のためだけ。
/// 書き込みに応答は無いので、読み戻して body 164 byte の一致を確かめるのが唯一の確認手段。
fn write_mk2(port: &str, program: u8) {
    use crate::midi::lpd8_mk2;

    let fail = |msg: String| -> ! {
        eprintln!("{}", msg);
        std::process::exit(1);
    };

    println!("LPD8 mk2 Program {} を読み出し中...", program);
    let before = crate::midi::read_lpd8_mk2_program(port, program)
        .unwrap_or_else(|e| fail(format!("読み出しエラー: {e}")));
    let backup = backup_mk2_program(program, &before).unwrap_or_else(|e| {
        fail(format!(
            "backup を保存できませんでした（書き込みは中止）: {e}"
        ))
    });
    println!("書き込み前の内容を保存しました: {}", backup.display());

    let target_body = lpd8_mk2::vp_body();
    let (_, current_body) = lpd8_mk2::parse_read_response(&before).expect("accept 済み");
    if current_body == target_body.as_slice() {
        println!(
            "Program {} は既に VP 配置と一致しています。書き込みません",
            program
        );
        return;
    }

    println!("VP 配置を書き込み中...");
    if let Err(e) =
        crate::midi::send_sysex(Some(port), &lpd8_mk2::write_message(program, &target_body))
    {
        fail(format!("書き込みエラー: {e}"));
    }

    // 書き込みは応答を返さないので、反映を待ってから読み戻す
    std::thread::sleep(std::time::Duration::from_millis(300));
    let after = crate::midi::read_lpd8_mk2_program(port, program).unwrap_or_else(|e| {
        fail(format!(
            "読み戻しエラー（書き込みは確認できていません）: {e}"
        ))
    });
    let (_, after_body) = lpd8_mk2::parse_read_response(&after).expect("accept 済み");
    if after_body != target_body.as_slice() {
        fail(format!(
            "Program {program} の読み戻しが書いた内容と一致しません（書き込み失敗）。元の内容: {}",
            backup.display()
        ));
    }

    println!(
        "VP 配置を LPD8 mk2 Program {} に書き込みました（読み戻しで確認）: PAD 1-8 = Note 36-43（Lane ピン #1〜#8） / KNOB 1-8 = CC 70-77",
        program
    );
}

/// mk2 の読み出し応答（173 byte）を state zone の backup dir に日時付きで保存する
fn backup_mk2_program(program: u8, response: &[u8]) -> Result<std::path::PathBuf> {
    let dir = crate::config::vp_state_dir().join("backup");
    std::fs::create_dir_all(&dir)?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let path = dir.join(format!("lpd8-mk2-program{program}-{stamp}.txt"));
    let hex: Vec<String> = response.iter().map(|b| format!("{b:02X}")).collect();
    std::fs::write(
        &path,
        format!(
            "## mk2 program {program}（vp midi lpd8 write の書き込み前）\n  len={}  {}\n",
            response.len(),
            hex.join(" ")
        ),
    )?;
    Ok(path)
}

/// LPD8 サブコマンドを実行
fn execute_lpd8(cmd: Lpd8Commands) -> Result<()> {
    match cmd {
        Lpd8Commands::Write { port, program, all } => {
            if !(1..=4).contains(&program) {
                eprintln!("プログラム番号は1-4の範囲で指定してください");
                std::process::exit(1);
            }
            match detect_model_or_exit(&port) {
                Lpd8Model::Mk2 => {
                    let programs: Vec<u8> = if all {
                        (1..=4).collect()
                    } else {
                        vec![program]
                    };
                    for program in programs {
                        write_mk2(&port, program);
                    }
                    println!(
                        "使うには本体の PROG SELECT を押しながら pad <Program 番号> を押して選んでください"
                    );
                    Ok(())
                }
                Lpd8Model::Original if all => {
                    eprintln!("--all は LPD8 mk2 のみ対応です（初代は --program で 1 つずつ）");
                    std::process::exit(1);
                }
                Lpd8Model::Original => write_original(&port, program),
            }
        }
        Lpd8Commands::Switch { program, port } => {
            if !(1..=4).contains(&program) {
                eprintln!("プログラム番号は1-4の範囲で指定してください");
                std::process::exit(1);
            }
            match detect_model_or_exit(&port) {
                Lpd8Model::Mk2 => {
                    // mk2 の active program を SysEx で切り替える命令は未確認（総当たりで探さない）
                    eprintln!(
                        "LPD8 mk2 は SysEx で Program を切り替えられません（命令が未確認）。"
                    );
                    eprintln!(
                        "本体の PROG SELECT を押しながら pad {} を押してください。",
                        program
                    );
                    std::process::exit(SWITCH_NEEDS_HAND_EXIT);
                }
                Lpd8Model::Original => {
                    println!("LPD8をProgram {} に切り替え中...", program);
                    let sysex = crate::midi::lpd8::set_active_program(program - 1);
                    match crate::midi::send_sysex(Some(&port), &sysex) {
                        Ok(()) => {
                            println!(
                                "Program {} への切り替えを送信しました（確認はできません）",
                                program
                            );
                            Ok(())
                        }
                        Err(e) => {
                            eprintln!("切り替えエラー: {}", e);
                            std::process::exit(1);
                        }
                    }
                }
            }
        }
        Lpd8Commands::Ports => {
            crate::midi::print_output_ports();
            Ok(())
        }
        Lpd8Commands::Demo { port } => {
            use crate::gear_profile::{GearProfile, Rgb, lpd8::Lpd8Profile};

            // mk2 はフル RGB LED — 虹 8 色を pad に投影して色再現を確認する
            let demo_colors = [
                Rgb::new(255, 0, 0),     // Red
                Rgb::new(255, 128, 0),   // Orange
                Rgb::new(255, 255, 0),   // Yellow
                Rgb::new(0, 255, 0),     // Green
                Rgb::new(0, 255, 255),   // Cyan
                Rgb::new(0, 0, 255),     // Blue
                Rgb::new(160, 0, 255),   // Purple
                Rgb::new(255, 255, 255), // White
            ];

            let mut profile = Lpd8Profile::default();
            let mut messages = profile.handshake();
            for (i, color) in demo_colors.iter().enumerate() {
                messages.extend(profile.project_track(
                    i as u8,
                    &format!("Lane {}", i + 1),
                    *color,
                    false,
                ));
            }

            let count = messages.len();
            match crate::midi::send_batch(Some(&port), &messages) {
                Ok(()) => {
                    println!("LPD8 demo を送信しました（{} messages）", count);
                    println!();
                    println!("実機で確認すること:");
                    println!("  PAD 1-8 が虹色: Red→Orange→Yellow→Green→Cyan→Blue→Purple→White");
                    Ok(())
                }
                Err(e) => {
                    eprintln!("送信エラー: {}", e);
                    eprintln!("ポート確認: vp midi ports でポート一覧を表示できます");
                    std::process::exit(1);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// LCD ラベルは repo 優先 + lane で 13 文字以内に収まる。
    #[test]
    fn compact_label_fits_lcd() {
        // 長い repo 名 → 8 文字に truncate、token → 4 文字
        let label = compact_lane_label("vantage-point", "root");
        assert_eq!(label, "vantage-:root");
        assert!(label.chars().count() <= 13);
        // 短い名前はそのまま
        assert_eq!(compact_lane_label("vp", "alpha"), "vp:alph");
    }

    /// list_all_lanes 応答 → flat な RotoLane 列。順序は **server 順をそのまま保つ**
    /// （client は再ソートしない = sidebar / repo_order と一致させる契約）。
    #[test]
    fn parse_daemon_lanes_preserves_server_order() {
        let v = serde_json::json!({
            "repos": [
                // server が repo_order で並べた前提。client は触らず保つ。
                {
                    "repo_name": "zeta-proj",
                    "repo_path": "/repos/zeta-proj",
                    "port": 33001,
                    "lanes": [
                        { "address": { "repo": "zeta-proj", "name": "root" } },
                        { "address": { "repo": "zeta-proj", "name": "beta" } },
                        { "address": { "repo": "zeta-proj", "name": "alpha" } },
                    ]
                },
                {
                    "repo_name": "aaa-proj",
                    "repo_path": "/repos/aaa-proj",
                    "port": 33000,
                    "lanes": [ { "address": { "repo": "aaa-proj", "name": "root" } } ]
                },
            ]
        });
        let lanes = parse_node_lanes(&v);
        // server 順そのまま: zeta(cond, beta, alpha) → aaa(cond)。
        // L0 portless: key は repo_path:token（repo port 非依存）。
        let keys: Vec<&str> = lanes.iter().map(|l| l.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "/repos/zeta-proj:root",
                "/repos/zeta-proj:beta",
                "/repos/zeta-proj:alpha",
                "/repos/aaa-proj:root",
            ]
        );
        // repo_path が switch_lane の daemon repo-proxy handshake 先として保持される
        assert_eq!(lanes[0].repo_path, "/repos/zeta-proj");
        assert_eq!(lanes[3].repo_path, "/repos/aaa-proj");
        assert_eq!(lanes[1].token, "beta");
    }

    /// **emitter ↔ parser の往復**を固定する。
    ///
    /// `build_node_lanes` は `LaneInfo` を**そのまま** serialize するので、fixture を手で
    /// 書くと型の変化に追随しない。実際に `LaneInfo` を serde で JSON 化して食わせることで、
    /// 「型から field が消えたのに parser が読み続ける」ズレを次からはテストが落とす。
    ///
    /// 回帰の由来: doc 44 P2 で `LaneKind` を撤去した際、本 parser の `lane.get("kind")` が
    /// 取り残され、**全 lane が捨てられて ROTO の一覧が恒久的に空**になっていた。
    /// JSON 直読みはコンパイラが黙るので、この往復が唯一の検出口。
    #[test]
    fn parse_daemon_lanes_reads_the_real_lane_info_shape() {
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};

        let make = |name: &str| LaneInfo {
            id: Default::default(),
            address: LaneAddress::new("vp", name),
            state: LaneState::Running,
            agent: "claude".to_string(),
            created_at: "2026-07-22T00:00:00Z".to_string(),
            pid: None,
            cwd: "/repos/vp".to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        };
        let v = serde_json::json!({
            "repos": [{
                "repo_name": "vp",
                "repo_path": "/repos/vp",
                "port": 33000,
                "lanes": [make(crate::repo::lane::ROOT_LANE_NAME), make("feat-x")],
            }]
        });

        let lanes = parse_node_lanes(&v);
        assert_eq!(
            lanes.iter().map(|l| l.token.as_str()).collect::<Vec<_>>(),
            vec!["lead", "feat-x"],
            "実 LaneInfo の形から token を引けている（空に落ちない）"
        );
        assert_eq!(lanes[0].key, "/repos/vp:lead");
    }

    /// repos 不在 / 空でも panic せず空 Vec。
    #[test]
    fn parse_daemon_lanes_empty() {
        assert!(parse_node_lanes(&serde_json::json!({})).is_empty());
        assert!(parse_node_lanes(&serde_json::json!({ "repos": [] })).is_empty());
    }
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
