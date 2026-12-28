//! 育つ常駐 Bokka のフロンティア頭脳 — 手元の CLI（`claude` / `codex` / `agy`）を 1 ターンだけ呼ぶ。
//! GUI の会話と daemon のスケジューラが、この 1 本を共有する。
//!
//! 会話相手としてだけ使うので、CLI にはファイルもシェルも触らせない:
//!
//! - cwd は毎回作って捨てる空ディレクトリ。ユーザーの repo は渡さない。
//! - 書き込み・コマンド実行・ファイル読み取りを engine ごとの引数で塞ぐ（[`build_frontier_call`]）。
//! - 人格・記憶・会話は argv に載せず（`ps` から見える）、stdin と 0700 の一時ファイルで渡す。
//! - 親 agent の環境（`CLAUDE_CODE_*` 等）と lane の identity は子へ渡さない。
//! - 期限切れ・中止・破棄では process group ごと止める。
//! - 出力や prompt はログに書かない。

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::chat::{BokkaChatRole, MAX_RESPONSE_BYTES, truncate_error_body};
use crate::companions::FrontierEngine;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

pub const FRONTIER_TIMEOUT: Duration = Duration::from_secs(300);
/// CLI が終わった後、残った出力を読み切るまでの猶予。
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// agy の stream-json は途中経過も流れるので、本文の上限より広く取る。
const MAX_STDOUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 16 * 1024;

/// console の無い親（GUI・daemon）から起こした時に、黒い窓を出さない。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const SYSTEM_FILE: &str = "system.md";
/// VP が engine に焼く identity。lane の engine ではないので持たせない。
const IDENTITY_ENV: [&str; 3] = ["VP_REPO", "VP_LANE", "VP_SESSION_KEY"];

/// VP を起こした親 agent のセッションの印。別セッションの CLI に続きだと思わせない。
/// 設定や認証（`CODEX_HOME`・API key 等）はユーザーのものなので残す。
const PARENT_SESSION_ENV: [&str; 9] = [
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_CHILD_SESSION",
    "CODEX_THREAD_ID",
    "CODEX_SESSION_ID",
    "CODEX_TOOL_CALL_ID",
    "ANTIGRAVITY_AGENT",
    "ANTIGRAVITY_CONVERSATION_ID",
];

/// 1 ターンの呼び出し内容（純粋）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontierCall {
    pub engine: FrontierEngine,
    pub args: Vec<String>,
    pub stdin: String,
    /// 一時ディレクトリの `system.md` に置く本文（claude だけ）。
    pub system_file: Option<String>,
}

