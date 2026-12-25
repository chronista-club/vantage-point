use std::path::Path;

use anyhow::Result;
use tokio::sync::broadcast;

use super::lane::LaneAddress;
use crate::conversation::{EngineKind, claude_settings, engine_profile};
use crate::daemon::pty_slot::PtySlot;
use crate::lane::engine_model::is_valid_model;

const WIRE_HOOKS: &str = r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"vp wire hook-check"}]}],"UserPromptSubmit":[{"hooks":[{"type":"command","command":"vp wire hook-check"}]}]}}"#;

#[derive(Debug, Clone)]
pub struct AgentCommand {
    pub program: String,
    pub args: Vec<String>,
    pub initial_input: Option<String>,
    pub env: Vec<(String, String)>,
    pub cwd: String,
    pub replay_path: Option<std::path::PathBuf>,
}

const EARLY_EXIT_CHECK_MS: u64 = 800;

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

    // type-ahead は PTY の line discipline がバッファするので、ここは注入の待ちでなく純粋な死活確認。
    std::thread::sleep(std::time::Duration::from_millis(EARLY_EXIT_CHECK_MS));

    if !slot.is_alive() {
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
        tracing::warn!(
            "initial_input write failed (shell は生存): err={} program={} input_len={}",
            e,
            cmd.program,
            input.len()
        );
    }
    Ok((slot, rx))
}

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

pub(crate) fn lane_label(addr: &LaneAddress) -> &str {
    &addr.name
}

/// launchd 起動だと `$SHELL` が無いことがあるので、実在する shell へ fallback する。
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
        // path は data として env で渡す。PowerShell のソースへ埋め込まない（注入防止）。
        env.push(("VP_CONSOLE_CLI".into(), path));
        args.extend([
            "-NoExit".into(),
            "-Command".into(),
            format!("Set-Alias -Name {agent} -Value $env:VP_CONSOLE_CLI"),
        ]);
    }
    (program.to_string_lossy().into_owned(), args)
}

