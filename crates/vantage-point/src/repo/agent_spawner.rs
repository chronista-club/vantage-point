//! AgentSpawner — agent 名に応じた spawn command 構築（tmux decoupling PR2 で Rust-native 化）
//!
//! ## 構造（design doc §13: login-shell-layered）
//!
//! ```text
//! PtySlot → $LOGIN_SHELL -l                    ← 土台: 常に生きる「login shell 層」（self-healing）
//!    ↓ initial_input（spawn 後に PTY へ type-ahead 注入）
//!    claude --resume 'ID' … || claude …        ← agent 起動（|| fallback は shell が native 処理）
//! ```
//!
//! 旧構造（PtySlot → bash script → tmux new-session → claude）の bash/mise/tmux 層は全廃。
//! - env 注入は PtySlot spawn の 1 箇所（TERM/LANG/PATH は `spawn_env`、 VP_* はここで構築）
//! - claude 終了後は slot の login shell prompt に自然に戻る（旧 `; exec $SHELL -l` chain 不要）
//! - `--resume` 失敗 → fresh claude の fallback は shell の `||` が担う
//!
//! ## エンジン別 agent（対応表の SSOT は [`crate::conversation::EngineKind`]、doc 37）
//!
//! `agent_name` で注入する agent 起動 command を切り替える。各 engine CLI は「TUI 起動 / ID 指名 resume」の
//! surface が揃っているため、同じ login-shell-layered 構造に載る:
//! - `"claude"`（claude）: [`claude_command`]、 cc_session `--resume` + wire hook + model alias
//! - `"codex"`: [`codex_command`]、TUI hook / GUI が記録した thread を指名 resume。
//! - `"grok"`: [`grok_command`]、registry の会話 id を `-r '<id>'` で指名 resume（doc 42）
//! - `"opencode"`: [`opencode_command`]、registry の会話 id を `-s '<id>'` で指名 resume（doc 43。
//!   model は opencode config が SSOT — VP は注入しない）
//! - `"agy"`: [`agy_command`]、registry の会話 id を `--conversation '<id>'` で指名 resume（doc 88）
//! - resume id は spawn 前に Rust が各 `lane::*_session`（または registry）を直読み
//!   （旧: bash が `vp lane last-session` を子→親 CLI 呼び出し = 層の逆転、解消）
//!
//! ## VP_* 環境変数
//!
//! - `VP_REPO`     : `addr.repo`
//! - `VP_LANE`        : lane label（`main` / sub 名 / `unnamed`）
//! - `VP_SESSION_KEY` : この slot が化身する session の key（doc 40 §4 — hook が「自分が
//!                      どの session か」を名乗るための identity。旧 `VP_SESSION`
//!                      （= lane display 形、doc 40 PR-3 で退役）とは**別物**なので名前も分けた）
//! - `VP_PROFILE`     : dev/brew namespace（設定時のみ）

use std::path::Path;

use anyhow::Result;
use tokio::sync::broadcast;

use super::lane::LaneAddress;
use crate::daemon::pty_slot::PtySlot;

/// wiremsg R2-c（チャネル B、決定 D2）: wire 未読通知 hook を VP が spawn 時に注入する。
/// dotfile 非依存で箱から動く。 hook 実体は `vp wire hook-check`（vp CLI 同梱）。
/// UserPromptSubmit で未読 wire を additionalContext 通知、 daemon 不在時は silent 成功
/// （fail-open）。 JSON に single quote が無いため `'…'` 埋め込みで安全に quote できる。
///
/// NOTE（doc 40 §4/§6）: hook は会話 id の**報告者** — SessionStart = Issued（発行時点の
/// eager 表示）/ UserPromptSubmit = Spoken（authoritative）を repo へ送るだけで、記録判断
/// （報告 session の解決 + F1/F2 guard = 「resume 失敗 `||` fallback の幻 session が健在な
/// 旧会話を上書きしない」）は repo の `session_registry::record_conversation` 1 箇所が持つ。
/// hook が名乗る session は spawn 時に注入する `VP_SESSION_KEY`（下の env 表）。
/// 旧「UserPromptSubmit のみ記録」（#795）はこの guard を hook 側の鈍器で担っていた名残。
const WIRE_HOOKS: &str = r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"vp wire hook-check"}]}],"UserPromptSubmit":[{"hooks":[{"type":"command","command":"vp wire hook-check"}]}]}}"#;

/// Agent spawn 用 command（program + args + env + cwd + 初期入力）
#[derive(Debug, Clone)]
pub struct AgentCommand {
    pub program: String,
    pub args: Vec<String>,
    /// spawn 後に PTY へ type-ahead 注入する初期入力（= agent 起動の claude 起動 command line）。
    ///
    /// PTY line discipline が入力をバッファするため、 shell の rc 読込完了を待たずに書いてよい
    /// （shell が読み始めた時点で消費される）。 None = slot の shell のみ（shell 層で止まる）。
    pub initial_input: Option<String>,
    /// PtySlot spawn に渡す環境変数（VP_* identity）。 TERM/LANG/PATH は PtySlot 側の
    /// `spawn_env` が注入する（ここでは持たない — 注入点を 1 箇所に保つ）。
    pub env: Vec<(String, String)>,
    /// spawn 時の cwd = repo directory（旧 install-root ダンスは script 層と共に廃止）。
    pub cwd: String,
    /// replay buffer の disk 永続 path（`build_agent_command` が lane address から算出）。
    ///
    /// Some のとき PtySlot は spawn 時に前回画面を seed + 定期/Drop で flush する
    /// （repo / daemon 再起動をまたいで console を復元する。 [`crate::daemon::pty_slot`]）。
    pub replay_path: Option<std::path::PathBuf>,
}

/// 早期 exit 検知の wait 時間 (ms)。 slot の login shell がこの窓内に死ぬ = 環境異常
/// （shell 不在 / PTY 失敗等）。 死因は PTY 出力の tail を添えて bail する。
/// initial_input の書込みもこの窓の後（= shell の生存確認後）に行う。
const EARLY_EXIT_CHECK_MS: u64 = 800;

/// `AgentCommand` を spawn し、 shell の生存確認後に initial_input を注入する。
///
/// shell（login shell）が `EARLY_EXIT_CHECK_MS` 以内に死んだら、 PTY 出力の末尾を添えて
/// bail する（死因の握り潰し防止 — console blackout 調査の教訓）。
pub fn spawn_agent(
    cmd: &AgentCommand,
    cols: u16,
    rows: u16,
) -> Result<(PtySlot, broadcast::Receiver<Vec<u8>>)> {
    let (mut slot, mut rx) = PtySlot::spawn(
        cmd.cwd.as_str(),
        &cmd.program,
        &cmd.args,
        &cmd.env,
        cols,
        rows,
        cmd.replay_path.clone(),
    )?;

    // shell が早期 exit するか peek（rc 読込より短い可能性はあるが、 type-ahead は line discipline
    // がバッファするので「注入が早すぎて落ちる」ことはない — ここは純粋に死活確認）。
    std::thread::sleep(std::time::Duration::from_millis(EARLY_EXIT_CHECK_MS));

    if !slot.is_alive() {
        // 死因究明ログ（要所）: 早期 exit した shell が PTY に書いた stderr/stdout を drain して
        // bail message に載せる。 無いと「800ms 以内に死んだ」事実しか残らない。
        let tail = drain_pty_tail(&mut rx);
        anyhow::bail!(
            "Agent spawn early-exit: program={} args={:?}{}",
            cmd.program,
            cmd.args,
            if tail.is_empty() {
                String::new()
            } else {
                format!(" 子プロセス出力(末尾)=<<{}>>", tail)
            }
        );
    }

    if let Some(input) = cmd.initial_input.as_deref()
        && let Err(e) = slot.write(input.as_bytes())
    {
        // shell は生きているので lane 自体は成立させる（user が手打ちで claude を起動できる）。
        tracing::warn!(
            "initial_input write failed (shell は生存): err={} program={} input_len={}",
            e,
            cmd.program,
            input.len()
        );
    }
    Ok((slot, rx))
}

/// 早期 exit した shell の死因究明用に、 PTY broadcast channel に buffer された直近出力を
/// drain して文字列化する（最大 ~4KB）。 non-blocking（`try_recv`）。
fn drain_pty_tail(rx: &mut broadcast::Receiver<Vec<u8>>) -> String {
    let mut buf: Vec<u8> = Vec::new();
    while let Ok(chunk) = rx.try_recv() {
        buf.extend_from_slice(&chunk);
        if buf.len() > 4096 {
            break;
        }
    }
    String::from_utf8_lossy(&buf).trim().to_string()
}

/// LaneAddress の lane label を導出する。
///
/// doc 44 P2（フラット化）で `name` が全 lane 必須になったため、そのまま返すだけになった。
/// 旧実装は kind で 3 分岐していた（Main → "root" / Sub(name) → name /
/// Sub(None) → "unnamed"）— 最後の枝は型が許した表現不能な状態の穴埋めで、
/// フラット化で**表現できなくなった**（`name: String` は常に在る）。
pub(crate) fn lane_label(addr: &LaneAddress) -> &str {
    &addr.name
}

/// slot の shell になる login shell を (program, args) で解決する。
///
/// - **Unix**: `$SHELL` を尊重（repo が launchd 起動だと SHELL env 不在のことがある →
///   `/bin/zsh` → `/bin/bash` → `/bin/sh` の順で実在 shell に fallback）。 `-l` で
///   login shell 化し、 mise / volta / nvm 等の PATH を rc 経由で取り込む（login shell 層 = env の土台）。
/// - **Windows**: git-bash（`vp_paths::shell::find_git_bash`）。 不在時は標準 install path を
///   program に据えて ENOENT を明示化する（Git for Windows が前提依存）。
#[cfg(not(windows))]
fn login_shell() -> (String, Vec<String>) {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            ["/bin/zsh", "/bin/bash"]
                .iter()
                .find(|p| Path::new(p).exists())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| "/bin/sh".to_string());
    (shell, vec!["-l".to_string()])
}