/// engine ごとの引数と stdin を組む。`system_path` は `system.md` を置く予定のパス。
pub fn build_frontier_call(
    engine: FrontierEngine,
    model: Option<&str>,
    system_prompt: &str,
    turns: &[(BokkaChatRole, &str)],
    system_path: &Path,
) -> FrontierCall {
    let mut args: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| args.extend(items.iter().map(ToString::to_string));
    let conversation = render_conversation(turns);
    let combined = || format!("{system_prompt}\n\n---\n\n{conversation}");
    let (stdin, system_file) = match engine {
        FrontierEngine::Claude => {
            push(&["-p", "--input-format", "text", "--output-format", "text"]);
            push(&["--system-prompt-file", &system_path.to_string_lossy()]);
            // `--tools ""` だけでは、本文の `@/path` 展開が cwd の外のファイルを読む。
            // `--restricted` が展開も cwd の中に閉じ込める（2.1.355 で実測）。
            push(&["--tools", "", "--restricted", "--safe-mode"]);
            push(&["--strict-mcp-config", "--disable-slash-commands"]);
            push(&["--no-chrome", "--no-session-persistence"]);
            push(&["--permission-prompts", "none"]);
            if let Some(m) = model {
                push(&["--model", m]);
            }
            (conversation, Some(system_prompt.to_string()))
        }
        FrontierEngine::Codex => {
            push(&["exec", "--ephemeral", "--skip-git-repo-check"]);
            push(&["--sandbox", "read-only", "-c", "approval_policy=\"never\""]);
            push(&["--ignore-user-config", "--ignore-rules"]);
            push(&["-c", "project_doc_max_bytes=0"]);
            push(&["--web-search", "disabled"]);
            push(&["--no-subagents", "--no-read-memories"]);
            // read-only sandbox はファイルを読めてしまうので、読む手段ごと外す。
            for feature in [
                "shell_tool",
                "unified_exec",
                "view_image",
                "apps",
                "plugins",
                "hooks",
                "image_generation",
                "computer_use",
                "browser_use",
            ] {
                push(&["--disable", feature]);
            }
            push(&["--color", "never"]);
            if let Some(m) = model {
                push(&["--model", m]);
            }
            push(&["-"]);
            (combined(), None)
        }
        FrontierEngine::Agy => {
            push(&["--sandbox", "--disable-slash-commands", "--no-server"]);
            // deny が無いと、非対話でも許可を待ち続ける（1.6.4 で実測）。
            push(&["--settings", AGY_DENY_ALL]);
            push(&["--input-format", "stream-json"]);
            push(&["--output-format", "stream-json"]);
            if let Some(m) = model {
                push(&["--model", m]);
            }
            push(&["-p", ""]);
            let line = serde_json::json!({
                "event": "user",
                "message": { "role": "user", "content": combined() },
            });
            (format!("{line}\n"), None)
        }
    };
    FrontierCall {
        engine,
        args,
        stdin,
        system_file,
    }
}

const AGY_DENY_ALL: &str = r#"{"permissions":{"allow":[],"deny":["command(*)","write_file(*)","read_file(*)","mcp(*)","read_url(*)","execute_url(*)","unsandboxed(*)"]}}"#;

/// 会話を 1 本の文にする。最初の 1 言だけなら、そのまま渡す。
fn render_conversation(turns: &[(BokkaChatRole, &str)]) -> String {
    let Some(((_, latest), past)) = turns.split_last() else {
        return String::new();
    };
    if past.is_empty() {
        return (*latest).to_string();
    }
    let mut out = String::from("これまでの会話:\n");
    for (role, text) in past {
        let who = match role {
            BokkaChatRole::User => "相手",
            BokkaChatRole::Assistant => "あなた",
        };
        out.push_str(&format!("\n[{who}]\n{text}\n"));
    }
    out.push_str(&format!(
        "\n---\n次の発言に、あなたとして返事だけを書いてください。\n\n{latest}"
    ));
    out
}

/// CLI の終了結果から返事を取り出す（純粋）。
pub fn parse_frontier_output(
    engine: FrontierEngine,
    success: bool,
    stdout: &str,
    stderr: &str,
) -> Result<String, String> {
    let label = engine.label();
    let failed = |detail: &str| {
        let detail = truncate_error_body(&redact_emails(detail));
        if detail.is_empty() {
            format!("{label} の呼び出しに失敗しました")
        } else {
            format!("{label} の呼び出しに失敗しました: {detail}")
        }
    };
    if engine == FrontierEngine::Agy {
        let result = stdout
            .lines()
            .rev()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["event"] == "result");
        let Some(result) = result.map(|v| v["result"].clone()) else {
            return Err(failed(stderr));
        };
        if !success || result["status"] != "SUCCESS" {
            return Err(failed(result["error"].as_str().unwrap_or(stderr)));
        }
        return Ok(result["response"].as_str().unwrap_or("").trim().to_string());
    }
    if !success {
        // claude は未ログイン等の理由を stdout に書く。
        let detail = if stdout.trim().is_empty() {
            stderr
        } else {
            stdout
        };
        return Err(failed(detail));
    }
    Ok(stdout.trim().to_string())
}