/// 空白は JSON の文字列中にしか無いので、unicode escape にしても値は変わらない。
#[cfg(windows)]
fn windows_claude_settings_arg(settings: &str) -> String {
    if settings == WIRE_HOOKS {
        settings.replace(' ', r"\u0020").replace('"', r#"\""#)
    } else {
        settings.to_owned()
    }
}

/// `--resume '<id>'` の single-quote 埋め込みが shell injection にならないための防壁。
fn is_safe_session_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// 書けなければ inline JSON に倒す（hook が無いと wire 受領が無音で外れる）。path に `'` が入る時も inline。
fn wire_hooks_settings_arg() -> String {
    wire_hooks_settings_arg_in(&crate::config::vp_state_dir())
}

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
    // tmp → rename で atomic に書く（同時 respawn で書き途中を読ませない）。tmp 名の pid は writer 間の取り合い防止。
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

/// `--continue` は cwd の最新を拾い、bg session があると Agent View dashboard 化するので id 指名の `--resume` を使う。
/// settings の値は unquoted で埋まる（安全性は `flag_pairs` の検証に依存）。`settings_arg` は `'` を含んではならない。
fn claude_command(
    resume_id: Option<&str>,
    settings: &crate::conversation::claude_settings::ClaudeSettings,
    permission_mode: Option<&str>,
    settings_arg: &str,
) -> String {
    let mode = permission_mode
        .filter(|m| engine_profile::is_valid_mode(EngineKind::Claude, m))
        .map(|m| ("--permission-mode", m));
    let flags: String = settings
        .flag_pairs()
        .into_iter()
        .chain(mode)
        .map(|(flag, value)| format!("{flag} {value} "))
        .collect();
    let settings_word = if cfg!(windows) {
        "$env:VP_CLAUDE_SETTINGS".to_owned()
    } else {
        format!("'{settings_arg}'")
    };
    let fresh_cmd = format!("claude {flags}--settings {settings_word}");
    // resume-failed は記録して常に exit 1 する中継で、次の fresh fallback へ繋ぐ。
    // `{ …; }` を使わないのは fish 互換のため。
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

/// 新しい会話だけに渡す引数。再開した会話は、自分の model と権限を覚えている。
fn codex_fresh_args(
    selection: Option<&crate::conversation::codex_settings::CodexSelection>,
    mode: Option<&str>,
    start_model: Option<&str>,
) -> String {
    let mut args = String::new();
    if let Some(model) = start_model.filter(|m| selection.is_none() && is_valid_model(m)) {
        args.push_str(&format!(" -m '{model}'"));
    }
    if let Some(s) = selection
        .filter(|s| is_valid_model(&s.model) && claude_settings::is_valid_effort(&s.effort))
    {
        args.push_str(&format!(
            // TOML として読めない値は文字列として扱われるので、引用符を重ねない。
            " -m '{}' -c 'model_reasoning_effort={}'",
            s.model, s.effort
        ));
    }
    // Codex は、無い名前の権限を渡すと起動しない（緩い権限には倒れない）。
    if let Some(profile) = mode.and_then(|m| m.strip_prefix("profile:")) {
        args.push_str(&format!(" -c 'default_permissions={profile}'"));
    }
    let preset = mode.and_then(|m| {
        crate::conversation::codex_host::permissions::PRESETS
            .iter()
            .find(|p| p.id == m)
    });
    for arg in preset.map_or(&[][..], |p| p.cli_args) {
        args.push(' ');
        args.push_str(arg);
    }
    args
}

fn codex_command(resume_id: Option<&str>, shell: &str, fresh_args: &str) -> String {
    let resume_id = resume_id.filter(|id| crate::lane::codex_session::is_valid_thread_id(id));
    #[cfg(windows)]
    if Path::new(shell).ends_with("powershell.exe") {
        let invocation = match resume_id {
            Some(id) => format!("codex resume --no-daemon '{id}'"),
            None => format!("codex --no-daemon{fresh_args}"),
        };
        // TOML の literal string（単引用符）なら Windows PowerShell 5.1 の native 引数渡しでも崩れない。
        return format!(
            r#"& {{ $previous = $env:VP_HOOK_ENGINE; try {{ $env:VP_HOOK_ENGINE = 'codex'; {invocation} -c "tui.notifications=['agent-turn-complete']" -c "tui.notification_method='osc9'" -c "tui.notification_condition='always'" }} finally {{ $env:VP_HOOK_ENGINE = $previous }} }}"#
        );
    }
    let command = match resume_id {
        Some(id) => format!("VP_HOOK_ENGINE=codex codex resume --no-daemon '{}'", id),
        None => format!("VP_HOOK_ENGINE=codex codex --no-daemon{fresh_args}"),
    };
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

fn quoted_flags<'a>(pairs: impl IntoIterator<Item = (&'static str, Option<&'a String>)>) -> String {
    pairs
        .into_iter()
        .filter_map(|(flag, value)| Some((flag, value.filter(|v| is_valid_model(v))?)))
        .map(|(flag, value)| format!(" {flag} '{value}'"))
        .collect()
}

fn grok_command(
    resume_id: Option<&str>,
    settings: Option<&crate::conversation::grok_settings::GrokSettings>,
) -> String {
    match resume_id.filter(|id| is_safe_session_id(id)) {
        Some(id) => format!("grok -r '{}' || grok", id),
        None => {
            let flags = settings.map_or(String::new(), |s| {
                quoted_flags([
                    ("--model", s.model.as_ref()),
                    ("--reasoning-effort", s.reasoning_effort.as_ref()),
                ])
            });
            format!("grok{flags}")
        }
    }
}

/// opencode の id は `ses_` + 英数字で underscore を含むため、専用の検査で受ける。
fn is_safe_opencode_session_id(id: &str) -> bool {
    id.strip_prefix("ses_")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric()))
}

fn opencode_command(resume_id: Option<&str>) -> String {
    match resume_id.filter(|id| is_safe_opencode_session_id(id)) {
        Some(id) => format!("opencode -s '{}' || opencode", id),
        None => "opencode".to_string(),
    }
}

fn is_valid_muse_session_id(id: &str) -> bool {
    is_safe_session_id(id) && !id.starts_with('-')
}

/// Chat の Mode と TUI の引数は語彙が違う。承認を求める mode が選ばれていれば `--yolo` を外し、
/// Muse の既定（承認と sandbox が有効）で始める。
fn muse_command(resume_id: Option<&str>, model: Option<&str>, mode: Option<&str>) -> String {
    let mut fresh = match mode {
        None | Some("allowAll") => "muse --yolo".to_string(),
        Some(_) => "muse".to_string(),
    };
    if let Some(model) = model.filter(|m| crate::lane::engine_model::is_valid_model(m)) {
        fresh.push_str(&format!(" --model '{model}'"));
    }
    match resume_id.filter(|id| is_valid_muse_session_id(id)) {
        Some(id) => format!("{fresh} resume '{id}' || {fresh}"),
        None => fresh,
    }
}