/// Windows 版 — git-bash を login + interactive で起動する。 詳細は non-windows 版 doc 参照。
#[cfg(windows)]
fn login_shell() -> (String, Vec<String>) {
    let program = match vp_paths::shell::find_git_bash() {
        Some(bash) => bash.to_string_lossy().into_owned(),
        None => {
            tracing::error!(
                "git-bash (Git for Windows) が見つかりません。 lane の slot の shell を起動できません。 \
                 `winget install Git.Git` で導入してください。"
            );
            r"C:\Program Files\Git\bin\bash.exe".to_string()
        }
    };
    (program, vec!["--login".to_string(), "-i".to_string()])
}

/// Windows の Shell と移行済みの Console だけを標準 PowerShell で開く。
#[cfg(windows)]
fn windows_shell(agent: &str, env: &mut Vec<(String, String)>) -> (String, Vec<String>) {
    use crate::conversation::{AcpEngine, EngineKind};
    use crate::lane::session_store::resolve_cli;
    use std::path::PathBuf;

    let cli = match EngineKind::from_agent(agent) {
        Some(EngineKind::Claude) => {
            let known = dirs::home_dir().map(|home| home.join(".local/bin/claude.exe"));
            Some(resolve_cli("claude", known.as_slice()))
        }
        Some(EngineKind::Codex) => Some(crate::lane::codex_session::codex_cli_path()),
        Some(EngineKind::Agy) => Some(AcpEngine::Agy.cli_path()),
        None if agent == "shell" => None,
        _ => return login_shell(),
    };
    let windows = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let program = windows.join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let mut args = vec!["-NoLogo".into(), "-NoProfile".into()];
    if let Some(path) = cli.filter(|path| Path::new(path).is_absolute()) {
        // The path is data. Never splice an install directory into PowerShell source.
        env.push(("VP_CONSOLE_CLI".into(), path));
        args.extend([
            "-NoExit".into(),
            "-Command".into(),
            format!("Set-Alias -Name {agent} -Value $env:VP_CONSOLE_CLI"),
        ]);
    }
    (program.to_string_lossy().into_owned(), args)
}