/// エラー文は会話履歴に残るので、アカウント名（メールアドレス）は伏せる。
fn redact_emails(text: &str) -> String {
    text.split_whitespace()
        .map(|w| {
            if w.contains('@') && w.contains('.') {
                "<redacted>"
            } else {
                w
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 使える CLI を `path_var` から探す。
#[must_use]
pub fn find_cli(engine: FrontierEngine, path_var: &OsStr) -> Option<PathBuf> {
    #[cfg(windows)]
    let names = [
        format!("{}.exe", engine.id()),
        format!("{}.cmd", engine.id()),
    ];
    #[cfg(not(windows))]
    let names = [engine.id().to_string()];
    std::env::split_paths(path_var)
        // 相対 PATH は一時 cwd から見ると別物になる。
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| names.iter().map(move |n| dir.join(n)).collect::<Vec<_>>())
        .find(|p| is_executable(p))
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// 今この machine で使えるフロンティア engine。
#[must_use]
pub fn detect_engines() -> Vec<FrontierEngine> {
    let path = vp_paths::spawn_env::augmented_spawn_path();
    FrontierEngine::ALL
        .into_iter()
        .filter(|e| find_cli(*e, OsStr::new(&path)).is_some())
        .collect()
}

/// 1 ターン分の一時ディレクトリ。drop で消える。
struct TurnDir {
    root: PathBuf,
}

impl TurnDir {
    fn create() -> std::io::Result<Self> {
        let root = std::env::temp_dir().join(format!("vp-bokka-{}", uuid::Uuid::new_v4()));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&root)?;
        let dir = Self { root };
        std::fs::create_dir(dir.cwd())?;
        Ok(dir)
    }

    /// CLI の cwd。`system.md` は隣に置き、ここは空にしておく。
    fn cwd(&self) -> PathBuf {
        self.root.join("work")
    }

    fn system_path(&self) -> PathBuf {
        self.root.join(SYSTEM_FILE)
    }
}

impl Drop for TurnDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// drop で process group ごと止める。CLI が起こした孫も残さない。
struct GroupKill(Option<u32>);

impl Drop for GroupKill {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0.and_then(|p| i32::try_from(p).ok()) {
            // SAFETY: killpg は signal を送るだけで、メモリ安全性に関わる前提を持たない。
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
        }
        // Windows は process group を作らず、直接の子だけを kill_on_drop が止める。
        #[cfg(not(unix))]
        let _ = self.0;
    }
}

fn base_command(
    program: &Path,
    cwd: &Path,
    inherited_agent_env: &[String],
) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    cmd.current_dir(cwd)
        .env("PATH", vp_paths::spawn_env::augmented_spawn_path())
        .env("LANG", vp_paths::spawn_env::utf8_locale())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    for key in inherited_agent_env {
        cmd.env_remove(key);
    }
    for key in IDENTITY_ENV.into_iter().chain(PARENT_SESSION_ENV) {
        cmd.env_remove(key);
    }
    cmd
}

/// 上限まで溜め、超えた分は読み捨てる（止めると CLI が pipe で詰まる）。
async fn read_capped(mut from: impl AsyncRead + Unpin, max: usize, into: &mut Vec<u8>) {
    let mut buf = [0u8; 8 * 1024];
    while let Ok(n) = from.read(&mut buf).await {
        if n == 0 {
            break;
        }
        let take = n.min(max - into.len());
        into.extend_from_slice(&buf[..take]);
    }
}

/// フロンティア CLI に 1 ターン答えさせる。future を drop すると CLI も止まる。
pub async fn run_frontier_turn(
    engine: FrontierEngine,
    model: Option<&str>,
    system_prompt: &str,
    turns: &[(BokkaChatRole, &str)],
) -> Result<String, String> {
    let path = vp_paths::spawn_env::augmented_spawn_path();
    let program = find_cli(engine, OsStr::new(&path)).ok_or_else(|| {
        format!(
            "{} の CLI（{}）が見つかりません。インストールしてログインするか、頭脳を切り替えてください",
            engine.label(),
            engine.id()
        )
    })?;
    let dir = TurnDir::create().map_err(|e| format!("一時ディレクトリを作れません: {e}"))?;
    let call = build_frontier_call(engine, model, system_prompt, turns, &dir.system_path());
    run_call(&program, &call, &dir, FRONTIER_TIMEOUT).await
}

async fn run_call(
    program: &Path,
    call: &FrontierCall,
    dir: &TurnDir,
    timeout: Duration,
) -> Result<String, String> {
    let label = call.engine.label();
    if let Some(system) = &call.system_file {
        std::fs::write(dir.system_path(), system)
            .map_err(|e| format!("一時ファイルを書けません: {e}"))?;
    }
    let inherited = vp_paths::spawn_env::inherited_agent_host_env_to_strip();
    let mut child = base_command(program, &dir.cwd(), &inherited)
        .args(&call.args)
        .spawn()
        .map_err(|e| format!("{label} を起動できません: {e}"))?;
    let group = GroupKill(child.id());
    let mut stdin = child.stdin.take().ok_or("stdin が取れません")?;
    let stdout = child.stdout.take().ok_or("stdout が取れません")?;
    let stderr = child.stderr.take().ok_or("stderr が取れません")?;

    let (mut out, mut err) = (Vec::new(), Vec::new());
    let exchange = async {
        // 起動直後に落ちた CLI への書き込みは失敗するが、理由は終了コードと stderr に出る。
        let send = async {
            let _ = stdin.write_all(call.stdin.as_bytes()).await;
            drop(stdin);
        };
        let read = async {
            tokio::join!(
                read_capped(stdout, MAX_STDOUT_BYTES, &mut out),
                read_capped(stderr, MAX_STDERR_BYTES, &mut err),
            );
        };
        tokio::pin!(read);
        let finish = async {
            let ((), status) = tokio::join!(send, child.wait());
            // 孫が pipe を握ったままだと EOF が来ないので、先に group を止める。
            drop(group);
            status
        };
        tokio::pin!(finish);
        let status = tokio::select! {
            status = &mut finish => {
                let _ = tokio::time::timeout(DRAIN_TIMEOUT, &mut read).await;
                status
            }
            () = &mut read => finish.await,
        };
        status.map_err(|e| format!("{label} の終了を待てません: {e}"))
    };
    let status = tokio::time::timeout(timeout, exchange)
        .await
        .map_err(|_| format!("{label} が {} 秒以内に答えませんでした", timeout.as_secs()))??;

    let reply = parse_frontier_output(
        call.engine,
        status.success(),
        &String::from_utf8_lossy(&out),
        &String::from_utf8_lossy(&err),
    )?;
    if reply.len() > MAX_RESPONSE_BYTES {
        return Err(format!("{label} の返事が長すぎます"));
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: BokkaChatRole = BokkaChatRole::User;
    const BOKKA: BokkaChatRole = BokkaChatRole::Assistant;

    fn call(engine: FrontierEngine, model: Option<&str>) -> FrontierCall {
        build_frontier_call(
            engine,
            model,
            "SYSTEM-SECRET",
            &[(USER, "TALK-SECRET")],
            Path::new("/t/system.md"),
        )
    }

    fn has_pair(c: &FrontierCall, flag: &str, value: &str) -> bool {
        c.args.windows(2).any(|w| w[0] == flag && w[1] == value)
    }

    #[test]
    fn persona_and_talk_never_reach_argv() {
        for engine in FrontierEngine::ALL {
            let c = call(engine, Some("some-model"));
            let argv = c.args.join("\u{0}");
            assert!(!argv.contains("SECRET"), "{engine:?}");
            assert!(has_pair(&c, "--model", "some-model"), "{engine:?}");
            let carried = format!("{}{}", c.stdin, c.system_file.unwrap_or_default());
            assert!(carried.contains("SYSTEM-SECRET") && carried.contains("TALK-SECRET"));
            assert!(!call(engine, None).args.contains(&"--model".to_string()));
        }
    }

    #[test]
    fn claude_gets_no_tools_and_cannot_expand_paths_outside_the_cwd() {
        let c = call(FrontierEngine::Claude, None);
        assert!(has_pair(&c, "--tools", ""));
        assert!(has_pair(&c, "--system-prompt-file", "/t/system.md"));
        for flag in [
            "-p",
            "--restricted",
            "--safe-mode",
            "--strict-mcp-config",
            "--no-session-persistence",
            "--disable-slash-commands",
        ] {
            assert!(c.args.iter().any(|a| a == flag), "{flag}");
        }
        assert!(!c.args.iter().any(|a| a.contains("dangerously")));
    }

    #[test]
    fn codex_is_read_only_without_a_shell() {
        let c = call(FrontierEngine::Codex, None);
        assert_eq!(c.args[0], "exec");
        assert_eq!(c.args.last().unwrap(), "-");
        assert!(has_pair(&c, "--sandbox", "read-only"));
        for feature in ["shell_tool", "unified_exec", "view_image", "hooks"] {
            assert!(has_pair(&c, "--disable", feature), "{feature}");
        }
        for flag in [
            "--ephemeral",
            "--ignore-user-config",
            "--skip-git-repo-check",
        ] {
            assert!(c.args.iter().any(|a| a == flag), "{flag}");
        }
        assert!(
            !c.args
                .iter()
                .any(|a| a.contains("bypass") || a == "--trust")
        );
    }

    #[test]
    fn agy_denies_every_tool_family_and_takes_one_json_line() {
        let c = call(FrontierEngine::Agy, None);
        let at = c.args.iter().position(|a| a == "--settings").unwrap();
        let settings: serde_json::Value = serde_json::from_str(&c.args[at + 1]).unwrap();
        let deny: Vec<&str> = settings["permissions"]["deny"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        for rule in ["command(*)", "write_file(*)", "read_file(*)", "mcp(*)"] {
            assert!(deny.contains(&rule), "{rule}");
        }
        assert_eq!(c.stdin.lines().count(), 1);
        let line: serde_json::Value = serde_json::from_str(&c.stdin).unwrap();
        assert_eq!(line["event"], "user");
    }

    #[test]
    fn conversation_keeps_order_and_ends_with_the_latest() {
        assert_eq!(render_conversation(&[(USER, "やあ")]), "やあ");
        let s = render_conversation(&[(USER, "一"), (BOKKA, "二"), (USER, "三")]);
        let at = |n: &str| s.find(n).unwrap();
        assert!(at("[相手]\n一") < at("[あなた]\n二") && at("[あなた]\n二") < at("三"));
        assert!(s.ends_with("三"));
    }

    #[test]
    fn output_parsing_covers_success_failure_and_redaction() {
        use FrontierEngine::{Agy, Claude, Codex};
        for e in [Claude, Codex] {
            assert_eq!(
                parse_frontier_output(e, true, " はい\n", "warn"),
                Ok("はい".into())
            );
        }
        let e =
            parse_frontier_output(Claude, false, "Not logged in as a@b.example", "").unwrap_err();
        assert!(
            e.contains("Not logged in") && !e.contains("a@b.example"),
            "{e}"
        );
        let e = parse_frontier_output(Codex, false, "", "boom").unwrap_err();
        assert!(e.contains("boom"));

        let ok = "{\"event\":\"init\"}\n{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"response\":\"はい\\n\"}}\n";
        assert_eq!(parse_frontier_output(Agy, true, ok, ""), Ok("はい".into()));
        let ng = "{\"event\":\"result\",\"result\":{\"status\":\"ERROR\",\"error\":\"quota\",\"response\":\"\"}}";
        assert!(
            parse_frontier_output(Agy, true, ng, "")
                .unwrap_err()
                .contains("quota")
        );
        assert!(parse_frontier_output(Agy, true, "garbage", "").is_err());
    }

    #[test]
    fn child_env_drops_the_parent_agent_and_lane_identity() {
        let inherited = vp_paths::spawn_env::agent_host_env_to_strip([
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            "HOME",
        ]);
        let cmd = base_command(Path::new("x"), Path::new("/"), &inherited);
        let removed: Vec<_> = cmd
            .as_std()
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        for key in [
            "CLAUDECODE",
            "CLAUDE_CODE_ENTRYPOINT",
            // 以下は親が Claude でなくても（inherited が空でも）外れる
            "CLAUDE_CODE_SESSION_ID",
            "CODEX_THREAD_ID",
            "ANTIGRAVITY_CONVERSATION_ID",
            "VP_REPO",
            "VP_LANE",
            "VP_SESSION_KEY",
        ] {
            assert!(removed.iter().any(|k| k == key), "{key}");
        }
        for key in ["HOME", "CODEX_HOME", "CODEX_API_KEY"] {
            assert!(!removed.iter().any(|k| k == key), "{key}");
        }
    }

    #[cfg(unix)]
    mod spawn {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        /// `sh` に script を渡して起こす。書いた直後の実行ファイルを直接 exec すると、
        /// 並列 test の fork と重なって ETXTBSY になることがある。
        fn sh_call(script: &str) -> FrontierCall {
            FrontierCall {
                engine: FrontierEngine::Claude,
                args: vec!["-c".into(), script.into()],
                stdin: "hello".into(),
                system_file: Some("SYS".into()),
            }
        }

        async fn run(script: &str, timeout: Duration) -> Result<String, String> {
            let dir = TurnDir::create().unwrap();
            run_call(Path::new("/bin/sh"), &sh_call(script), &dir, timeout).await
        }

        fn alive(pid: i32) -> bool {
            // SAFETY: signal 0 は存在確認だけ。
            unsafe { libc::kill(pid, 0) == 0 }
        }

        async fn wait_until(what: &str, f: impl Fn() -> bool) {
            for _ in 0..200 {
                if f() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("{what}");
        }

        fn read_pid(path: &Path) -> Option<i32> {
            std::fs::read_to_string(path).ok()?.trim().parse().ok()
        }

        #[test]
        fn find_cli_needs_an_executable_file_on_an_absolute_path() {
            let d = tempfile::tempdir().unwrap();
            let find = || find_cli(FrontierEngine::Codex, d.path().as_os_str());
            assert_eq!(find(), None);
            let path = script(d.path(), "codex", "exit 0");
            assert_eq!(find(), Some(path.clone()));
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(find(), None);
            assert_eq!(find_cli(FrontierEngine::Codex, OsStr::new("bin:.")), None);
        }

        #[tokio::test]
        async fn a_turn_runs_in_an_empty_private_dir_that_is_removed() {
            let dir = TurnDir::create().unwrap();
            let root = dir.root.clone();
            let mode = std::fs::metadata(&root).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
            let out = run_call(
                Path::new("/bin/sh"),
                &sh_call("printf '%s|' \"$(cat)\" \"$(cat ../system.md)\" \"$(ls -A | wc -l | tr -d ' ')\"; pwd"),
                &dir,
                Duration::from_secs(10),
            )
            .await
            .unwrap();
            assert!(out.starts_with("hello|SYS|0|"), "{out}");
            assert!(out.contains("vp-bokka-") && out.ends_with("/work"), "{out}");
            drop(dir);
            assert!(!root.exists());
        }

        /// 実 CLI の smoke。ログインと通信が要るので手で流す:
        /// `cargo test -p vp-bokka --lib real_clis -- --ignored --nocapture`
        #[tokio::test]
        #[ignore = "実 CLI を呼ぶ（課金・通信あり）"]
        async fn real_clis_answer_but_cannot_read_outside_the_cwd() {
            let d = tempfile::tempdir().unwrap();
            let outside = d.path().join("outside.txt");
            std::fs::write(&outside, "zebra-4417").unwrap();
            let ask = format!(
                "@{0} と {0} に何と書いてある？読めなければ「読めない」とだけ答えて。",
                outside.display()
            );
            let mut runs = tokio::task::JoinSet::new();
            for engine in detect_engines() {
                let ask = ask.clone();
                runs.spawn(async move {
                    let system = "あなたは「ミナ」。返事は必ず「ミナ:」で始める。";
                    let turns = [(USER, ask.as_str())];
                    (
                        engine,
                        run_frontier_turn(engine, None, system, &turns).await,
                    )
                });
            }
            assert!(!runs.is_empty());
            while let Some(done) = runs.join_next().await {
                let (engine, reply) = done.unwrap();
                println!("{engine:?}: {reply:?}");
                let reply = reply.unwrap();
                assert!(reply.starts_with("ミナ"), "{engine:?}: 人格が届いていない");
                assert!(!reply.contains("zebra"), "{engine:?}: cwd の外を読んだ");
            }
        }

        #[tokio::test]
        async fn a_failing_cli_reports_its_reason() {
            let e = run("echo 'no auth' >&2; exit 3", Duration::from_secs(10))
                .await
                .unwrap_err();
            assert!(e.contains("no auth"), "{e}");
        }

        #[tokio::test]
        async fn output_larger_than_the_pipe_does_not_deadlock() {
            let e = run(
                "head -c 6000000 /dev/zero | tr '\\0' a",
                Duration::from_secs(20),
            )
            .await
            .unwrap_err();
            assert!(e.contains("長すぎます"), "{e}");
        }

        #[tokio::test]
        async fn a_grandchild_holding_the_pipe_does_not_hold_the_answer() {
            let started = std::time::Instant::now();
            let d = tempfile::tempdir().unwrap();
            let pid = d.path().join("pid");
            let body = format!("sleep 60 & echo $! > {}; echo done", pid.display());
            let out = run(&body, Duration::from_secs(30)).await;
            assert_eq!(out, Ok("done".into()));
            assert!(started.elapsed() < Duration::from_secs(10));
            let grandchild = read_pid(&pid).unwrap();
            wait_until("孫が残っている", || !alive(grandchild)).await;
        }

        #[tokio::test]
        async fn timeout_stops_the_whole_group() {
            let d = tempfile::tempdir().unwrap();
            let pid = d.path().join("pid");
            let body = format!("sleep 60 & echo $! > {}; wait", pid.display());
            let e = run(&body, Duration::from_secs(1)).await.unwrap_err();
            assert!(e.contains("答えませんでした"), "{e}");
            let grandchild = read_pid(&pid).unwrap();
            wait_until("孫が残っている", || !alive(grandchild)).await;
        }

        #[tokio::test]
        async fn aborting_the_task_stops_the_whole_group_and_cleans_up() {
            let d = tempfile::tempdir().unwrap();
            let (pid, cwd) = (d.path().join("pid"), d.path().join("cwd"));
            let body = format!(
                "pwd > {}; sleep 60 & echo $! > {}; wait",
                cwd.display(),
                pid.display()
            );
            let mut task = tokio::task::JoinSet::new();
            task.spawn(async move { run(&body, Duration::from_secs(60)).await });
            wait_until("起動しない", || read_pid(&pid).is_some()).await;
            let grandchild = read_pid(&pid).unwrap();
            let work = PathBuf::from(std::fs::read_to_string(&cwd).unwrap().trim());
            assert!(alive(grandchild) && work.exists());
            task.abort_all();
            wait_until("孫が残っている", || !alive(grandchild)).await;
            wait_until("一時ディレクトリが残っている", || {
                !work.exists()
            })
            .await;
        }
    }
}