fn agy_command(
    resume_id: Option<&str>,
    settings: Option<&crate::conversation::agy_settings::AgySettings>,
) -> String {
    // CLI の `--mode` は、ACP の `default` にあたる値を持たない。
    let mode = settings.map_or(String::new(), |s| {
        quoted_flags([("--mode", s.mode.as_ref().filter(|m| *m != "default"))])
    });
    let fresh = settings.map_or("agy".to_string(), |s| {
        let flags = quoted_flags([
            ("--model", s.model.as_ref()),
            ("--effort", s.thought_level.as_ref()),
        ]);
        format!("agy{flags}{mode}")
    });
    // agy は再開した会話の mode を覚えていないので、mode だけは再開の時も渡す。
    match resume_id.filter(|id| is_safe_session_id(id)) {
        Some(id) if cfg!(windows) => {
            format!("agy --conversation '{id}'{mode}; if (-not $?) {{ {fresh} }}")
        }
        Some(id) => format!("agy --conversation '{id}'{mode} || {fresh}"),
        None => fresh,
    }
}

pub fn build_agent_command(agent_name: &str, addr: &LaneAddress, repo_dir: &Path) -> AgentCommand {
    build_agent_command_for_session(agent_name, addr, repo_dir, None)
}

pub const CLAUDE_FUNCTION_HOOKS_ENV: &str = "CLAUDE_CODE_ENABLE_FUNCTION_HOOKS";

