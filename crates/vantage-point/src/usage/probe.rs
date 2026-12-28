use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::model::{EngineUsage, UsageEngine};
use super::parse;

#[async_trait]
pub trait UsageProbe: Send + Sync {
    async fn probe(&self, engine: UsageEngine) -> EngineUsage;
}

pub struct InertProbe;

#[async_trait]
impl UsageProbe for InertProbe {
    async fn probe(&self, engine: UsageEngine) -> EngineUsage {
        EngineUsage::failed(engine, "usage の取得は無効です")
    }
}

const QUICK_TIMEOUT: Duration = Duration::from_secs(25);
const GROK_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Default)]
pub struct CliProbe;

impl CliProbe {
    pub fn new() -> Self {
        Self
    }

    async fn claude(&self) -> EngineUsage {
        let home = dirs::home_dir().unwrap_or_default();
        let program = crate::lane::session_store::resolve_cli(
            "claude",
            &[
                home.join(".local/bin/claude"),
                home.join(".claude/local/claude"),
                PathBuf::from("/opt/homebrew/bin/claude"),
                PathBuf::from("/usr/local/bin/claude"),
            ],
        );
        claude_live_or_command(
            &super::live::CLAUDE_HOSTS,
            claude_command(&program),
            &claude_config_path(),
            QUICK_TIMEOUT,
        )
        .await
    }

    async fn muse(&self) -> EngineUsage {
        let program = crate::conversation::acp_host::AcpEngine::Muse.cli_path();
        let mut cmd = base_command(&program);
        cmd.args(["usage", "--json"]);
        muse_with_command(cmd, QUICK_TIMEOUT).await
    }

    async fn agy(&self) -> EngineUsage {
        let program = crate::conversation::acp_host::AcpEngine::Agy.cli_path();
        agy_with_command(agy_command(&program), QUICK_TIMEOUT).await
    }

    async fn codex(&self) -> EngineUsage {
        let program = crate::lane::codex_session::codex_cli_path();
        let mut cmd = base_command(&program);
        cmd.arg("app-server");
        let steps = [
            RpcStep::Request {
                id: 0,
                line: serde_json::json!({
                    "id": 0,
                    "method": "initialize",
                    "params": {
                        "capabilities": { "experimentalApi": true },
                        "clientInfo": {
                            "name": "vantage_point_usage",
                            "title": "Vantage Point usage meter",
                            "version": env!("CARGO_PKG_VERSION"),
                        }
                    }
                }),
            },
            RpcStep::Notify(serde_json::json!({ "method": "initialized", "params": {} })),
            RpcStep::Request {
                id: 1,
                line: serde_json::json!({
                    "id": 1,
                    "method": "account/rateLimits/read",
                    "params": { "excludeResetCreditDetails": true }
                }),
            },
        ];
        match stdio_rpc(cmd, &steps, QUICK_TIMEOUT).await {
            Ok(result) => parse::codex_from_rate_limits_read(&result),
            Err(e) => EngineUsage::failed(UsageEngine::Codex, format!("codex: {e}")),
        }
    }

    async fn grok(&self) -> EngineUsage {
        let program = crate::conversation::acp_host::AcpEngine::Grok.cli_path();
        let mut cmd = base_command(&program);
        cmd.args(["agent", "stdio"]);
        let steps = [
            RpcStep::Request {
                id: 0,
                line: serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 0,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": 1,
                        "clientCapabilities": {
                            "fs": { "readTextFile": false, "writeTextFile": false },
                            "terminal": false
                        },
                        "clientInfo": {
                            "name": "vantage-point-usage",
                            "version": env!("CARGO_PKG_VERSION"),
                        }
                    }
                }),
            },
            RpcStep::Request {
                id: 1,
                line: serde_json::json!({
                    "jsonrpc": "2.0", "id": 1, "method": "_x.ai/billing", "params": {}
                }),
            },
        ];
        match stdio_rpc(cmd, &steps, GROK_TIMEOUT).await {
            Ok(result) => parse::grok_from_billing(&result),
            Err(e) => EngineUsage::failed(UsageEngine::Grok, format!("grok: {e}")),
        }
    }
}