/// Keep the compact inline hook JSON in one native argv element on Windows PowerShell 5.1.
/// Its spaces occur inside JSON strings, so JSON unicode escapes preserve their values.
#[cfg(windows)]
fn windows_claude_settings_arg(settings: &str) -> String {
    if settings == WIRE_HOOKS {
        settings.replace(' ', r"\u0020").replace('"', r#"\""#)
    } else {
        settings.to_owned()
    }
}

/// CC session id として安全な形式か（英数 + ハイフンのみ）。
///
/// `--resume '<id>'` の single-quote 埋め込みが shell injection にならないための防壁。
/// 書き手（SessionStart hook）は UUID を記録するので通常は常に真。
fn is_safe_session_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// `--settings` に渡す値を決める。**file path**（短い）が基本、書けなければ inline JSON（長いが確実）。
///
/// ## なぜ file か（2026-10-09、mako「短くできないかな」）
///
/// 旧実装は [`WIRE_HOOKS`] の JSON を**そのまま 1 行に 2 回**（resume 側と fresh 側）埋めていた
/// ので、console に注入される行が 400 文字超になり、shell の画面に JSON の壁が出ていた。
/// claude は `--settings <file-or-json>` で path も受けるので、state dir に 1 回書いて path を
/// 渡す。中身は VP の版で変わりうるので、既存 file が [`WIRE_HOOKS`] と違えば書き直す（冪等）。
///
/// fallback が inline なのは「hook が効かない」より「行が長い」方がましだから（hook は
/// wire の受領 / now-line の実体で、無いと会話が無音で外れる）。path に `'` が入ると shell の
/// 引用が壊れるのでそれも inline に倒す。
fn wire_hooks_settings_arg() -> String {
    wire_hooks_settings_arg_in(&crate::config::vp_state_dir())
}

/// [`wire_hooks_settings_arg`] の base 注入版（テスト用）。
fn wire_hooks_settings_arg_in(base: &std::path::Path) -> String {
    let path = base.join("claude").join("wire-hooks.json");
    let Some(path_str) = path.to_str().filter(|s| !s.contains('\'')) else {
        return WIRE_HOOKS.to_string();
    };
    let up_to_date = std::fs::read(&path)
        .map(|b| b == WIRE_HOOKS.as_bytes())
        .unwrap_or(false);
    if up_to_date {
        return path_str.to_string();
    }
    // tmp → rename の atomic 書き込み。版上げ直後に複数 lane が同時に respawn すると、書き途中の
    // file を別の claude が読みうる（`std::fs::write` は truncate してから書く）。tmp 名に pid を
    // 入れるのは、同名 tmp を 2 writer が取り合って rename 直後に空になる窓を閉じるため。
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let written = path
        .parent()
        .map(std::fs::create_dir_all)
        .unwrap_or(Ok(()))
        .and_then(|_| std::fs::write(&tmp, WIRE_HOOKS))
        .and_then(|_| std::fs::rename(&tmp, &path));
    match written {
        Ok(()) => path_str.to_string(),
        Err(e) => {
            tracing::warn!(
                "wire hooks の settings file を書けないので inline で渡す: {path:?}: {e}"
            );
            WIRE_HOOKS.to_string()
        }
    }
}

/// agent 起動: claude 起動 command line を組み立てる（旧 conversation bash script の CLAUDE_CMD 分岐の移植）。
///
/// CC 2.1 Background Agents insulate: `--continue` は「cwd の最新」を拾うため bg session 在りで
/// Agent View dashboard 化する（send-keys handoff が list-nav UI に化ける既知バグ）。 id を指名する
/// `--resume '<id>'` はこの罠を構造的に回避する（設計 mem_1CbXZyCiqrdgteGhRFDaHW / R3-b）。
///
/// **分岐は「VP が会話 id を知っているか」の 1 本だけ**（doc 53 §12.1、2026-07-25）:
///
/// - id あり: `--resume '<id>' || resume-failed || fresh`（session 消失時は
///   失敗を記録してから fresh に fallback — 無音 fallback がポインタ自壊の証拠を消していた F4 対策）
/// - id なし: 素の claude（fresh）
///
/// ⚠️ **旧「main + id なし → `--continue`」は退役した**（mako 判断）。`--continue` は
/// 「cwd の最新会話」= **VP の帳簿の外**へ手を伸ばす推測で、registry が会話 id の SSOT に
/// なった今は「VP が見せている会話」と「実際に繋がる会話」が乖離しうる（doc 54 の
/// 「隠れた変換」の一種。同 §3.7 の `|| claude` fallback 退役と同じ判断）。
/// 副産物として **`bare` が `conversation.is_none()` から完全に導出**でき、
/// 「今回は素で立てる」という呼び手の 1 bit（旧 `fresh` 引数 / `RespawnMode`）が消える。
/// 代償: VP の registry を失った状態で起点 lane を開くと以前の会話を継がず新規で始まる。
///
/// `settings`: session の Claude settings（registry 由来、2026-07-27 に lane 単位から session
/// 紐づけへ）。`--model <alias>` / `--effort <level>` を **全 claude 起動**（fresh / resume の
/// 全分岐、`||` fallback 先も含む）に注入する。
///
/// ⚠️ 値は **unquoted で shell 文字列に埋まる**。安全性の根拠は
/// [`ClaudeSettings::flag_pairs`](crate::conversation::claude_settings::ClaudeSettings::flag_pairs)
/// に閉じている: model は `engine_model::is_valid_model`（shell metachar / 空白 / 先頭 `-` を
/// 弾く charset — 表はそちらが SSOT）、effort は `EFFORTS` の 5 語（英小文字のみ）を通った値
/// **だけ**が出てくる。gui host も同じ `flag_pairs` を使うので語彙の表は 1 つ。
///
/// `settings_arg`: `--settings` に渡す値（[`wire_hooks_settings_arg`] が返す file path か inline JSON）。
/// ⚠️ `'` で囲んで埋めるので、呼び手は `'` を含む値を渡してはならない（file path 側で弾いている）。
fn claude_command(
    resume_id: Option<&str>,
    settings: &crate::conversation::claude_settings::ClaudeSettings,
    settings_arg: &str,
) -> String {
    // `--model <alias> --effort <level> `（末尾 space 込み、無ければ空文字）。全分岐の "claude "
    // 直後に挿す。語彙と検証は ClaudeSettings（gui host と同じ表 — 形式外は flag_pairs が落とす）。
    let flags: String = settings
        .flag_pairs()
        .into_iter()
        .map(|(flag, value)| format!("{flag} {value} "))
        .collect();
    let settings_word = if cfg!(windows) {
        "$env:VP_CLAUDE_SETTINGS".to_owned()
    } else {
        format!("'{settings_arg}'")
    };
    let fresh_cmd = format!("claude {flags}--settings {settings_word}");
    // `|| vp lane resume-failed '<x>' ||` の 3 連 chain: resume-failed は「記録して常に
    // exit 1」の中継専用コマンドで、失敗を伝播させて次の fresh fallback へ繋ぐ。
    // shell group `{ …; }` を使わないのは fish 互換のため（slot の shell は user の login shell）。
    // vp が PATH に無くても command-not-found = 非ゼロで chain は進む（fail-open）。
    //
    // doc 53 §12.1: 旧 `is_root` 分岐（起点 lane だけ `--continue`）は退役。理由は上の doc —
    // 「cwd の最新」は VP の帳簿の外で、sub 側では既に dashboard 罠として使っていな
    // かった（= 同じ罠を起点 lane にだけ許していた非対称でもあった）。
    match resume_id.filter(|id| is_safe_session_id(id)) {
        Some(id) => {
            let resume = format!("claude {flags}--resume '{id}' --settings {settings_word}");
            let report = format!("vp lane resume-failed '{id}'");
            if cfg!(windows) {
                format!("{resume}; if (-not $?) {{ {report}; {fresh_cmd} }}")
            } else {
                format!("{resume} || {report} || {fresh_cmd}")
            }
        }
        None => fresh_cmd,
    }
}

/// Codex TUI を起動する。VP の信頼済み plugin hook に報告元 engine を渡す。
/// marker は Codex コマンドだけに限定し、終了後の shell へ残さない。
/// resume 失敗時は shell に戻る。新規会話への自動 fallback で元 ID を失わない。
fn codex_command(resume_id: Option<&str>, shell: &str) -> String {
    let resume_id = resume_id.filter(|id| crate::lane::codex_session::is_valid_thread_id(id));
    #[cfg(windows)]
    if Path::new(shell).ends_with("powershell.exe") {
        let invocation = match resume_id {
            Some(id) => format!("codex resume --no-daemon '{id}'"),
            None => "codex --no-daemon".into(),
        };
        // TOML literal strings survive Windows PowerShell 5.1 native argument passing.
        return format!(
            r#"& {{ $previous = $env:VP_HOOK_ENGINE; try {{ $env:VP_HOOK_ENGINE = 'codex'; {invocation} -c "tui.notifications=['agent-turn-complete']" -c "tui.notification_method='osc9'" -c "tui.notification_condition='always'" }} finally {{ $env:VP_HOOK_ENGINE = $previous }} }}"#
        );
    }
    let command = match resume_id {
        Some(id) => format!("VP_HOOK_ENGINE=codex codex resume --no-daemon '{}'", id),
        None => "VP_HOOK_ENGINE=codex codex --no-daemon".to_string(),
    };
    // 完了待ち用の端末通知。user の notify / hooks / trust は変更しない。
    let command = format!(
        "{command} -c 'tui.notifications=[\"agent-turn-complete\"]' -c 'tui.notification_method=\"osc9\"' -c 'tui.notification_condition=\"always\"'"
    );
    if Path::new(shell)
        .file_name()
        .is_some_and(|name| name == "fish")
    {
        // fish 3.1+ の variable override は関数/alias にも command 単位で作用する。
        // POSIX subshell の括弧は fish では command substitution なので付けない。
        command
    } else {
        // POSIX shell の関数呼び出しでは一時代入が親へ残り得るため subshell に閉じる。
        format!("({command})")
    }
}

/// grok の tui 起動 command（doc 42 — TUI は `-r '<id>'` で ACP sessionId を指名 resume）。
///
/// - `Some(id)`（英数+ハイフン検証済 = `--resume '<id>'` injection 防壁）: `grok -r '<id>' || grok`
///   （session 消失時は素の grok に fallback、shell の `||` が native 処理）
/// - `None`: `grok`（新規会話）
fn grok_command(resume_id: Option<&str>) -> String {
    match resume_id.filter(|id| is_safe_session_id(id)) {
        Some(id) => format!("grok -r '{}' || grok", id),
        None => "grok".to_string(),
    }
}

/// opencode session id（`ses_` prefix + 英数字）として安全な形式か。
///
/// opencode の ACP sessionId は `ses_…`（実測 `ses_089ead04bffe5oIJcQTHwwTZo8`、doc 43 §1）で
/// underscore を含むため [`is_safe_session_id`]（英数 + ハイフン）では弾かれる。underscore は
/// prefix のみ・残りは英数字なので `-s '<id>'` の single-quote 埋め込みでも injection にならない。
fn is_safe_opencode_session_id(id: &str) -> bool {
    id.strip_prefix("ses_")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// opencode の tui 起動 command（doc 43 §4 — TUI は `-s '<id>'` で ACP sessionId を指名 resume）。
///
/// - `Some(id)`（[`is_safe_opencode_session_id`] 検証済 = injection 防壁）: `opencode -s '<id>' || opencode`
///   （session 消失時は素の opencode に fallback、shell の `||` が native 処理）
/// - `None`: `opencode`（新規会話）
///
/// model / provider は opencode config が SSOT（VP は `-m` 等を注入しない、doc 43 §3）。
fn opencode_command(resume_id: Option<&str>) -> String {
    match resume_id.filter(|id| is_safe_opencode_session_id(id)) {
        Some(id) => format!("opencode -s '{}' || opencode", id),
        None => "opencode".to_string(),
    }
}

/// Muse の resume 引数を shell / option の解釈から守る。
fn is_valid_muse_session_id(id: &str) -> bool {
    is_safe_session_id(id) && !id.starts_with('-')
}

/// Muse は共通 flag を resume の前に置く。再開に失敗したら同じ model で新規起動する。
fn muse_command(resume_id: Option<&str>, model: Option<&str>) -> String {
    let mut fresh = "muse --yolo".to_string();
    if let Some(model) = model.filter(|m| crate::lane::engine_model::is_valid_model(m)) {
        fresh.push_str(&format!(" --model '{model}'"));
    }
    match resume_id.filter(|id| is_valid_muse_session_id(id)) {
        Some(id) => format!("{fresh} resume '{id}' || {fresh}"),
        None => fresh,
    }
}

/// agy の tui 起動 command（doc 88 §4 — TUI は `--conversation '<id>'` で ACP sessionId を指名 resume）。
///
/// - `Some(id)`（[`is_safe_session_id`] 検証済 = injection 防壁）: `agy --conversation '<id>' || agy`
///   （session 消失時は素の agy に fallback、shell の `||` が native 処理）
/// - `None`: `agy`（新規会話）
fn agy_command(resume_id: Option<&str>) -> String {
    match resume_id.filter(|id| is_safe_session_id(id)) {
        Some(id) if cfg!(windows) => format!("agy --conversation '{id}'; if (-not $?) {{ agy }}"),
        Some(id) => format!("agy --conversation '{id}' || agy"),
        None => "agy".to_string(),
    }
}

/// agent 名に応じた spawn command を構築する（tmux decoupling PR2: Rust-native、 script 層なし）。
///
/// - `"claude"`（+ 旧名 `"hd"`）: slot + claude 注入（`fresh` / cc_session により resume 分岐）
/// - `"codex"` / `"grok"` / `"opencode"` / `"agy"`: slot + engine CLI 注入（`fresh` / registry の会話 id により resume 分岐）
/// - `"shell"`: shell のみ
/// - `"tmux"`（退役 agent）/ 未知名（撤去済み `"cursor"` 含む）: shell のみ + warn
///   （DB descriptor の legacy 値を graceful 吸収）
///
/// doc 53 §12.1: 旧 `fresh` 引数（resume/continue を回避して素で立てる指示）は退役した。
/// 「素で立てるか」は registry の会話 id の有無から導出される — 呼び手は intent（registry）を
/// 書くだけでよく、spawn の作法を知らなくてよい。
///
/// **この形は root session の slot 専用**（既存の boot / respawn / restart 経路）。非 root
/// session に slot を立てる producer（doc 46 P5）は
/// [`build_agent_command_for_session`] に session key を渡すこと。
pub fn build_agent_command(agent_name: &str, addr: &LaneAddress, repo_dir: &Path) -> AgentCommand {
    build_agent_command_for_session(agent_name, addr, repo_dir, None)
}

/// Claude Mods（function hooks）の有効化 flag。tui（この module）と gui（`ClaudeHost::spawn`）の
/// 両 spawn 経路が同じ名前で焼くための単一の定義。
pub const CLAUDE_FUNCTION_HOOKS_ENV: &str = "CLAUDE_CODE_ENABLE_FUNCTION_HOOKS";

/// [`build_agent_command`] の session 明示版（doc 46 P5 — slot は lane に 1 枚ではなく
/// session ごと）。`session` = **この slot が化身する session**（`None` = root）。
///
/// この 1 引数が決めるのは 4 つで、いずれも「root の値」ではなく**その session の値**である
/// ことが producer の正しさの核（root 決め打ちだと 2 本目の claude が root の会話を乗っ取る）:
///
/// | 決まるもの | 由来 |
/// |---|---|
/// | `VP_SESSION_KEY` | この session の key（hook がこれを名乗り、repo は報告 session に会話 id を書く、doc 40 §4-1） |
/// | engine（agent 起動の arm） | この session の entry の `agent` |
/// | resume id | この session の entry の `conversation` |
/// | replay 永続 | **全 slot** が session 別 file へ（doc 50 §4.6 A6、後述） |
///
/// replay（`replay_path`）は元々 root 限定だった。理由は「file が lane 単位の 1 本しかないので
/// 非 root に同じ file を渡すと 2 本の console が奪い合う」「非 root は再起動で復元されないので
/// **読み手のいない書き込み**になる」「lane GC が知る file は 1 本だけなので消し漏れが生まれる」。
/// **A6 でこの 3 つの前提すべてを解いた**:
///
/// - file は **session 単位**（`__<session>`）になり奪い合いが構造的に消えた
///   （身元を role にすると root 付け替えで再発する — [`crate::daemon::pty_slot::replay_file_path_session_in`]）
/// - 非 root term も boot で復元される（`lane::reconcile::reconcile_lane`、doc 53 §12）ので読み手が居る
/// - lane GC / Reset は prefix 掃き（`clear_replay_in`）で session file 群も消す
pub fn build_agent_command_for_session(
    agent_name: &str,
    addr: &LaneAddress,
    repo_dir: &Path,
    session: Option<crate::lane::session_registry::SessionKey>,
) -> AgentCommand {
    let repo_cwd = repo_dir.to_string_lossy().to_string();

    // doc 40 PR-3: VP_CWD / VP_SESSION は退役（repo 内読み手ゼロ + user statusline 消費なしを
    // 確認済み、doc 40 §8）。identity env は wire/hook が読む VP_REPO / VP_LANE +
    // session を名乗る VP_SESSION_KEY（registry load 後に push、doc 40 §4）。
    let mut env = vec![
        ("VP_REPO".into(), addr.repo.clone()),
        ("VP_LANE".into(), lane_label(addr).into()),
    ];
    // VP_PROFILE 分離: dev profile を子プロセス（claude の statusline / vp CLI 呼び出し）へ
    // 明示伝播する。 未設定 (brew) は push しない。
    if let Some(profile) = vp_paths::vp_profile() {
        env.push(("VP_PROFILE".into(), profile.to_string()));
    }
    // Claude Mods（function hooks、early access）を VP 配下の claude で常に ON にする。VP plugin
    // （plugin-vantage-point 0.25.0+）の hooks module = `vp now` 自動化 / wire 受領 ack は、この
    // flag が無いと読まれない。claude 側の gate は `env ?? GrowthBook` なので、ここで焼けば
    // rollout の前後に関わらず VP の lane では同じ挙動になる。claude 以外の engine には無意味な
    // env だが無害。gui（chat）側は `conversation::host::ClaudeHost::spawn` が同じ契約で焼く。
    env.push((CLAUDE_FUNCTION_HOOKS_ENV.into(), "1".into()));

    // mise trust footgun 回避（env-only、 mise は exec しない = 依存境界維持、 PR2 実機検証で発見）:
    // slot の shell = login shell 化により、 user rc の mise activate が新 worktree (`.vp/lanes/*`) の
    // 未 trust config に interactive prompt（"Trust them?"）を出して shell への入力を塞ぎ、 initial_input
    // （claude 起動 command）がダイアログに食われる。 lane cwd を MISE_TRUSTED_CONFIG_PATHS に
    // 足して抑止する（worktree の mise config は repo root と同一内容 = 信頼済みと同義）。
    // mise 不在環境では読まれない無害な env。 既存値には platform separator で追記。
    {
        let mut trusted: Vec<std::path::PathBuf> = std::env::var_os("MISE_TRUSTED_CONFIG_PATHS")
            .map(|v| std::env::split_paths(&v).collect())
            .unwrap_or_default();
        trusted.push(repo_dir.to_path_buf());
        if let Ok(joined) = std::env::join_paths(trusted) {
            env.push((
                "MISE_TRUSTED_CONFIG_PATHS".into(),
                joined.to_string_lossy().into_owned(),
            ));
        }
    }

    // doc 39 P1 → doc 40: resume id / 会話 id は **session registry の entry**（SSOT、doc 40 §5）。
    // 既定（`session=None`）で化身するのは root session（lane の人格）で、doc 46 P5 の producer
    // だけが非 root を名指しする。registry file 不在 = root=1 の N=1 特殊ケースで従来互換。
    // model も同じ entry の `SessionEntry.settings`（session 単位、2026-07-27 に per-lane file から
    // 移行、2026-09-21 に engine 別の settings へ）。
    let reg = crate::lane::session_registry::load(&addr.repo, lane_label(addr), agent_name);
    // A6 の後始末: 旧名 replay file（lane 単位）を現 root の session file へ 1 回だけ移設する。
    // slot の replay_path を決める経路はここ 1 本なので、移設もここに置けば取りこぼさない
    // （呼び手ごとに migration を書かせると 1 つ忘れる = [[normalize-at-module-boundary]]）。
    // 冪等・best-effort なので毎 spawn 通しても実質 `exists()` 1 回。
    crate::daemon::pty_slot::migrate_legacy_replay(&addr.repo, lane_label(addr), reg.root);
    // この slot が化身する session（`None` = root = 従来の全経路）。
    let key = session.unwrap_or(reg.root);
    let entry = reg.sessions.iter().find(|s| s.key == key);
    let conversation = entry.and_then(|s| s.conversation.clone());
    // doc 40 §4 / doc 46 P5: この slot が化身する session を子プロセスへ名乗らせる。
    // hook（`vp wire hook-check`）はこの値を報告に載せ、repo は**報告された session** に
    // 会話 id を書く（root 固定だと、同じ lane の 2 本目の claude が root の会話を上書きして
    // `--resume` が同居人の会話に化ける — doc 46 §3 の producer blocker）。
    env.push(("VP_SESSION_KEY".into(), key.to_string()));
    // doc 39 P4-A: slot に載る engine は **その session の agent** が決める（lane 作成時固定の
    // `agent_name` ではない）。cross-engine の Root 切替（picker）で root を別 engine の session に
    // 向けると、respawn する slot もその engine で立つ。spawn 全経路（boot / respawn / restart /
    // doc 46 P5 の producer）が この 1 箇所を通るため、engine 追従の修正点はここ一つで足りる。
    // entry 不在（registry 破損 / 指定 key が実在しない）は防御的に `agent_name` へ fallback。
    let effective_agent = entry.map(|s| s.agent.as_str()).unwrap_or(agent_name);
    #[cfg(not(windows))]
    let (program, args) = login_shell();
    #[cfg(windows)]
    let (program, args) = windows_shell(effective_agent, &mut env);

    // agent 名 → engine の対応表は EngineKind が SSOT（stringly 比較をここに散らさない）。
    // 選択鍵は effective_agent（= その session の engine、doc 39 P4-A）— lane 固定の agent_name
    // でなく session の agent で arm を選ぶことが cross-engine root 解禁の核。
    let initial_input = match crate::conversation::EngineKind::from_agent(effective_agent) {
        Some(crate::conversation::EngineKind::Claude) => {
            // 継続判定 pre-flight（doc 33 C2 の gui と対称化）: 会話が成立しなかった
            // 「幻 id」を `--resume` に渡さない。None に倒せば素の claude で立つ
            // （doc 53 §12.1 で `--continue` fallback は退役）。判定は transcript の実在でなく
            // 会話成立（`transcript_has_conversation`）— 発話ゼロでも meta-only transcript は
            // 書かれることがある（2026-07-27）。
            let resume_id = conversation
                .clone()
                .filter(|id| crate::lane::cc_session::transcript_has_conversation(id));
            // model / effort は **session の** registry entry の Claude settings を読む（tui/gui
            // 共有の intent。None = engine 既定 = 注入しない）。respawn（repo restart）でもここで
            // 毎回読むため、一度指定した設定は再起動をまたいで維持される（2026-07-27 に per-lane
            // `engine_model` file から session 紐づけへ移行 — mako 裁定、doc 50 session=Pane）。
            let settings = entry
                .and_then(|s| s.settings.as_ref())
                .and_then(crate::conversation::EngineSettings::claude)
                .cloned()
                .unwrap_or_default();
            // doc 53 §12.1: 「素で立てるか」は **registry の会話 id の有無だけ**で決まる。
            // 旧実装は `fresh || (key >= 2 && resume_id.is_none())` で、`--continue` 分岐が
            // 起点 lane × id 無しに存在したため「Reset 直後（id を捨てた）」と「初回（まだ
            // id が無い）」を区別する 1 bit（`fresh`）が要っていた。`--continue` 退役で
            // 両者は同じ「VP が会話を知らない」に畳まれ、呼び手の 1 bit が消える。
            let settings_arg = wire_hooks_settings_arg();
            #[cfg(windows)]
            // Windows PowerShell 5.1 strips unescaped double quotes in native argv.
            // Paths contain no double quotes. The inline JSON fallback needs to keep them.
            env.push((
                "VP_CLAUDE_SETTINGS".into(),
                windows_claude_settings_arg(&settings_arg),
            ));
            let cmd = claude_command(resume_id.as_deref(), &settings, &settings_arg);
            Some(format!("{}\r", cmd))
        }
        Some(crate::conversation::EngineKind::Codex) => {
            // doc 53 §12.1: resume 先は registry の会話 id 1 本（None = 素で立つ）。
            // 実際に PTY をホストする shell と同じ構文で command を注入する（doc 64）。
            Some(format!(
                "{}\r",
                codex_command(conversation.as_deref(), &program)
            ))
        }
        Some(crate::conversation::EngineKind::Grok) => {
            // doc 53 §12.1: resume 先は registry の会話 id 1 本（None = 素で立つ）。
            // 旧 `if fresh { 素 } else { resume }` は冗長だった — `grok_command(None)` は
            // 元から素の `grok` を返すので、呼び手の 1 bit は何も足していなかった。
            Some(format!("{}\r", grok_command(conversation.as_deref())))
        }
        Some(crate::conversation::EngineKind::OpenCode) => {
            // doc 53 §12.1: resume 先は registry の会話 id 1 本（None = 素で立つ）。
            // 旧 `if fresh { 素 } else { resume }` は冗長だった — `opencode_command(None)` は
            // 元から素の `opencode` を返すので、呼び手の 1 bit は何も足していなかった。
            Some(format!("{}\r", opencode_command(conversation.as_deref())))
        }
        Some(crate::conversation::EngineKind::Muse) => {
            let model = entry
                .and_then(|s| s.settings.as_ref())
                .and_then(crate::conversation::EngineSettings::muse)
                .and_then(|s| s.model.as_deref());
            Some(format!(
                "{}\r",
                muse_command(conversation.as_deref(), model)
            ))
        }
        Some(crate::conversation::EngineKind::Agy) => {
            // doc 88 §4: resume 先は registry の会話 id 1 本（None = 素の `agy` で立つ）。
            Some(format!("{}\r", agy_command(conversation.as_deref())))
        }
        Some(crate::conversation::EngineKind::Vpcode) => {
            // vpcode は TUI を持たない（gui 専用 engine — VCP §3 の -p oneshot は対話でない）。
            // tui slot は素の login shell に倒す = そこで `vpcode -p` を手打ちできる場所になる。
            None
        }
        None if effective_agent == "shell" => None,
        None => {
            // "tmux"（PR2 で退役）/ 撤去済み "cursor"（sweep 6.5）/ 未知 agent の
            // DB descriptor を shell 層で受ける（graceful degradation）。effective_agent は
            // root session の agent（cross-engine root で lane 固定 agent と食い違い得る）。
            tracing::warn!(
                "unknown/legacy agent '{}' (lane agent '{}') — slot の login shell で起動します (addr={})",
                effective_agent,
                agent_name,
                addr
            );
            None
        }
    };

    AgentCommand {
        program,
        args,
        initial_input,
        env,
        cwd: repo_cwd,
        // console replay の disk 永続 path（doc 50 §4.6 A6）。daemon 再起動をまたぐ画面復元に
        // 使う。**全 slot** が session 別 file を持つ（旧: root のみ）— A6 で root 以外の session も
        // term pane になれるため、非 root term の scrollback も daemon 再起動で残す。
        //
        // ⚠️ file の身元は **session**（`__<session>`）で、role（誰が root か）ではない。role で
        // 決めると root 付け替えで「新 root が旧 root の画面を seed」「新旧 2 本の slot が同じ
        // file を奪い合う」が起きる（[`crate::daemon::pty_slot::replay_file_path_session_in`]）。
        replay_path: Some(crate::daemon::pty_slot::replay_file_path_session(
            &addr.repo,
            lane_label(addr),
            key,
        )),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn muse_tui_model_and_untrusted_values() {
        let id = "01a21c8b-8008-7091-aa5d-2dafd79b8b0b";
        assert_eq!(
            muse_command(Some(id), Some("muse-ember-1.0")),
            format!(
                "muse --yolo --model 'muse-ember-1.0' resume '{id}' || muse --yolo --model 'muse-ember-1.0'"
            )
        );
        for bad in ["", "bad'; echo BAD", "x$(id)", "ses_123", "--help"] {
            assert_eq!(muse_command(Some(bad), None), "muse --yolo");
        }
        for bad in ["", "bad'; echo BAD", "$(id)", "--help"] {
            assert_eq!(muse_command(None, Some(bad)), "muse --yolo");
        }
    }

    #[test]
    fn muse_tui_fresh_and_resume() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp-muse");
        let cmd = build_agent_command("muse", &addr, Path::new("/tmp"));
        assert_eq!(cmd.initial_input.as_deref(), Some("muse --yolo\r"));
        crate::lane::session_registry::set_conversation(
            "vp-muse",
            "lead",
            "muse",
            1,
            Some("01a21c8b-8008-7091-aa5d-2dafd79b8b0b"),
        )
        .unwrap();
        crate::lane::session_registry::set_model(
            "vp-muse",
            "lead",
            "muse",
            1,
            Some("muse-ember-1.0"),
        )
        .unwrap();
        let modeled = build_agent_command("muse", &addr, Path::new("/tmp"));
        assert_eq!(
            modeled.initial_input.as_deref(),
            Some(
                "muse --yolo --model 'muse-ember-1.0' resume '01a21c8b-8008-7091-aa5d-2dafd79b8b0b' || muse --yolo --model 'muse-ember-1.0'\r"
            )
        );
        crate::lane::session_registry::set_model("vp-muse", "lead", "muse", 1, None).unwrap();
        let resumed = build_agent_command("muse", &addr, Path::new("/tmp"));
        assert_eq!(
            resumed.initial_input.as_deref(),
            Some("muse --yolo resume '01a21c8b-8008-7091-aa5d-2dafd79b8b0b' || muse --yolo\r")
        );
    }
    use super::*;

    // Console must own the writer rather than leaving it in the shared daemon.
    #[cfg(unix)]
    #[test]
    fn codex_console_uses_owned_server_for_fresh_and_resume() {
        for resume in [None, Some("01a08ffe-b1f3-7e52-98f0-830c87a5d4b1")] {
            let script = format!(
                "codex() {{ for arg in \"$@\"; do if [ \"$arg\" = --no-daemon ]; then return 0; fi; done; return 73; }}; {}",
                codex_command(resume, "/bin/sh")
            );
            let status = std::process::Command::new("/bin/sh")
                .args(["-c", &script])
                .status()
                .unwrap();
            assert!(
                status.success(),
                "Console must opt out of the shared writer: {resume:?}"
            );
        }
    }

    // PR #1119 team-b: run with SHELL=fish; CI installs fish and runs this explicitly.
    #[cfg(unix)]
    #[test]
    #[ignore = "requires fish 3.1+ and SHELL=fish"]
    fn codex_console_fish_launch_preserves_alias_environment_and_status() {
        let state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp-fish-test");
        let thread = "01a09005-f22f-7dd3-9e7b-0ad53926478b";
        for resume in [None, Some(thread)] {
            crate::lane::session_registry::set_conversation(
                "vp-fish-test",
                "lead",
                "codex",
                1,
                resume,
            )
            .unwrap();
            let command = build_agent_command_for_session("codex", &addr, state.path(), Some(1));
            assert_eq!(Path::new(&command.program).file_name().unwrap(), "fish");
            let invocation = command.initial_input.unwrap();
            let expected_status = if resume.is_some() { 42 } else { 0 };
            let expected_call = match resume {
                Some(id) => format!("VP_FISH_CALL:resume:--no-daemon:{id}"),
                None => "VP_FISH_CALL:--no-daemon".into(),
            };
            let expected_call = format!(
                "{expected_call}:-c:tui.notifications=[\"agent-turn-complete\"]:-c:tui.notification_method=\"osc9\":-c:tui.notification_condition=\"always\""
            );
            for previous in [None, Some("previous-engine")] {
                let parent_check = if previous.is_some() {
                    "test \"$VP_HOOK_ENGINE\" = previous-engine"
                } else {
                    "not set -q VP_HOOK_ENGINE"
                };
                let script = format!(
                    "function vp_codex_test\n\
                       test \"$VP_HOOK_ENGINE\" = codex; or return 80\n\
                       printf 'VP_FISH_CALL:%s\\n' (string join ':' -- $argv)\n\
                       return {expected_status}\n\
                     end\n\
                     alias codex vp_codex_test\n\
                     {}\n\
                     set -l vp_test_status $status\n\
                     {parent_check}; or exit 81\n\
                     exit $vp_test_status",
                    invocation.trim_end()
                );
                let mut fish = std::process::Command::new(&command.program);
                fish.args(["--no-config", "-c", &script]);
                match previous {
                    Some(value) => {
                        fish.env("VP_HOOK_ENGINE", value);
                    }
                    None => {
                        fish.env_remove("VP_HOOK_ENGINE");
                    }
                }
                let output = fish.output().expect("run fish Console regression test");
                assert_eq!(
                    output.status.code(),
                    Some(expected_status),
                    "resume={resume:?}, previous={previous:?}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(
                    String::from_utf8_lossy(&output.stdout).trim(),
                    expected_call
                );
            }
        }
    }

    // mem_1CewV2A7phkmfC4rgi1NxC: a failed resume must leave the saved conversation recoverable.
    #[cfg(unix)]
    #[test]
    fn codex_console_resume_failure_does_not_start_fresh() {
        let script = format!(
            "codex() {{ if [ \"$1\" = resume ]; then return 42; fi; return 0; }}; {}",
            codex_command(Some("01a08ffe-b1f3-7e52-98f0-830c87a5d4b1"), "/bin/sh")
        );
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .status()
            .expect("execute generated Console command");
        assert_eq!(
            status.code(),
            Some(42),
            "resume failure must remain visible"
        );
    }

    #[cfg(unix)]
    #[test]
    fn codex_console_engine_marker_is_scoped_to_codex() {
        let script = format!(
            "codex() {{ test \"$VP_HOOK_ENGINE\" = codex; }}; {} && test -z \"${{VP_HOOK_ENGINE+x}}\"",
            codex_command(None, "/bin/sh")
        );
        assert!(
            std::process::Command::new("/bin/sh")
                .args(["-c", &script])
                .env_remove("VP_HOOK_ENGINE")
                .status()
                .unwrap()
                .success()
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_powershell_passes_claude_settings_as_one_native_argument() {
        let (shell, _) = windows_shell("shell", &mut Vec::new());
        // git's config round-trip exercises a native Windows argv parser.
        for value in [WIRE_HOOKS, r"C:\a b\someone's settings.json"] {
            let output = std::process::Command::new(&shell)
                .args([
                    "-NoProfile",
                    "-Command",
                    "git -c ('vp.probe=' + $env:VP_CLAUDE_SETTINGS) config --get vp.probe",
                ])
                .env("VP_CLAUDE_SETTINGS", windows_claude_settings_arg(value))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let actual = String::from_utf8(output.stdout).unwrap();
            if value == WIRE_HOOKS {
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(actual.trim()).unwrap(),
                    serde_json::from_str::<serde_json::Value>(value).unwrap()
                );
            } else {
                assert_eq!(actual.trim_end(), value);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_shell_and_primary_consoles_start_in_powershell() {
        let _state = crate::test_env::state_dir();
        for engine in ["shell", "claude", "codex", "agy"] {
            let cmd = build_agent_command(engine, &LaneAddress::root(engine), Path::new("/tmp"));
            assert!(
                cmd.program.to_ascii_lowercase().ends_with("powershell.exe"),
                "{engine}: {}",
                cmd.program
            );
        }
    }
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires installed Claude, Codex and agy CLIs"]
    async fn windows_real_primary_console_launch() {
        let state = crate::test_env::state_dir_async().await;
        for engine in ["claude", "codex", "agy"] {
            let cmd = build_agent_command(
                engine,
                &LaneAddress::root(&format!("vptest-windows-{engine}")),
                state.path(),
            );
            let (mut slot, mut rx) = spawn_agent(&cmd, 120, 36).unwrap();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(35);
            let mut terminal = crate::terminal::TerminalState::new(120, 36);
            let mut screen = String::new();
            let markers: &[&str] = match engine {
                "claude" => &[
                    "accessing workspace:",
                    "do you trust",
                    "welcome to claude code",
                ],
                "codex" => &["openai codex", "trust the contents", "sign in with chatgpt"],
                _ => &[
                    "antigravity cli",
                    "sign in with google",
                    "welcome to antigravity",
                ],
            };
            loop {
                let Ok(Ok(bytes)) = tokio::time::timeout_at(deadline, rx.recv()).await else {
                    panic!("{engine} TUI did not appear:\n{screen}");
                };
                terminal.feed_bytes(&bytes);
                screen = terminal
                    .snapshot()
                    .cells
                    .iter()
                    .map(|row| row.iter().map(|cell| cell.ch).collect::<String>())
                    .collect::<Vec<_>>()
                    .join("\n")
                    .to_lowercase();
                if let Some(marker) = markers.iter().find(|marker| screen.contains(**marker)) {
                    eprintln!("{engine}: TUI rendered ({marker})");
                    break;
                }
            }
            slot.write(b"\x03").unwrap();
        }
    }

    /// slot の shell は login shell、 cwd は repo dir（旧 install-root ダンスの廃止を固定）。
    #[test]
    fn build_stand_command_floor_is_login_shell_at_repo_dir() {
        // build_agent_command は registry を読む（doc 39 P4-A: slot の engine は root session の
        // agent に追従）。実 vp_state_dir の main registry を拾わないよう tempdir に隔離する
        // （sibling の build_agent_command テスト群と同じ規律 — 未隔離だと実 registry の root=conversation を
        // 拾い「shell なのに claude を注入」になって間欠 fail する）。
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        let cmd = build_agent_command("shell", &addr, Path::new("/work/vp"));
        assert_eq!(
            cmd.cwd, "/work/vp",
            "cwd は repo dir 直（install root ではない）"
        );
        assert!(cmd.initial_input.is_none(), "shell agent は shell のみ");
        #[cfg(not(windows))]
        assert!(
            cmd.args.contains(&"-l".to_string()),
            "slot の shell は login shell (-l)、 got: {:?}",
            cmd.args
        );
    }

    /// VP_* env が注入されること（doc 40 PR-3: VP_CWD / VP_SESSION は退役 — 注入されないことも固定）。
    #[test]
    fn build_stand_command_injects_vp_env() {
        // build_agent_command は registry を読む — 実 vp_state_dir を拾わないよう隔離（sibling 規律）。
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::sub("vantage-point", "sub");
        let cmd = build_agent_command("claude", &addr, Path::new("/work/vp"));

        let env: std::collections::HashMap<_, _> = cmd.env.iter().cloned().collect();
        assert!(
            !env.contains_key("VP_CWD") && !env.contains_key("VP_SESSION"),
            "退役済み env は注入しない（doc 40 PR-3）"
        );
        assert_eq!(
            env.get("VP_REPO").map(String::as_str),
            Some("vantage-point")
        );
        assert_eq!(env.get("VP_LANE").map(String::as_str), Some("sub"));
        // doc 40 §4: slot が化身する session を名乗る env（registry 不在 = root=1）。
        assert_eq!(
            env.get("VP_SESSION_KEY").map(String::as_str),
            Some("1"),
            "hook が「自分がどの session か」を名乗るための identity"
        );
        // mise trust footgun 回避: lane cwd が MISE_TRUSTED_CONFIG_PATHS に含まれる
        assert!(
            env.get("MISE_TRUSTED_CONFIG_PATHS")
                .is_some_and(|v| v.contains("/work/vp")),
            "lane cwd が mise trust に含まれるはず: {:?}",
            env.get("MISE_TRUSTED_CONFIG_PATHS")
        );
        // Claude Mods: VP plugin の hooks module が読まれるための flag（2026-09-17）
        assert_eq!(
            env.get(CLAUDE_FUNCTION_HOOKS_ENV).map(String::as_str),
            Some("1"),
            "VP 配下の claude は function hooks を常に ON"
        );
    }

    /// `VP_SESSION_KEY` は「slot が化身する session」に追従する（lane 固定の 1 ではない）。
    /// root を #2 に移した lane で spawn すると、その claude の hook は #2 を名乗る
    /// = 会話 id が #2 に記録される（doc 40 §4 / doc 46 P5）。
    #[test]
    fn session_key_env_follows_the_root_session() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        crate::lane::session_registry::create_root(
            "vp",
            "lead",
            "claude",
            "claude",
            crate::lane::session_registry::SessionMode::Tui,
        )
        .expect("create_root #2");
        let cmd = build_agent_command("claude", &addr, Path::new("/tmp"));
        let env: std::collections::HashMap<_, _> = cmd.env.iter().cloned().collect();
        assert_eq!(
            env.get("VP_SESSION_KEY").map(String::as_str),
            Some("2"),
            "root を移したら slot が名乗る session も移る"
        );
    }

    /// doc 46 P5 producer の核: 指名した session の **entry がすべてを決める**（root ではない）。
    ///
    /// root(#1) = conversation（会話 id 付き）の lane で、同居人 #2（codex）の slot を組むと:
    /// - `VP_SESSION_KEY` は **2**（hook がこれを名乗る → 会話 id は #2 に記録され、root の
    ///   `--resume` が同居人の会話に化けない = doc 46 §3 の producer blocker の解）
    /// - engine は **codex**（root の claude に引きずられない）
    /// - resume は **#2 の会話 id**（root の id を継がない）
    /// - replay の disk 永続は **root だけ**（lane 単位の 1 file を 2 本で奪い合わせない）
    #[test]
    fn slot_command_follows_the_named_session_not_root() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        // root(#1) = conversation に会話 id を持たせる（混入したら判るよう別 id）。
        crate::lane::session_registry::set_conversation(
            "vp",
            "lead",
            "claude",
            1,
            Some("11111111-1111-1111-1111-111111111111"),
        )
        .expect("root の会話 id");
        // 同居人 #2 = codex（producer が採番するのと同じ形: Mode=Tui / 非 focus）。
        let key = crate::lane::session_registry::create(
            "vp",
            "lead",
            "claude",
            "codex",
            crate::lane::session_registry::SessionMode::Tui,
            false,
        )
        .expect("create #2");
        crate::lane::session_registry::set_conversation(
            "vp",
            "lead",
            "claude",
            key,
            Some("01999999-9999-7999-8999-999999999999"),
        )
        .expect("#2 の会話 id");

        let cmd = build_agent_command_for_session("claude", &addr, Path::new("/tmp"), Some(key));
        let env: std::collections::HashMap<_, _> = cmd.env.iter().cloned().collect();
        assert_eq!(
            env.get("VP_SESSION_KEY").map(String::as_str),
            Some("2"),
            "slot は自分の session を名乗る（root 決め打ちではない）"
        );
        let input = cmd.initial_input.expect("codex は initial_input あり");
        assert!(
            input.contains("codex ")
                && input.contains("VP_HOOK_ENGINE")
                && !input.contains("claude"),
            "engine は #2 の agent（root の claude ではない）: {input}"
        );
        assert!(
            input.contains("01999999-9999-7999-8999-999999999999")
                && !input.contains("11111111-1111-1111-1111-111111111111"),
            "resume は #2 の会話 id（root の id を継がない）: {input}"
        );
        // doc 50 §4.6 A6: 非 root slot も replay を disk に持つ（term pane になれるため）。
        // ただし root の旧名ではなく session suffix 付き `<repo>__<lane>__<session>`。
        let non_root_replay = cmd
            .replay_path
            .as_ref()
            .expect("非 root slot も replay を disk に持つ (A6)");
        assert!(
            non_root_replay
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with("__2")),
            "非 root は session suffix 付き file: {non_root_replay:?}"
        );

        // 同じ lane の root 版（session 省略）は従来どおり #1 / claude / replay あり（旧名継承）。
        let root_cmd = build_agent_command("claude", &addr, Path::new("/tmp"));
        let root_env: std::collections::HashMap<_, _> = root_cmd.env.iter().cloned().collect();
        assert_eq!(
            root_env.get("VP_SESSION_KEY").map(String::as_str),
            Some("1")
        );
        assert!(
            root_cmd
                .initial_input
                .as_deref()
                .is_some_and(|i| i.starts_with("claude")),
            "root は claude のまま（同居人の engine に引きずられない）"
        );
        let root_replay = root_cmd
            .replay_path
            .as_ref()
            .expect("root slot は従来どおり replay を disk に永続する");
        // team-b 6 回目 2026-07-25: **root も session suffix**（旧: root だけ lane 単位の旧名）。
        // file の身元を role に縛ると、root 付け替えで新 root が旧 root の画面を seed し、
        // 旧 root の生存 slot と同じ file を奪い合う（`replay_file_path_session_in` の doc）。
        assert!(
            root_replay
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with("__1")),
            "root も自分の session file を持つ（role ではなく identity で決まる）: {root_replay:?}"
        );
        assert_ne!(
            non_root_replay, root_replay,
            "root と非 root は別 file（同一 file を奪い合わない）"
        );
    }

    /// doc 39 P2: 未発話の非 #1 root（VP が作った新品 session）は `--continue` に落とさない。
    /// main + id なしの `--continue` fallback は session #1 専用の互換層 — 非 #1 root で
    /// 踏むと cwd 最新拾いが旧 root の会話を新 root に混入させる（moody 指摘の Bare 失敗後
    /// Resume 復帰経路）。bare 起動に倒すことを固定する。
    #[test]
    fn unspoken_non_first_root_spawns_bare_not_continue() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        // root を #2（新品、record 無し）へ — tui ✨ New 直後の registry 状態。
        crate::lane::session_registry::create_root(
            "vp",
            "lead",
            "claude",
            "claude",
            crate::lane::session_registry::SessionMode::Tui,
        )
        .expect("create_root");
        let cmd = build_agent_command("claude", &addr, Path::new("/tmp"));
        let input = cmd
            .initial_input
            .expect("conversation は initial_input あり");
        assert!(
            !input.contains("--continue") && !input.contains("--resume"),
            "未発話の非 #1 root は bare 起動（--continue/--resume なし）: {input}"
        );
        assert!(input.starts_with("claude"), "claude 起動 command: {input}");
    }

    /// conversation は claude を initial_input で注入（wire hook 同梱）。
    #[test]
    fn conversation_injects_claude_via_initial_input() {
        // `--settings` は state dir の file path（実 dir に書かないよう test env に向ける）
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::sub("vp", "w1");
        let cmd = build_agent_command("claude", &addr, Path::new("/tmp"));
        let input = cmd
            .initial_input
            .expect("conversation は initial_input あり");
        assert!(input.starts_with("claude"), "claude 起動 command: {input}");
        assert!(
            input.contains("--settings ")
                && (input.contains("wire-hooks.json")
                    || cmd
                        .env
                        .iter()
                        .any(|(k, v)| k == "VP_CLAUDE_SETTINGS" && v.ends_with("wire-hooks.json"))),
            "wire hook は settings file 経由で同梱: {input}"
        );
        assert!(input.ends_with('\r'), "Enter (CR) で submit: {input:?}");
    }

    /// 退役 agent ("tmux") / 未知 agent は shell 層に graceful 吸収。
    #[test]
    fn legacy_and_unknown_stands_fall_back_to_floor() {
        // build_agent_command は registry を読む（doc 39 P4-A: slot の engine は root agent 追従）。
        // 実 vp_state_dir の main registry（root=conversation）を拾うと未知 agent でも claude 注入に
        // なるため、tempdir に隔離して「未知 agent → shell のみ」の意図を検証する（sibling 規律）。
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        for agent in ["tmux", "opus-xhigh"] {
            let cmd = build_agent_command(agent, &addr, Path::new("/tmp"));
            assert!(
                cmd.initial_input.is_none(),
                "{agent} は shell のみ（initial_input なし）"
            );
        }
    }

    /// doc 53 §12.1: claude_command の分岐は **会話 id の有無 1 本**。
    ///
    /// 旧実装は `(起点 lane か, id の有無)` の 2 軸 3 分岐で、起点 lane × id 無しだけ
    /// `--continue`（cwd の最新会話）だった。**この枝を退役**したので、lane の種類は
    /// 起動 command に影響しない（= 呼び手が「どの lane か」を渡す必要も消えた）。
    #[test]
    fn claude_command_branches_on_conversation_id_only() {
        // id あり → --resume '<id>' || resume-failed || fresh
        let resume = claude_command(Some("abc-123"), &Default::default(), WIRE_HOOKS);
        assert!(resume.contains("--resume 'abc-123'"), "{resume}");
        assert!(
            resume.contains(if cfg!(windows) { "if (-not $?)" } else { "||" }),
            "session 消失時の fresh fallback: {resume}"
        );
        // F4 観測装置: fallback 進入は無音にしない（解剖 memory cc-session-pointer-self-destruction）
        assert!(
            resume.contains("vp lane resume-failed 'abc-123'"),
            "resume 失敗の観測中継が chain に入る: {resume}"
        );

        // id なし → 素の claude（**`--continue` は使わない** — VP が知らない会話は継がない）
        let fresh = claude_command(None, &Default::default(), WIRE_HOOKS);
        assert!(
            !fresh.contains("--continue"),
            "cwd の最新会話を推測で拾わない（doc 53 §12.1）: {fresh}"
        );
        assert!(!fresh.contains("--resume"), "{fresh}");
        // 失敗するものが無い = 観測中継も入らない
        assert!(!fresh.contains("resume-failed"), "{fresh}");
    }

    /// 不正な session id（quote 破り / 空）は resume に採用されない。
    #[test]
    fn unsafe_session_ids_are_rejected() {
        for bad in ["", "a'b", "x;rm -rf /", "id with space"] {
            let cmd = claude_command(Some(bad), &Default::default(), WIRE_HOOKS);
            assert!(
                !cmd.contains("--resume"),
                "不正 id '{bad}' は resume に使わない: {cmd}"
            );
        }
    }

    /// test 用: model だけ指定した ClaudeSettings。
    fn model(m: &str) -> crate::conversation::claude_settings::ClaudeSettings {
        crate::conversation::claude_settings::ClaudeSettings {
            model: Some(m.to_string()),
            effort: None,
        }
    }

    /// effort 指定（PR-2、2026-09-21）: model と同じく全分岐の全 claude 起動に `--effort` が乗る。
    #[test]
    fn effort_flag_injected_next_to_model() {
        let s = crate::conversation::claude_settings::ClaudeSettings {
            model: Some("sonnet".into()),
            effort: Some("high".into()),
        };
        let resume = claude_command(Some("abc-123"), &s, WIRE_HOOKS);
        assert_eq!(
            resume.matches("--model sonnet --effort high ").count(),
            2,
            "{resume}"
        );
        let only_effort = claude_command(
            None,
            &crate::conversation::claude_settings::ClaudeSettings {
                model: None,
                effort: Some("max".into()),
            },
            WIRE_HOOKS,
        );
        assert_eq!(
            only_effort,
            if cfg!(windows) {
                "claude --effort max --settings $env:VP_CLAUDE_SETTINGS".to_owned()
            } else {
                format!("claude --effort max --settings '{WIRE_HOOKS}'")
            }
        );
        let bad = claude_command(
            None,
            &crate::conversation::claude_settings::ClaudeSettings {
                model: None,
                effort: Some("ultra; rm -rf /".into()),
            },
            WIRE_HOOKS,
        );
        assert!(
            !bad.contains("--effort"),
            "語彙外の effort は注入しない: {bad}"
        );
    }

    /// model 指定（co-evolution #1）: 全分岐の全 claude 起動に `--model <alias>` が乗る。
    #[test]
    fn model_flag_injected_into_all_claude_invocations() {
        // fresh: 単一 claude に --model
        let fresh = claude_command(None, &model("sonnet"), WIRE_HOOKS);
        assert_eq!(
            fresh,
            if cfg!(windows) {
                "claude --model sonnet --settings $env:VP_CLAUDE_SETTINGS".to_owned()
            } else {
                format!("claude --model sonnet --settings '{WIRE_HOOKS}'")
            },
            "fresh は --model 付き単一 claude: {fresh}"
        );

        // resume: 主 claude と `||` fallback 先の fresh、 両方に --model が乗る
        let resume = claude_command(Some("abc-123"), &model("opus"), WIRE_HOOKS);
        assert_eq!(
            resume.matches("--model opus").count(),
            2,
            "resume 主 + fallback fresh の両方に --model: {resume}"
        );
        assert!(
            resume.contains("--model opus --resume 'abc-123'"),
            "{resume}"
        );

        // id 無し（素の claude）にも --model が乗る。doc 53 §12.1 で `--continue` 枝が
        // 消えたので、ここは fallback を持たない単一 command = 1 回だけ。
        let bare = claude_command(None, &model("claude-fable-5-1"), WIRE_HOOKS);
        assert_eq!(
            bare.matches("--model claude-fable-5-1").count(),
            1,
            "{bare}"
        );
    }

    /// 不正な model 名（injection 形 / 空 / 先頭 `-`）は `--model` に採用されない。
    #[test]
    fn unsafe_models_are_rejected() {
        for bad in ["", "opus --dangerously", "a;rm -rf /", "-x", "mo del"] {
            let cmd = claude_command(None, &model(bad), WIRE_HOOKS);
            assert!(
                !cmd.contains("--model"),
                "不正 model '{bad}' は --model に使わない: {cmd}"
            );
        }
    }

    /// WIRE_HOOKS は妥当な JSON かつ single quote を含まない（`'…'` 埋め込みの前提条件）。
    /// raw string literal はコンパイル時に検証されず、壊れると lane 起動の実機でしか発覚しない。
    #[test]
    fn wire_hooks_is_valid_json_without_single_quotes() {
        let parsed: serde_json::Value =
            serde_json::from_str(WIRE_HOOKS).expect("WIRE_HOOKS は妥当な JSON");
        assert!(
            parsed.pointer("/hooks/UserPromptSubmit").is_some(),
            "UserPromptSubmit hook を含む: {parsed}"
        );
        assert!(
            parsed.pointer("/hooks/SessionStart").is_some(),
            "SessionStart hook（doc 40 Issued 報告 = 発行時点の eager 表示）を含む: {parsed}"
        );
        assert!(
            !WIRE_HOOKS.contains('\''),
            "single quote を含むと `--settings '...'` の quote が破れる"
        );
    }

    /// doc 53 §12.1: **registry に会話 id が無い session は素の claude で立つ**
    /// （builder 経由の統合確認 — `--continue` 退役でここが lane の種類に依らなくなった）。
    ///
    /// ⚠️ **state 隔離が必須**（team-b 指摘 2026-07-25）。旧テストは `fresh: bool` を渡して
    /// いた時代のもので、`claude_command` が `if fresh { return }` を **resume_id を見る前**に
    /// 通っていたため実 registry に依存しなかった。引数が消えて分岐が registry 直読み 1 本に
    /// なった今、隔離を欠くと**この開発機の実 state**（repo 名が文字通り `"vp"`）を読み、
    /// 会話 id が記録されている限り毎回落ちる（CI は空なので通る = 開発機だけ赤）。
    /// [[dev-machine-masks-ci-failure]] の逆向き — 環境依存を持ち込んだ側。
    #[test]
    fn session_without_conversation_spawns_bare_via_builder() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        let cmd = build_agent_command("claude", &addr, Path::new("/tmp"));
        let input = cmd
            .initial_input
            .expect("conversation は initial_input あり");
        assert!(
            !input.contains("--resume") && !input.contains("--continue"),
            "会話 id が無ければ素の claude（cwd の最新を推測で拾わない）: {input}"
        );
    }

    /// opencode の tui 起動（doc 43 §4）: id 有りは `-s '<id>' || opencode` 指名 resume、
    /// id 無しは素の opencode。injection 形 / grok 形（underscore 無し）の id は resume に採らない。
    #[test]
    fn opencode_command_variants() {
        // 実測形式（ses_ prefix + 英数字）→ `-s '<id>'` 指名 + fallback
        let resume = opencode_command(Some("ses_089ead04bffe5oIJcQTHwwTZo8"));
        assert_eq!(
            resume, "opencode -s 'ses_089ead04bffe5oIJcQTHwwTZo8' || opencode",
            "id 有りは指名 resume + 素の opencode fallback: {resume}"
        );
        // id 無し → 素の opencode（新規会話）
        assert_eq!(opencode_command(None), "opencode");
        // injection 形 / prefix 欠落は resume に採らない（is_safe_opencode_session_id 防壁）
        for bad in ["ses_bad'; rm", "089ead04", "ses_", ""] {
            let cmd = opencode_command(Some(bad));
            assert_eq!(cmd, "opencode", "不正 id '{bad}' は素の opencode: {cmd}");
        }
        assert!(is_safe_opencode_session_id(
            "ses_089ead04bffe5oIJcQTHwwTZo8"
        ));
        assert!(!is_safe_opencode_session_id("089ead04"), "ses_ prefix 必須");
    }

    /// build_agent_command（opencode agent）: fresh は素の opencode、非 fresh は registry の
    /// 会話 id 有無で resume 分岐。model flag は注入しない（opencode config が SSOT、doc 43 §3）。
    #[test]
    fn build_stand_command_opencode_arm() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        // 会話 id 未記録 → 素の opencode（新規会話）。model / provider flag は無い。
        let cmd = build_agent_command("opencode", &addr, Path::new("/tmp"));
        let input = cmd.initial_input.expect("opencode は initial_input あり");
        assert!(input.starts_with("opencode"), "opencode 起動: {input}");
        assert!(
            !input.contains("-m ") && !input.contains("--model"),
            "model は opencode config 管理（VP は注入しない）: {input}"
        );
        assert!(input.ends_with('\r'), "Enter (CR) で submit: {input:?}");
        // fresh も素の opencode（registry-native なので clear 対象の旧 store が無い）。
        let fresh = build_agent_command("opencode", &addr, Path::new("/tmp"));
        assert_eq!(fresh.initial_input.as_deref(), Some("opencode\r"));
    }

    /// agy の tui 起動（doc 88 §4）: id 有りは `--conversation '<id>' || agy` 指名 resume、
    /// id 無しは素の agy。injection 形の id は resume に採らない。
    #[test]
    fn agy_command_variants() {
        let resume = agy_command(Some("29fa9ed4-cd23-429f-9a63-a5d490b0d9b3"));
        assert_eq!(
            resume,
            if cfg!(windows) {
                "agy --conversation '29fa9ed4-cd23-429f-9a63-a5d490b0d9b3'; if (-not $?) { agy }"
            } else {
                "agy --conversation '29fa9ed4-cd23-429f-9a63-a5d490b0d9b3' || agy"
            },
            "id 有りは指名 resume + 素の agy fallback: {resume}"
        );
        assert_eq!(agy_command(None), "agy");
        for bad in ["bad'; rm", "ses_089ead04", ""] {
            let cmd = agy_command(Some(bad));
            assert_eq!(cmd, "agy", "不正 id '{bad}' は素の agy: {cmd}");
        }
    }

    /// build_agent_command（agy agent）: 会話 id 未記録は素の agy、記録済みは `--conversation` resume。
    #[test]
    fn build_stand_command_agy_arm() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp-agy");
        let cmd = build_agent_command("agy", &addr, Path::new("/tmp"));
        assert_eq!(cmd.initial_input.as_deref(), Some("agy\r"));

        crate::lane::session_registry::set_conversation(
            "vp-agy",
            "lead",
            "agy",
            1,
            Some("29fa9ed4-cd23-429f-9a63-a5d490b0d9b3"),
        )
        .expect("set agy conversation");
        let resumed = build_agent_command("agy", &addr, Path::new("/tmp"));
        assert_eq!(
            resumed.initial_input.as_deref(),
            Some(
                format!(
                    "{}\r",
                    agy_command(Some("29fa9ed4-cd23-429f-9a63-a5d490b0d9b3"))
                )
                .as_str()
            )
        );
    }

    /// 撤去済み agent（`"cursor"` — sweep 6.5）の DB descriptor は slot の login shell で graceful に
    /// 受ける（engine 注入なし = `initial_input` は None、warn ログのみ）。
    #[test]
    fn removed_stand_falls_back_to_bare_floor() {
        // build_agent_command は registry を読む — 実 main registry を拾わないよう隔離（sibling 規律）。
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        let cmd = build_agent_command("cursor", &addr, Path::new("/tmp"));
        #[cfg(not(windows))]
        assert!(
            cmd.args.contains(&"-l".to_string()),
            "slot の shell は login shell (-l)、 got: {:?}",
            cmd.args
        );
        assert!(
            cmd.initial_input.is_none(),
            "撤去済み agent は engine を注入せず shell のみ、 got: {:?}",
            cmd.initial_input
        );
    }

    /// doc 39 P4-A: slot の engine は lane 固定 agent でなく **root session の agent** で決まる。
    /// lane agent=conversation でも root を codex session に向けたら slot は codex が立つ（cross-engine の
    /// Root 切替後の respawn 追従）。effective_agent の解決が engine arm 選択に効くことを固定する。
    #[test]
    fn build_stand_command_follows_root_session_engine() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        // lane agent=conversation だが root(#2) を codex に向ける（picker の cross-engine 切替後の registry）。
        crate::lane::session_registry::create_root(
            "vp",
            "lead",
            "claude",
            "codex",
            crate::lane::session_registry::SessionMode::Tui,
        )
        .expect("create_root codex");
        let cmd = build_agent_command("claude", &addr, Path::new("/tmp"));
        let input = cmd.initial_input.expect("codex root は initial_input あり");
        assert!(
            input.contains("codex ")
                && input.contains("VP_HOOK_ENGINE")
                && !input.contains("claude"),
            "root が codex なら slot は codex 起動（lane agent=conversation に引きずられない）: {input}"
        );
    }

    /// doc 39 P4-A: root entry の agent が legacy / 撤去済み engine（cursor 等）なら、lane agent が
    /// conversation でも shell 層に graceful fallback する（engine 注入なし = initial_input は None）。
    #[test]
    fn build_stand_command_root_legacy_stand_falls_back_to_floor() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        // lane agent=conversation だが root(#2) を撤去済み "cursor" に向ける（disk に残る legacy 値の再現）。
        crate::lane::session_registry::create_root(
            "vp",
            "lead",
            "claude",
            "cursor",
            crate::lane::session_registry::SessionMode::Tui,
        )
        .expect("create_root cursor");
        let cmd = build_agent_command("claude", &addr, Path::new("/tmp"));
        assert!(
            cmd.initial_input.is_none(),
            "未知 root agent は engine を注入せず shell のみ、 got: {:?}",
            cmd.initial_input
        );
    }

    /// `--settings` は file path（短い）。無ければ書き、古ければ書き直し、同じなら触らない。
    #[test]
    fn wire_hooks_settings_arg_writes_file_once_and_refreshes_stale() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let arg = wire_hooks_settings_arg_in(base);
        let path = base.join("claude").join("wire-hooks.json");
        assert_eq!(arg, path.to_str().unwrap(), "path を返す");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), WIRE_HOOKS);
        let mtime1 = std::fs::metadata(&path).unwrap().modified().unwrap();
        // 同じ中身なら触らない
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(wire_hooks_settings_arg_in(base), arg);
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            mtime1
        );
        // 古い中身（旧版の hook）は書き直す
        std::fs::write(&path, "{}").unwrap();
        assert_eq!(wire_hooks_settings_arg_in(base), arg);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), WIRE_HOOKS);
        // 注入行が inline JSON より短いこと（本来の目的）
        let line = claude_command(Some("abc-123"), &Default::default(), &arg);
        let inline = claude_command(Some("abc-123"), &Default::default(), WIRE_HOOKS);
        #[cfg(windows)]
        assert_eq!(
            line, inline,
            "Windows passes settings through the environment"
        );
        #[cfg(not(windows))]
        assert!(
            !line.contains("hook-check") && line.len() < inline.len(),
            "{} vs {}",
            line.len(),
            inline.len()
        );
    }
}