pub fn build_agent_command_for_session(
    agent_name: &str,
    addr: &LaneAddress,
    repo_dir: &Path,
    session: Option<crate::lane::session_registry::SessionKey>,
) -> AgentCommand {
    let repo_cwd = repo_dir.to_string_lossy().to_string();

    let mut env = vec![
        ("VP_REPO".into(), addr.repo.clone()),
        ("VP_LANE".into(), lane_label(addr).into()),
    ];
    if let Some(profile) = vp_paths::vp_profile() {
        env.push(("VP_PROFILE".into(), profile.to_string()));
    }
    // claude 側の gate は `env ?? GrowthBook` なので、ここで焼けば rollout に関わらず常に ON。
    env.push((CLAUDE_FUNCTION_HOOKS_ENV.into(), "1".into()));

    // login shell の mise activate が未 trust の worktree で対話 prompt を出し、initial_input を食うのを防ぐ。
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

    let reg = crate::lane::session_registry::load(&addr.repo, lane_label(addr), agent_name);
    crate::daemon::pty_slot::migrate_legacy_replay(&addr.repo, lane_label(addr), reg.root);
    let key = session.unwrap_or(reg.root);
    let entry = reg.sessions.iter().find(|s| s.key == key);
    let conversation = entry.and_then(|s| s.conversation.clone());
    // root 固定だと同じ lane の 2 本目の claude が root の会話を上書きする。
    env.push(("VP_SESSION_KEY".into(), key.to_string()));
    let effective_agent = entry.map(|s| s.agent.as_str()).unwrap_or(agent_name);
    #[cfg(not(windows))]
    let (program, args) = login_shell();
    #[cfg(windows)]
    let (program, args) = windows_shell(effective_agent, &mut env);

    let console_mode = entry.and_then(|s| s.permission_mode.as_deref());
    let refusal = engine_profile::mode_refusal(effective_agent, console_mode).or_else(|| {
        // 引用符の中に埋まる名前なので、狭い語彙だけを通す。
        console_mode
            .and_then(|m| m.strip_prefix("profile:"))
            .filter(|name| !is_valid_model(name))
            .map(|_| "この名前の Codex の権限は Console に渡せないため、起動を止めました。Chat で開いてください".to_string())
    });
    // agy の TUI は、知らない `--mode` に警告だけ出して既定の権限で動く。
    let refusal = refusal.or_else(|| {
        entry
            .and_then(|s| s.settings.as_ref())
            .and_then(crate::conversation::EngineSettings::agy)
            .and_then(|s| s.mode.as_deref())
            .filter(|m| !["default", "accept-edits", "auto", "plan"].contains(m))
            .map(|_| "agy の Console が知らない Mode のため、起動を止めました。設定 ＞ 動作 ＞ Agent & Model で選び直し、新しい session を開いてください".to_string())
    });

    let initial_input = match crate::conversation::EngineKind::from_agent(effective_agent) {
        Some(_) if refusal.is_some() => refusal.map(|reason| format!("echo '{reason}'\r")),
        Some(crate::conversation::EngineKind::Claude) => {
            // 発話ゼロでも meta-only transcript が書かれるので、実在でなく会話成立で判定する。
            let resume_id = conversation
                .clone()
                .filter(|id| crate::lane::cc_session::transcript_has_conversation(id));
            let settings = entry
                .and_then(|s| s.settings.as_ref())
                .and_then(crate::conversation::EngineSettings::claude)
                .cloned()
                .unwrap_or_default();
            let settings_arg = wire_hooks_settings_arg();
            #[cfg(windows)]
            // Windows PowerShell 5.1 は native argv の escape されていない二重引用符を落とす。
            env.push((
                "VP_CLAUDE_SETTINGS".into(),
                windows_claude_settings_arg(&settings_arg),
            ));
            let cmd = claude_command(
                resume_id.as_deref(),
                &settings,
                entry.and_then(|s| s.permission_mode.as_deref()),
                &settings_arg,
            );
            Some(format!("{}\r", cmd))
        }
        Some(crate::conversation::EngineKind::Codex) => {
            let fresh_args = codex_fresh_args(
                entry
                    .and_then(|s| s.settings.as_ref())
                    .and_then(crate::conversation::EngineSettings::codex),
                entry.and_then(|s| s.permission_mode.as_deref()),
                engine_profile::codex_start_model().as_deref(),
            );
            Some(format!(
                "{}\r",
                codex_command(conversation.as_deref(), &program, &fresh_args)
            ))
        }
        Some(crate::conversation::EngineKind::Grok) => {
            let settings = entry
                .and_then(|s| s.settings.as_ref())
                .and_then(crate::conversation::EngineSettings::grok);
            Some(format!(
                "{}\r",
                grok_command(conversation.as_deref(), settings)
            ))
        }
        Some(crate::conversation::EngineKind::OpenCode) => {
            Some(format!("{}\r", opencode_command(conversation.as_deref())))
        }
        Some(crate::conversation::EngineKind::Muse) => {
            let settings = entry
                .and_then(|s| s.settings.as_ref())
                .and_then(crate::conversation::EngineSettings::muse);
            let model = settings.and_then(|s| s.model.as_deref());
            Some(format!(
                "{}\r",
                muse_command(
                    conversation.as_deref(),
                    model,
                    settings.and_then(|s| s.mode.as_deref())
                )
            ))
        }
        Some(crate::conversation::EngineKind::Agy) => {
            let settings = entry
                .and_then(|s| s.settings.as_ref())
                .and_then(crate::conversation::EngineSettings::agy);
            Some(format!(
                "{}\r",
                agy_command(conversation.as_deref(), settings)
            ))
        }
        Some(crate::conversation::EngineKind::Bokka | crate::conversation::EngineKind::Vpcode) => {
            None
        }
        None if effective_agent == "shell" => None,
        None => {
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
        // replay file の身元は role でなく session。role だと root 付け替えで画面の seed と file を奪い合う。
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
            muse_command(Some(id), Some("muse-ember-1.0"), None),
            format!(
                "muse --yolo --model 'muse-ember-1.0' resume '{id}' || muse --yolo --model 'muse-ember-1.0'"
            )
        );
        for bad in ["", "bad'; echo BAD", "x$(id)", "ses_123", "--help"] {
            assert_eq!(muse_command(Some(bad), None, None), "muse --yolo");
        }
        for bad in ["", "bad'; echo BAD", "$(id)", "--help"] {
            assert_eq!(muse_command(None, Some(bad), None), "muse --yolo");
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

    #[cfg(unix)]
    #[test]
    fn codex_console_uses_owned_server_for_fresh_and_resume() {
        for resume in [None, Some("01a08ffe-b1f3-7e52-98f0-830c87a5d4b1")] {
            let script = format!(
                "codex() {{ for arg in \"$@\"; do if [ \"$arg\" = --no-daemon ]; then return 0; fi; done; return 73; }}; {}",
                codex_command(resume, "/bin/sh", "")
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

    #[cfg(unix)]
    #[test]
    fn codex_console_resume_failure_does_not_start_fresh() {
        let script = format!(
            "codex() {{ if [ \"$1\" = resume ]; then return 42; fi; return 0; }}; {}",
            codex_command(Some("01a08ffe-b1f3-7e52-98f0-830c87a5d4b1"), "/bin/sh", "")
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
            codex_command(None, "/bin/sh", "")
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
                &LaneAddress::root(format!("vptest-windows-{engine}")),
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

    #[test]
    fn build_stand_command_floor_is_login_shell_at_repo_dir() {
        // 実 registry を拾わないよう state dir を隔離する。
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

    #[test]
    fn build_stand_command_injects_vp_env() {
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
        assert_eq!(
            env.get("VP_SESSION_KEY").map(String::as_str),
            Some("1"),
            "hook が「自分がどの session か」を名乗るための identity"
        );
        assert!(
            env.get("MISE_TRUSTED_CONFIG_PATHS")
                .is_some_and(|v| v.contains("/work/vp")),
            "lane cwd が mise trust に含まれるはず: {:?}",
            env.get("MISE_TRUSTED_CONFIG_PATHS")
        );
        assert_eq!(
            env.get(CLAUDE_FUNCTION_HOOKS_ENV).map(String::as_str),
            Some("1"),
            "VP 配下の claude は function hooks を常に ON"
        );
    }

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

    #[test]
    fn slot_command_follows_the_named_session_not_root() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        crate::lane::session_registry::set_conversation(
            "vp",
            "lead",
            "claude",
            1,
            Some("11111111-1111-1111-1111-111111111111"),
        )
        .expect("root の会話 id");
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

    #[test]
    fn unspoken_non_first_root_spawns_bare_not_continue() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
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

    #[test]
    fn conversation_injects_claude_via_initial_input() {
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

    #[test]
    fn legacy_and_unknown_stands_fall_back_to_floor() {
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

    #[test]
    fn a_console_with_an_unusable_mode_explains_instead_of_starting() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vptest-refuse");
        for (agent, mode) in [
            ("claude", "Plan"),
            ("codex", "profile:two words"),
            ("agy", "bad value"),
            ("agy", "Plan"),
        ] {
            let kind = EngineKind::from_agent(agent).unwrap();
            let profile = crate::settings_file::EngineProfile {
                mode: Some(mode.into()),
                ..Default::default()
            };
            crate::lane::session_registry::reset_to_single(
                "vptest-refuse",
                "lead",
                agent,
                crate::lane::session_registry::SessionMode::Tui,
                engine_profile::resolve_seed(kind, &profile, None, &Default::default()),
            )
            .unwrap();
            let input = build_agent_command(agent, &addr, Path::new("/tmp"))
                .initial_input
                .unwrap();
            assert!(input.starts_with("echo '"), "{agent}: {input}");
            assert!(!input.contains("--mode"), "{input}");
        }
    }

    #[test]
    fn a_new_console_starts_with_the_session_profile() {
        use crate::conversation::agy_settings::AgySettings;
        use crate::conversation::codex_settings::CodexSelection;
        use crate::conversation::grok_settings::GrokSettings;

        let claude = |mode| claude_command(None, &Default::default(), mode, WIRE_HOOKS);
        assert!(claude(Some("plan")).starts_with("claude --permission-mode plan --settings"));
        assert!(!claude(Some("x; rm")).contains("--permission-mode"));

        let selection = CodexSelection {
            model: "gpt-a".into(),
            effort: "high".into(),
        };
        let args = codex_fresh_args(Some(&selection), Some("read-only"), None);
        assert_eq!(
            args,
            " -m 'gpt-a' -c 'model_reasoning_effort=high' -s read-only -a on-request"
        );
        assert_eq!(
            codex_fresh_args(None, Some("profile:team"), None),
            " -c 'default_permissions=team'"
        );
        assert_eq!(muse_command(None, None, Some("onRequest")), "muse");
        assert_eq!(muse_command(None, None, Some("allowAll")), "muse --yolo");
        assert_eq!(codex_fresh_args(None, None, Some("gpt-z")), " -m 'gpt-z'");
        let injected = CodexSelection {
            model: "gpt-a".into(),
            effort: "x' ; rm".into(),
        };
        assert_eq!(codex_fresh_args(Some(&injected), None, None), "");
        assert!(codex_command(None, "/bin/sh", &args).contains(&args));
        assert!(
            !codex_command(
                Some("01a08ffe-b1f3-7e52-98f0-830c87a5d4b1"),
                "/bin/sh",
                &args
            )
            .contains("gpt-a"),
            "再開した会話の設定は変えない"
        );

        let agy = AgySettings {
            model: Some("gemini".into()),
            thought_level: Some("low".into()),
            mode: Some("plan".into()),
        };
        assert_eq!(
            agy_command(None, Some(&agy)),
            "agy --model 'gemini' --effort 'low' --mode 'plan'"
        );
        assert!(
            agy_command(Some("29fa9ed4-cd23-429f-9a63-a5d490b0d9b3"), Some(&agy)).starts_with(
                "agy --conversation '29fa9ed4-cd23-429f-9a63-a5d490b0d9b3' --mode 'plan'"
            ),
            "再開しても権限を緩めない"
        );
        let default_mode = AgySettings {
            mode: Some("default".into()),
            ..Default::default()
        };
        assert_eq!(agy_command(None, Some(&default_mode)), "agy");
        let grok = GrokSettings {
            model: Some("grok-x".into()),
            reasoning_effort: Some("a'; rm".into()),
        };
        assert_eq!(grok_command(None, Some(&grok)), "grok --model 'grok-x'");
    }

    #[test]
    fn claude_command_branches_on_conversation_id_only() {
        let resume = claude_command(Some("abc-123"), &Default::default(), None, WIRE_HOOKS);
        assert!(resume.contains("--resume 'abc-123'"), "{resume}");
        assert!(
            resume.contains(if cfg!(windows) { "if (-not $?)" } else { "||" }),
            "session 消失時の fresh fallback: {resume}"
        );
        assert!(
            resume.contains("vp lane resume-failed 'abc-123'"),
            "resume 失敗の観測中継が chain に入る: {resume}"
        );

        let fresh = claude_command(None, &Default::default(), None, WIRE_HOOKS);
        assert!(
            !fresh.contains("--continue"),
            "cwd の最新会話を推測で拾わない（doc 53 §12.1）: {fresh}"
        );
        assert!(!fresh.contains("--resume"), "{fresh}");
        assert!(!fresh.contains("resume-failed"), "{fresh}");
    }

    #[test]
    fn unsafe_session_ids_are_rejected() {
        for bad in ["", "a'b", "x;rm -rf /", "id with space"] {
            let cmd = claude_command(Some(bad), &Default::default(), None, WIRE_HOOKS);
            assert!(
                !cmd.contains("--resume"),
                "不正 id '{bad}' は resume に使わない: {cmd}"
            );
        }
    }

    fn model(m: &str) -> crate::conversation::claude_settings::ClaudeSettings {
        crate::conversation::claude_settings::ClaudeSettings {
            model: Some(m.to_string()),
            effort: None,
            ..Default::default()
        }
    }

    #[test]
    fn effort_flag_injected_next_to_model() {
        let s = crate::conversation::claude_settings::ClaudeSettings {
            model: Some("sonnet".into()),
            effort: Some("high".into()),
            ..Default::default()
        };
        let resume = claude_command(Some("abc-123"), &s, None, WIRE_HOOKS);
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
                ..Default::default()
            },
            None,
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
                ..Default::default()
            },
            None,
            WIRE_HOOKS,
        );
        assert!(
            !bad.contains("--effort"),
            "語彙外の effort は注入しない: {bad}"
        );
    }

    #[test]
    fn model_flag_injected_into_all_claude_invocations() {
        let fresh = claude_command(None, &model("sonnet"), None, WIRE_HOOKS);
        assert_eq!(
            fresh,
            if cfg!(windows) {
                "claude --model sonnet --settings $env:VP_CLAUDE_SETTINGS".to_owned()
            } else {
                format!("claude --model sonnet --settings '{WIRE_HOOKS}'")
            },
            "fresh は --model 付き単一 claude: {fresh}"
        );

        let resume = claude_command(Some("abc-123"), &model("opus"), None, WIRE_HOOKS);
        assert_eq!(
            resume.matches("--model opus").count(),
            2,
            "resume 主 + fallback fresh の両方に --model: {resume}"
        );
        assert!(
            resume.contains("--model opus --resume 'abc-123'"),
            "{resume}"
        );

        let bare = claude_command(None, &model("claude-fable-5-1"), None, WIRE_HOOKS);
        assert_eq!(
            bare.matches("--model claude-fable-5-1").count(),
            1,
            "{bare}"
        );
    }

    #[test]
    fn unsafe_models_are_rejected() {
        for bad in ["", "opus --dangerously", "a;rm -rf /", "-x", "mo del"] {
            let cmd = claude_command(None, &model(bad), None, WIRE_HOOKS);
            assert!(
                !cmd.contains("--model"),
                "不正 model '{bad}' は --model に使わない: {cmd}"
            );
        }
    }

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

    #[test]
    fn opencode_command_variants() {
        let resume = opencode_command(Some("ses_089ead04bffe5oIJcQTHwwTZo8"));
        assert_eq!(
            resume, "opencode -s 'ses_089ead04bffe5oIJcQTHwwTZo8' || opencode",
            "id 有りは指名 resume + 素の opencode fallback: {resume}"
        );
        assert_eq!(opencode_command(None), "opencode");
        for bad in ["ses_bad'; rm", "089ead04", "ses_", ""] {
            let cmd = opencode_command(Some(bad));
            assert_eq!(cmd, "opencode", "不正 id '{bad}' は素の opencode: {cmd}");
        }
        assert!(is_safe_opencode_session_id(
            "ses_089ead04bffe5oIJcQTHwwTZo8"
        ));
        assert!(!is_safe_opencode_session_id("089ead04"), "ses_ prefix 必須");
    }

    #[test]
    fn build_stand_command_opencode_arm() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        let cmd = build_agent_command("opencode", &addr, Path::new("/tmp"));
        let input = cmd.initial_input.expect("opencode は initial_input あり");
        assert!(input.starts_with("opencode"), "opencode 起動: {input}");
        assert!(
            !input.contains("-m ") && !input.contains("--model"),
            "model は opencode config 管理（VP は注入しない）: {input}"
        );
        assert!(input.ends_with('\r'), "Enter (CR) で submit: {input:?}");
        let fresh = build_agent_command("opencode", &addr, Path::new("/tmp"));
        assert_eq!(fresh.initial_input.as_deref(), Some("opencode\r"));
    }

    #[test]
    fn agy_command_variants() {
        let resume = agy_command(Some("29fa9ed4-cd23-429f-9a63-a5d490b0d9b3"), None);
        assert_eq!(
            resume,
            if cfg!(windows) {
                "agy --conversation '29fa9ed4-cd23-429f-9a63-a5d490b0d9b3'; if (-not $?) { agy }"
            } else {
                "agy --conversation '29fa9ed4-cd23-429f-9a63-a5d490b0d9b3' || agy"
            },
            "id 有りは指名 resume + 素の agy fallback: {resume}"
        );
        assert_eq!(agy_command(None, None), "agy");
        for bad in ["bad'; rm", "ses_089ead04", ""] {
            let cmd = agy_command(Some(bad), None);
            assert_eq!(cmd, "agy", "不正 id '{bad}' は素の agy: {cmd}");
        }
    }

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
                    agy_command(Some("29fa9ed4-cd23-429f-9a63-a5d490b0d9b3"), None)
                )
                .as_str()
            )
        );
    }

    #[test]
    fn removed_stand_falls_back_to_bare_floor() {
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

    #[test]
    fn build_stand_command_follows_root_session_engine() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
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

    #[test]
    fn build_stand_command_root_legacy_stand_falls_back_to_floor() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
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

    #[test]
    fn wire_hooks_settings_arg_writes_file_once_and_refreshes_stale() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let arg = wire_hooks_settings_arg_in(base);
        let path = base.join("claude").join("wire-hooks.json");
        assert_eq!(arg, path.to_str().unwrap(), "path を返す");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), WIRE_HOOKS);
        let mtime1 = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(wire_hooks_settings_arg_in(base), arg);
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            mtime1
        );
        std::fs::write(&path, "{}").unwrap();
        assert_eq!(wire_hooks_settings_arg_in(base), arg);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), WIRE_HOOKS);
        let line = claude_command(Some("abc-123"), &Default::default(), None, &arg);
        let inline = claude_command(Some("abc-123"), &Default::default(), None, WIRE_HOOKS);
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