#[async_trait]
impl UsageProbe for CliProbe {
    async fn probe(&self, engine: UsageEngine) -> EngineUsage {
        match engine {
            UsageEngine::Claude => self.claude().await,
            UsageEngine::Codex => self.codex().await,
            UsageEngine::Agy => self.agy().await,
            UsageEngine::Grok => self.grok().await,
            UsageEngine::Muse => self.muse().await,
        }
    }
}

fn claude_config_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir).join(".claude.json");
    }
    dirs::home_dir().unwrap_or_default().join(".claude.json")
}

// probe に lane identity を継承すると hook がその lane を名乗るため、取り除く。
// Unix では MCP server の孫 process も残さないよう、process group ごと終了させる。
fn base_command(program: &str) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    cmd.current_dir(std::env::temp_dir())
        .env("PATH", crate::spawn_env::augmented_spawn_path())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    for key in crate::spawn_env::inherited_agent_host_env_to_strip() {
        cmd.env_remove(key);
    }
    for key in IDENTITY_ENV {
        cmd.env_remove(key);
    }
    cmd
}

/// VP が engine に焼く identity env（`conversation/codex_host.rs` 等の spawn と同じ 3 つ）。
/// probe の子は lane の engine ではないので持たせない。
const IDENTITY_ENV: [&str; 3] = ["VP_REPO", "VP_LANE", "VP_SESSION_KEY"];

/// エラー文に出す path。home は `~` にする（error は wire と state zone の file に乗るので、
/// user 名を含む絶対 path を残さない）。
fn display_path(path: &std::path::Path) -> String {
    match dirs::home_dir().and_then(|home| path.strip_prefix(home).ok().map(PathBuf::from)) {
        Some(rel) => format!("~/{}", rel.display()),
        None => path.display().to_string(),
    }
}

/// 相手（codex / grok）が返したエラー文から、メールアドレスらしき語を伏せる。
/// エラー文は wire と state zone の file に乗るので、念のため（ログイン状態のエラーは
/// account を名指しすることがある）。
fn redact_emails(text: &str) -> String {
    text.split(' ')
        .map(|word| {
            if word.contains('@') && word.contains('.') {
                "<redacted>"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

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
        // Windows は process group を作らず、直接の子だけを kill_on_drop が終了させる。
        #[cfg(not(unix))]
        let _ = self.0;
    }
}

fn spawn_error(name: &str, e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        format!("{name} が見つかりません（未インストール）")
    } else {
        format!("{name} を起動できません: {e}")
    }
}

enum RpcStep {
    Request { id: i64, line: Value },
    Notify(Value),
}

async fn stdio_rpc(
    mut cmd: tokio::process::Command,
    steps: &[RpcStep],
    timeout: Duration,
) -> Result<Value, String> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let program = display_path(std::path::Path::new(cmd.as_std().get_program()));
    let mut child = cmd.spawn().map_err(|e| spawn_error(&program, &e))?;
    let group = GroupKill(child.id());
    let mut stdin = child.stdin.take().ok_or("stdin が取れません")?;
    let stdout = child.stdout.take().ok_or("stdout が取れません")?;
    let mut lines = BufReader::new(stdout).lines();

    let exchange = async {
        let mut last = Value::Null;
        for step in steps {
            let (line, want) = match step {
                RpcStep::Request { id, line } => (line, Some(*id)),
                RpcStep::Notify(line) => (line, None),
            };
            let mut text = line.to_string();
            text.push('\n');
            stdin
                .write_all(text.as_bytes())
                .await
                .map_err(|e| format!("送信に失敗: {e}"))?;
            stdin
                .flush()
                .await
                .map_err(|e| format!("送信に失敗: {e}"))?;
            let Some(want) = want else {
                continue;
            };
            last = loop {
                let Some(raw) = lines
                    .next_line()
                    .await
                    .map_err(|e| format!("受信に失敗: {e}"))?
                else {
                    return Err("応答の前に終了しました（未ログインの可能性）".to_string());
                };
                let Ok(msg) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                if msg["id"].as_i64() != Some(want) || msg.get("method").is_some() {
                    continue;
                }
                if let Some(err) = msg.get("error") {
                    let text = err["message"].as_str().unwrap_or("不明なエラー");
                    return Err(redact_emails(text));
                }
                break msg["result"].clone();
            };
        }
        Ok(last)
    };
    let result = match tokio::time::timeout(timeout, exchange).await {
        Ok(r) => r,
        Err(_) => Err("時間内に応答がありません".to_string()),
    };
    drop(group);
    let _ = child.start_kill();
    let _ = child.wait().await;
    result
}

fn claude_command(program: &str) -> tokio::process::Command {
    let mut cmd = base_command(program);
    cmd.args([
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--no-session-persistence",
        "--settings",
        r#"{"disableAllHooks":true}"#,
    ]);
    cmd
}

/// 稼働中の host に聞き、居ない・答えない・窓が読めない時だけ CLI を起こす。
async fn claude_live_or_command(
    hosts: &super::live::LiveClaudeHosts,
    cmd: tokio::process::Command,
    path: &std::path::Path,
    timeout: Duration,
) -> EngineUsage {
    if let Some(host) = hosts.latest() {
        let error = match host.get_usage().await {
            Ok(body) => {
                let config = read_claude_config(path).await;
                let usage = parse::claude_from_get_usage(&body, config.as_ref());
                match usage.error {
                    None if !usage.windows.is_empty() => return usage,
                    None => "窓がありません".to_string(),
                    Some(e) => e,
                }
            }
            Err(e) => e,
        };
        tracing::debug!(
            "usage: 稼働中の Claude から取れず CLI を起こす: {}",
            redact_emails(&error)
        );
    }
    claude_with_command(cmd, path, timeout).await
}

async fn read_claude_config(path: &std::path::Path) -> Option<Value> {
    let bytes = tokio::fs::read(path).await.ok()?;
    serde_json::from_slice(&bytes).ok()
}

async fn claude_with_command(
    cmd: tokio::process::Command,
    path: &std::path::Path,
    timeout: Duration,
) -> EngineUsage {
    let response = claude_control_response(cmd, timeout).await;
    // CLI 自身が cache を更新するので応答の後に読む。設定が無くても能動取得は使える。
    let config = read_claude_config(path).await;
    let mut usage = match response {
        Ok(v) => parse::claude_from_get_usage(&v, config.as_ref()),
        Err(e) => EngineUsage::failed(UsageEngine::Claude, e),
    };
    if usage.error.is_some() {
        if let Some(config) = config.as_ref() {
            let cache = parse::claude_from_config(config);
            if cache.error.is_none() {
                return cache;
            }
            usage.plan = cache.plan.or(usage.plan);
            usage.tier = cache.tier.or(usage.tier);
        }
        usage.error = usage.error.map(|e| redact_emails(&e));
    }
    usage
}

/// `skip_behaviors` は手元の transcript の集計（重い）を省く。
pub(crate) fn get_usage_request() -> Value {
    serde_json::json!({ "subtype": "get_usage", "skip_behaviors": true })
}

async fn claude_control_response(
    mut cmd: tokio::process::Command,
    timeout: Duration,
) -> Result<Value, String> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| spawn_error("claude", &e))?;
    let group = GroupKill(child.id());
    let mut stdin = child.stdin.take().ok_or("stdin が取れません")?;
    let mut lines = BufReader::new(child.stdout.take().ok_or("stdout が取れません")?).lines();
    let exchange = async {
        let request = serde_json::json!({"type":"control_request","request_id":"usage-1","request":get_usage_request()});
        stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .map_err(|e| format!("送信に失敗: {e}"))?;
        stdin
            .flush()
            .await
            .map_err(|e| format!("送信に失敗: {e}"))?;
        while let Some(raw) = lines
            .next_line()
            .await
            .map_err(|e| format!("受信に失敗: {e}"))?
        {
            let Ok(msg) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if msg["type"] == "control_response" && msg["response"]["request_id"] == "usage-1" {
                let response = &msg["response"];
                return if response["subtype"] == "success" {
                    Ok(response["response"].clone())
                } else {
                    Err(response["error"]
                        .as_str()
                        .filter(|e| !e.is_empty())
                        .unwrap_or("get_usage に失敗しました")
                        .to_string())
                };
            }
        }
        Err("get_usage の応答の前に終了しました".into())
    };
    let result = match tokio::time::timeout(timeout, exchange).await {
        Ok(result) => result,
        Err(_) => Err("get_usage が時間内に返りません".into()),
    };
    drop(group);
    let _ = child.start_kill();
    let _ = child.wait().await;
    result
}

async fn muse_with_command(mut cmd: tokio::process::Command, timeout: Duration) -> EngineUsage {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return EngineUsage::failed(UsageEngine::Muse, spawn_error("muse", &e)),
    };
    let _group = GroupKill(child.id());
    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => {
            return EngineUsage::failed(UsageEngine::Muse, format!("muse の待機に失敗: {e}"));
        }
        Err(_) => return EngineUsage::failed(UsageEngine::Muse, "muse usage が時間内に返りません"),
    };
    let mut usage = match serde_json::from_slice::<Value>(&output.stdout) {
        Ok(v) => parse::muse_from_usage(&v),
        Err(_) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let detail = if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                stderr.trim()
            };
            EngineUsage::failed(
                UsageEngine::Muse,
                format!(
                    "muse usage の出力を読めません（exit {}）: {detail}",
                    output.status
                ),
            )
        }
    };
    usage.error = usage.error.map(|e| redact_emails(&e));
    usage
}

/// 会話を作らず、model も呼ばない専用 subcommand（agy 1.5.22 から）。
fn agy_command(program: &str) -> tokio::process::Command {
    let mut cmd = base_command(program);
    cmd.args(["usage", "--json"]);
    cmd
}

async fn agy_with_command(mut cmd: tokio::process::Command, timeout: Duration) -> EngineUsage {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return EngineUsage::failed(UsageEngine::Agy, spawn_error("agy", &e)),
    };
    let _group = GroupKill(child.id());
    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            return EngineUsage::failed(UsageEngine::Agy, format!("agy の待機に失敗: {e}"));
        }
        Err(_) => return EngineUsage::failed(UsageEngine::Agy, "agy usage が時間内に返りません"),
    };
    match serde_json::from_slice::<Value>(&output.stdout) {
        Ok(v) => {
            let usage = parse::agy_from_usage(&v);
            // 読める形でも、終了コードが失敗なら値を信じない（parse の理由があればそちらを出す）。
            if !output.status.success() && usage.error.is_none() {
                return EngineUsage::failed(
                    UsageEngine::Agy,
                    format!("agy usage が失敗しました（exit {}）", output.status),
                );
            }
            usage
        }
        Err(_) => EngineUsage::failed(
            UsageEngine::Agy,
            format!("agy usage の出力を読めません（exit {}）", output.status),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agy_command_uses_the_usage_subcommand_without_a_prompt() {
        let cmd = agy_command("agy");
        let args: Vec<_> = cmd.as_std().get_args().collect();
        assert_eq!(args, ["usage", "--json"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agy_reports_unreadable_output_and_timeout() {
        let sh = |script: &str| {
            let mut cmd = base_command("/bin/sh");
            cmd.args(["-c", script]);
            cmd
        };
        let old = agy_with_command(sh("echo 'unknown command'; exit 2"), QUICK_TIMEOUT).await;
        let error = old.error.expect("読めない出力");
        assert!(error.starts_with("agy usage の出力を読めません"), "{error}");
        let slow = agy_with_command(sh("sleep 30"), Duration::from_millis(100)).await;
        assert_eq!(
            slow.error.as_deref(),
            Some("agy usage が時間内に返りません")
        );
        let ok = agy_with_command(
            sh(r#"echo '{"command":{"data":{"groups":[]}}}'"#),
            QUICK_TIMEOUT,
        )
        .await;
        assert_eq!(ok.error, None);
        let failed = agy_with_command(
            sh(r#"echo '{"command":{"data":{"groups":[]}}}'; exit 1"#),
            QUICK_TIMEOUT,
        )
        .await;
        let error = failed.error.expect("失敗の終了コード");
        assert!(error.starts_with("agy usage が失敗しました"), "{error}");
    }

    #[test]
    fn claude_command_disables_hooks_and_session_persistence() {
        let cmd = claude_command("claude");
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--no-session-persistence",
                "--settings",
                r#"{"disableAllHooks":true}"#
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_probe_matches_control_response_and_stops_without_a_turn() {
        let tmp = tempfile::tempdir().unwrap();
        let request_path = tmp.path().join("request.json");
        let mut cmd = base_command("/bin/sh");
        cmd.args(["-c", r#"
            IFS= read -r line
            printf '%s' "$line" > "$1"
            echo '{"type":"system"}'
            echo '{"type":"control_response","response":{"request_id":"other"}}'
            echo '{"type":"control_response","response":{"request_id":"usage-1","subtype":"success","response":{"subscription_type":"max","rate_limits":{"five_hour":{"utilization":18}}}}}'
            sleep 30
        "#, "test"]).arg(&request_path);
        let started = std::time::Instant::now();
        let usage =
            claude_with_command(cmd, &tmp.path().join("missing"), Duration::from_secs(2)).await;
        assert_eq!(usage.error, None);
        assert_eq!(usage.source, super::super::model::UsageSource::Poll);
        assert_eq!(usage.plan.as_deref(), Some("max"));
        assert_eq!(usage.windows[0].used_pct, 18.0);
        assert!(started.elapsed() < Duration::from_secs(3));
        let sent: Value =
            serde_json::from_str(&std::fs::read_to_string(request_path).unwrap()).unwrap();
        assert_eq!(
            sent,
            serde_json::json!({"type":"control_request","request_id":"usage-1","request":{"subtype":"get_usage","skip_behaviors":true}})
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_probe_falls_back_on_spawn_timeout_and_early_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config.json");
        std::fs::write(&config, r#"{"oauthAccount":{"planDisplayName":"Ultra"},"cachedUsageUtilization":{"fetchedAtMs":123,"utilization":{"seven_day":{"utilization":6}}}}"#).unwrap();
        let mut commands = vec![base_command("/nonexistent/claude")];
        for script in ["exit 0", "read l; sleep 30"] {
            let mut cmd = base_command("/bin/sh");
            cmd.args(["-c", script]);
            commands.push(cmd);
        }
        for cmd in commands {
            let usage = claude_with_command(cmd, &config, Duration::from_millis(100)).await;
            assert_eq!(usage.error, None);
            assert_eq!(usage.source, super::super::model::UsageSource::Cache);
            assert_eq!(usage.fetched_at_ms, Some(123));
            assert_eq!(usage.windows[0].used_pct, 6.0);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_error_without_cache_is_redacted() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cmd = base_command("/bin/sh");
        cmd.args(["-c", r#"read l; echo '{"type":"control_response","response":{"request_id":"usage-1","subtype":"error","error":"login person@example.com failed"}}'"#]);
        let usage =
            claude_with_command(cmd, &tmp.path().join("missing"), Duration::from_secs(2)).await;
        assert_eq!(usage.error.as_deref(), Some("login <redacted> failed"));
    }

    /// 起動した ClaudeHost が `get_usage` に `body` で答える（None = 答えない）。
    #[cfg(unix)]
    fn fake_host(dir: &std::path::Path, reply: Option<&str>) -> crate::conversation::ClaudeHost {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-claude");
        let reply = reply.unwrap_or(":");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
case "$*" in *--input-format*) ;; *) exit 1 ;; esac
while IFS= read -r line; do
  rid=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  case "$line" in *'"get_usage"'*) {reply} ;; esac
done
"#
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::conversation::ClaudeHost::spawn(crate::conversation::ClaudeHostConfig {
            cwd: dir.to_string_lossy().into_owned(),
            repo: "usage".into(),
            lane: "lead".into(),
            lane_label: "lead".into(),
            session_key: 1,
            resume_session_id: None,
            settings: Default::default(),
            permission_mode: None,
            claude_cli_path: Some(script.to_string_lossy().into_owned()),
        })
        .expect("spawn")
    }

    /// 呼ばれたら `spawned` を残し、42% と答える CLI。
    #[cfg(unix)]
    fn marking_cli(dir: &std::path::Path) -> tokio::process::Command {
        let mut cmd = base_command("/bin/sh");
        cmd.args(["-c", r#"
            touch "$1/spawned"
            read l
            echo '{"type":"control_response","response":{"request_id":"usage-1","subtype":"success","response":{"rate_limits":{"five_hour":{"utilization":42}}}}}'
        "#, "test"]).arg(dir);
        cmd
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_host_answers_usage_without_spawning_the_cli() {
        let state = crate::test_env::state_dir_async().await;
        let dir = state.path();
        let config = dir.join("config.json");
        std::fs::write(
            &config,
            r#"{"oauthAccount":{"planDisplayName":"Ultra","organizationRateLimitTier":"t20"}}"#,
        )
        .unwrap();
        let mut host = fake_host(
            dir,
            Some(
                r#"printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"subscription_type":"max","rate_limits":{"five_hour":{"utilization":18}}}}}\n' "$rid""#,
            ),
        );
        let hosts = super::super::live::LiveClaudeHosts::new();
        hosts.register(host.config_handle());
        let ask = || claude_live_or_command(&hosts, marking_cli(dir), &config, QUICK_TIMEOUT);

        let usage = ask().await;
        assert_eq!(usage.windows[0].used_pct, 18.0);
        assert_eq!(usage.source, super::super::model::UsageSource::Poll);
        assert_eq!(usage.plan.as_deref(), Some("Ultra"), "account の補完は同じ");
        assert_eq!(usage.tier.as_deref(), Some("t20"));
        assert!(!dir.join("spawned").exists(), "CLI を起こさない");

        host.stop().await.unwrap();
        let handle = host.config_handle();
        while !handle.is_finished() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(ask().await.windows[0].used_pct, 42.0);
        assert!(dir.join("spawned").exists(), "終了後は CLI に戻る");
        assert!(hosts.latest().is_none(), "終了した host は名簿に残らない");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_host_failure_falls_back_to_the_cli() {
        let state = crate::test_env::state_dir_async().await;
        let error = r#"printf '{"type":"control_response","response":{"subtype":"error","request_id":"%s","error":"Unsupported"}}\n' "$rid""#;
        let no_windows = r#"printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"rate_limits":{}}}}\n' "$rid""#;
        let no_limits = r#"printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$rid""#;
        for reply in [
            None,
            Some(error),
            Some(no_limits),
            Some(no_windows),
            Some("exit 0"),
        ] {
            let dir = tempfile::tempdir_in(state.path()).unwrap();
            let host = fake_host(dir.path(), reply);
            let hosts = super::super::live::LiveClaudeHosts::new();
            hosts.register(host.config_handle());
            let usage = claude_live_or_command(
                &hosts,
                marking_cli(dir.path()),
                &dir.path().join("missing"),
                QUICK_TIMEOUT,
            )
            .await;
            assert_eq!(usage.windows[0].used_pct, 42.0, "{reply:?}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn muse_probe_reads_json_and_redacts_diagnostics() {
        let mut cmd = base_command("/bin/sh");
        cmd.args([
            "-c",
            r#"echo '{"allowance":{"window":{"usedPercent":70}}}'"#,
        ]);
        let usage = muse_with_command(cmd, Duration::from_secs(2)).await;
        assert_eq!(usage.error, None);
        assert_eq!(usage.windows[0].used_pct, 70.0);
        for script in [
            "echo 'login person@example.com failed' >&2; exit 1",
            r#"echo '{"allowance":null,"reason":"person@example.com","hint":"login"}'"#,
        ] {
            let mut cmd = base_command("/bin/sh");
            cmd.args(["-c", script]);
            let usage = muse_with_command(cmd, Duration::from_secs(2)).await;
            let error = usage.error.unwrap();
            assert!(error.contains("<redacted>"));
            assert!(!error.contains("person@example.com"));
        }
        let mut cmd = base_command("/bin/sh");
        cmd.args(["-c", "sleep 30"]);
        assert!(
            muse_with_command(cmd, Duration::from_millis(100))
                .await
                .error
                .unwrap()
                .contains("時間内")
        );
    }

    #[tokio::test]
    #[ignore = "本物の CLI を起動する（手動の確認用）"]
    async fn real_cli_probe_smoke() {
        let Ok(mode) = std::env::var("VP_USAGE_REAL_PROBE") else {
            return;
        };
        let probe = CliProbe::new();
        let mut engines = vec![UsageEngine::Claude, UsageEngine::Agy, UsageEngine::Codex];
        if mode.contains("grok") {
            engines.push(UsageEngine::Grok);
        }
        for engine in engines {
            let usage = probe.probe(engine).await;
            println!("{}", serde_json::to_string_pretty(&usage).unwrap());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_rpc_skips_notifications_and_returns_last_result() {
        let script = r#"
            read init
            echo '{"method":"remoteControl/status/changed","params":{}}'
            echo '{"id":0,"result":{"ok":true}}'
            read notify
            read req
            echo '{"id":7,"result":{"wrong":true}}'
            echo '{"id":1,"result":{"rateLimits":{"usedPercent":5}}}'
            sleep 5
        "#;
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.args(["-c", script]).kill_on_drop(true);
        let steps = [
            RpcStep::Request {
                id: 0,
                line: serde_json::json!({"id":0,"method":"initialize"}),
            },
            RpcStep::Notify(serde_json::json!({"method":"initialized"})),
            RpcStep::Request {
                id: 1,
                line: serde_json::json!({"id":1,"method":"x"}),
            },
        ];
        let result = stdio_rpc(cmd, &steps, Duration::from_secs(5))
            .await
            .expect("result");
        assert_eq!(result["rateLimits"]["usedPercent"], 5);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_rpc_surfaces_error_and_early_exit() {
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.args([
            "-c",
            r#"read l; echo '{"id":0,"error":{"code":-32601,"message":"Method not found"}}'"#,
        ]);
        let steps = [RpcStep::Request {
            id: 0,
            line: serde_json::json!({"id":0}),
        }];
        let err = stdio_rpc(cmd, &steps, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(err, "Method not found");

        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.args(["-c", "read l; exit 0"]);
        let err = stdio_rpc(cmd, &steps, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(err.contains("終了"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_rpc_times_out_and_kills_the_child() {
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.args(["-c", "read l; sleep 30"]);
        let steps = [RpcStep::Request {
            id: 0,
            line: serde_json::json!({"id":0}),
        }];
        let started = std::time::Instant::now();
        let err = stdio_rpc(cmd, &steps, Duration::from_millis(300))
            .await
            .unwrap_err();
        assert!(err.contains("時間内"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "kill して待たない"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_rpc_kills_grandchildren_too() {
        let mut cmd = base_command("/bin/sh");
        cmd.args([
            "-c",
            r#"sleep 30 & read l; echo "{\"id\":0,\"result\":{\"grandchild\":$!}}"; wait"#,
        ]);
        let steps = [RpcStep::Request {
            id: 0,
            line: serde_json::json!({"id":0}),
        }];
        let result = stdio_rpc(cmd, &steps, Duration::from_secs(5))
            .await
            .expect("result");
        let pid = result["grandchild"].as_i64().expect("pid") as i32;
        let mut alive = true;
        for _ in 0..40 {
            // SAFETY: signal 0 は存在確認だけ（何も送らない）。
            alive = unsafe { libc::kill(pid, 0) } == 0;
            if !alive {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!alive, "孫（pid {pid}）が残っている");
    }

    #[test]
    fn error_text_hides_home_and_email() {
        let home = dirs::home_dir().expect("home");
        assert_eq!(display_path(&home.join(".claude.json")), "~/.claude.json");
        assert_eq!(
            display_path(std::path::Path::new("/etc/x.json")),
            "/etc/x.json"
        );
        assert_eq!(
            redact_emails("Not logged in as someone@example.com (run login)"),
            "Not logged in as <redacted> (run login)"
        );
        assert_eq!(redact_emails("Method not found"), "Method not found");
    }

    #[test]
    fn probe_children_do_not_inherit_lane_identity() {
        let cmd = base_command("/bin/sh");
        let removed: Vec<String> = cmd
            .as_std()
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().to_string())
            .collect();
        for key in IDENTITY_ENV {
            assert!(
                removed.iter().any(|k| k == key),
                "{key} を剥がしていない: {removed:?}"
            );
        }
    }

    #[test]
    fn missing_binary_is_reported_as_not_installed() {
        let e = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert!(spawn_error("grok", &e).contains("未インストール"));
    }
}
