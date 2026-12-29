use anyhow::Result;

#[derive(serde::Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
    pub pid: u32,
    #[serde(default)]
    pub repo_dir: Option<String>,
}

pub fn daemon_port() -> u16 {
    vp_paths::default_daemon_port()
}

pub fn list_instances(config: &crate::config::Config) -> Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let client = crate::daemon::client::DaemonControlClient::connect(daemon_port(), 3)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "daemon (port {}) に接続できません。 `vp daemon start` で起動してください: {}",
                    daemon_port(),
                    e
                )
            })?;

        // registry 取得失敗を空一覧に潰すと、稼働中の repo まで不在と表示してしまう。
        let processes = client.processes_list().await.map_err(|e| {
            anyhow::anyhow!("稼働 repo の取得に失敗しました（daemon に届いていない可能性）: {e}")
        })?;
        if processes.is_empty() {
            println!("No running repos found.");
            return Ok(());
        }
        let lane_counts = match client.lanes_list().await {
            Ok(lanes) => crate::discovery::count_lanes_by_repo_entries(&lanes),
            Err(e) => {
                eprintln!("⚠ lane 一覧の取得に失敗（LANES は - で表示）: {e}");
                Default::default()
            }
        };
        let instances: Vec<String> = processes
            .iter()
            .filter_map(|p| {
                p.get("repo_path")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
            .collect();

        let cwd = std::env::current_dir()
            .ok()
            .and_then(|p| dunce::canonicalize(&p).ok())
            .map(|p| p.display().to_string());

        let names: Vec<String> = instances
            .iter()
            .map(|path| crate::resolve::repo_name_from_path(path, config))
            .collect();
        let w = names
            .iter()
            .map(|n| n.chars().count())
            .max()
            .unwrap_or(0)
            .max("REPO".len());

        println!();
        println!("  {:<w$} {:>5}  STATUS", "REPO", "LANES");
        println!("  {:<w$} {:>5}  ──────", "─".repeat(w), "─────");

        for (inst, name) in instances.iter().zip(&names) {
            let is_cwd = if let Some(cwd_str) = &cwd {
                let canonical_proj = dunce::canonicalize(inst)
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| inst.clone());
                // Windows の子ディレクトリも一致させるため、prefix 判定には OS の区切り文字を使う。
                let prefix = format!("{}{}", canonical_proj, std::path::MAIN_SEPARATOR);
                cwd_str == &canonical_proj || cwd_str.starts_with(&prefix)
            } else {
                false
            };
            let marker = if is_cwd { "  ← cwd" } else { "" };
            // daemon に問い合わせできなかった場合は lane 数不明として `-` を出す
            // （repo 一覧そのものは出せるべきなので、lane 取得失敗で表を潰さない）。
            let (lanes, status) = match lane_counts.get(name) {
                Some(c) if c.running > 0 => (c.total.to_string(), "active"),
                Some(c) => (c.total.to_string(), "idle"),
                None => ("-".to_string(), "idle"),
            };
            println!("  {:<w$} {:>5}  {}{}", name, lanes, status, marker);
        }
        println!();
        println!("詳細: vp lane list");
        Ok(())
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DebugMode {
    #[default]
    None,
    Simple,
    Detail,
}

pub fn parse_debug_env() -> Option<DebugMode> {
    std::env::var("VANTAGE_DEBUG")
        .ok()
        .and_then(|v| match v.to_lowercase().as_str() {
            "none" | "off" | "0" | "false" => Some(DebugMode::None),
            "simple" | "1" | "true" => Some(DebugMode::Simple),
            "detail" | "detailed" | "2" | "verbose" => Some(DebugMode::Detail),
            _ => None,
        })
}

// 共有 host の target も含めないと、その警告が daemon のログから消える。
fn vp_log_directive(level: &str) -> String {
    format!("vantage_point={level},agent_chat_acp={level}")
}

const DAEMON_DEFAULT_FILTER: &str = "vantage_point=info,agent_chat_acp=info,vp_app=info,\
     hyper=warn,hyper_util=warn,reqwest=warn,h2=warn,\
     tokio_tungstenite=warn,tungstenite=warn,\
     quinn=warn,quinn_proto=warn,quinn_udp=warn,\
     rustls=warn,rustls_post_quantum=warn";

fn rust_log_from_settings(settings: &crate::settings_file::SettingsFile) -> Option<String> {
    settings
        .log_level_valid()
        .map(|level| vp_log_directive(&level.to_ascii_lowercase()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TracingRole {
    Cli,
    Daemon,
}

pub fn init_tracing(debug_mode: DebugMode, role: TracingRole) {
    crate::panic_hook::install();

    use vp_paths::kdl_log::{LOG_KEEP_FILES, LOG_MAX_BYTES};
    let directive = std::env::var("VP_LOG")
        .map(|level| vp_log_directive(&level))
        .or_else(|_| std::env::var("RUST_LOG"))
        .ok()
        .or_else(|| match debug_mode {
            DebugMode::Simple => Some(vp_log_directive("info")),
            DebugMode::Detail => Some(vp_log_directive("debug")),
            DebugMode::None if role == TracingRole::Daemon => {
                rust_log_from_settings(&crate::settings_file::SettingsFile::load())
            }
            DebugMode::None => None,
        });
    let env_filter = directive
        .and_then(|value| tracing_subscriber::EnvFilter::try_new(value).ok())
        .unwrap_or_else(|| {
            tracing_subscriber::EnvFilter::new(match role {
                TracingRole::Cli => "warn",
                TracingRole::Daemon => DAEMON_DEFAULT_FILTER,
            })
        });

    // GUI subsystem では stderr が NUL になるため、ファイルへ出力する。
    if let Ok(path_str) = std::env::var("VP_DAEMON_LOG_FILE")
        && !path_str.is_empty()
    {
        let path = std::path::PathBuf::from(&path_str);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // 行途中で分断されないよう、上限超過後の次の書き込み前にローテする。
        let appender = std::sync::Mutex::new(file_rotate::FileRotate::new(
            &path,
            file_rotate::suffix::AppendCount::new(LOG_KEEP_FILES),
            file_rotate::ContentLimit::BytesSurpassed(LOG_MAX_BYTES),
            file_rotate::compression::Compression::None,
            None,
        ));
        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_ansi(false)
            .event_format(DaemonKdlFormatter)
            .with_writer(appender)
            .init();
        return;
    }

    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
}

/// `vp-daemon` 用の 1 行 KDL v2 formatter（`docs/spec/04-chronista-common-log.md` 準拠）。
struct DaemonKdlFormatter;

impl<S, N> tracing_subscriber::fmt::FormatEvent<S, N> for DaemonKdlFormatter
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    N: for<'a> tracing_subscriber::fmt::FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &tracing_subscriber::fmt::FmtContext<'_, S, N>,
        mut writer: tracing_subscriber::fmt::format::Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std::fmt::Result {
        use vp_paths::kdl_log::write_kdl_string;

        let meta = event.metadata();
        let level = match *meta.level() {
            tracing::Level::ERROR => "error",
            tracing::Level::WARN => "warn",
            tracing::Level::INFO => "info",
            tracing::Level::DEBUG => "debug",
            tracing::Level::TRACE => "trace",
        };
        let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        write!(writer, "{level} ts=")?;
        write_kdl_string(&mut writer, &ts)?;
        write!(writer, " service=\"vp-daemon\" target=")?;
        write_kdl_string(&mut writer, meta.target())?;

        let mut visitor = DaemonKdlVisitor {
            writer: &mut writer,
            message: None,
            error: None,
        };
        event.record(&mut visitor);
        if let Some(e) = visitor.error {
            return Err(e);
        }
        if let Some(msg) = visitor.message {
            write!(writer, " ")?;
            write_kdl_string(&mut writer, &msg)?;
        }
        writeln!(writer)
    }
}

struct DaemonKdlVisitor<'a, 'w> {
    writer: &'a mut tracing_subscriber::fmt::format::Writer<'w>,
    message: Option<String>,
    error: Option<std::fmt::Error>,
}

impl tracing::field::Visit for DaemonKdlVisitor<'_, '_> {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if self.error.is_some() {
            return;
        }
        if field.name() == "message" {
            self.message = Some(value.to_string());
            return;
        }
        if vp_paths::kdl_log::is_reserved_header_key(field.name()) {
            return;
        }
        if let Err(e) = vp_paths::kdl_log::write_kdl_str_prop(self.writer, field.name(), value) {
            self.error = Some(e);
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if self.error.is_some() {
            return;
        }
        let s = format!("{value:?}");
        if field.name() == "message" {
            self.message = Some(s);
            return;
        }
        if vp_paths::kdl_log::is_reserved_header_key(field.name()) {
            return;
        }
        if let Err(e) = vp_paths::kdl_log::write_kdl_prop(
            self.writer,
            field.name(),
            &vp_paths::kdl_log::kdl_string(&s),
        ) {
            self.error = Some(e);
        }
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        if self.error.is_some() || vp_paths::kdl_log::is_reserved_header_key(field.name()) {
            return;
        }
        if let Err(e) =
            vp_paths::kdl_log::write_kdl_prop(self.writer, field.name(), &value.to_string())
        {
            self.error = Some(e);
        }
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        if self.error.is_some() || vp_paths::kdl_log::is_reserved_header_key(field.name()) {
            return;
        }
        if let Err(e) =
            vp_paths::kdl_log::write_kdl_prop(self.writer, field.name(), &value.to_string())
        {
            self.error = Some(e);
        }
    }

    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        if self.error.is_some() || vp_paths::kdl_log::is_reserved_header_key(field.name()) {
            return;
        }
        if let Err(e) = vp_paths::kdl_log::write_kdl_prop(
            self.writer,
            field.name(),
            &vp_paths::kdl_log::format_kdl_f64(value),
        ) {
            self.error = Some(e);
        }
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        if self.error.is_some() || vp_paths::kdl_log::is_reserved_header_key(field.name()) {
            return;
        }
        if let Err(e) = vp_paths::kdl_log::write_kdl_prop(
            self.writer,
            field.name(),
            vp_paths::kdl_log::format_kdl_bool(value),
        ) {
            self.error = Some(e);
        }
    }
}

#[cfg(test)]
mod log_level_tests {
    use super::*;
    use crate::settings_file::SettingsFile;

    #[test]
    fn daemon_kdl_formatter_emits_valid_kdl_v2_with_service_and_bools() {
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .event_format(DaemonKdlFormatter)
            .with_writer(|| BufWriter)
            .finish();
        struct BufWriter;
        thread_local! {
            static BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        impl std::io::Write for BufWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                BUF.with(|b| b.borrow_mut().extend_from_slice(buf));
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        BUF.with(|b| b.borrow_mut().clear());
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(
                ok = true,
                retried = false,
                bytes = 512,
                "rpc process.wire_recv ok"
            );
        });
        let raw = BUF.with(|b| String::from_utf8(b.borrow().clone()).unwrap());
        let doc = club_kdl::Document::parse(raw.trim())
            .unwrap_or_else(|e| panic!("invalid KDL v2: {raw}\nerr={e}"));
        let node = doc.nodes().first().expect("1 node");
        assert_eq!(node.name(), "info");
        assert_eq!(
            node.prop("service").and_then(|v| v.as_string()),
            Some("vp-daemon")
        );
        assert_eq!(node.prop("ok").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(node.prop("retried").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(node.prop("bytes").and_then(|v| v.as_integer()), Some(512));
    }

    #[test]
    fn bytes_surpassed_rotation_never_splits_kdl_line() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let active = dir.path().join("vp-daemon.kdl.log");
        let mut rot = file_rotate::FileRotate::new(
            &active,
            file_rotate::suffix::AppendCount::new(5),
            file_rotate::ContentLimit::BytesSurpassed(140),
            file_rotate::compression::Compression::None,
            None,
        );
        for i in 0..10 {
            let line = format!(
                "info ts=\"2026-12-29T04:00:0{i}.000Z\" service=\"vp-daemon\" target=\"t\" \"msg-{i:02}-padding\"\n"
            );
            rot.write_all(line.as_bytes()).unwrap();
        }
        drop(rot);
        let mut total_lines = 0usize;
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            for line in text.lines() {
                club_kdl::Document::parse(line)
                    .unwrap_or_else(|e| panic!("split KDL in {}: {line}\n{e}", path.display()));
                total_lines += 1;
            }
        }
        assert_eq!(total_lines, 10);
    }

    fn with_level(level: &str) -> SettingsFile {
        SettingsFile {
            log_level: Some(level.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn unset_yields_no_directive() {
        assert_eq!(rust_log_from_settings(&SettingsFile::default()), None);
    }

    #[test]
    fn valid_level_becomes_crate_scoped_directive() {
        // scope を VP の code の target（`vantage_point` と共有 crate `agent_chat_acp`）に限るのは、
        // 依存 crate（quinn / rustls 等）の chatty log まで debug に落とさないため。
        assert_eq!(
            rust_log_from_settings(&with_level("debug")).as_deref(),
            Some("vantage_point=debug,agent_chat_acp=debug")
        );
    }

    #[test]
    fn level_is_normalized_to_lowercase() {
        // EnvFilter の directive は小文字しか受けない。file には大文字で書かれうるので、
        // 受理（log_level_valid）と正規化（ここ）を分けてある。
        assert_eq!(
            rust_log_from_settings(&with_level("DEBUG")).as_deref(),
            Some("vantage_point=debug,agent_chat_acp=debug")
        );
    }

    #[test]
    fn invalid_level_yields_no_directive() {
        // ⚠️ 綴り違いを素通しすると EnvFilter の directive が壊れて**全ログが黙る**
        // （設定 file の typo が観測手段そのものを奪う）。既定に倒すのが安全側。
        assert_eq!(rust_log_from_settings(&with_level("verbose")), None);
        assert_eq!(rust_log_from_settings(&with_level("")), None);
    }

    #[test]
    fn all_known_levels_produce_directives() {
        for level in ["trace", "debug", "info", "warn", "error"] {
            assert_eq!(
                rust_log_from_settings(&with_level(level)).as_deref(),
                Some(format!("vantage_point={level},agent_chat_acp={level}").as_str()),
                "level={level}"
            );
        }
    }

    #[test]
    fn shared_acp_host_warnings_pass_every_daemon_filter() {
        use tracing_subscriber::prelude::*;
        let enabled = |directive: &str| {
            let filter = tracing_subscriber::EnvFilter::try_new(directive).expect("directive");
            let subscriber = tracing_subscriber::registry().with(filter);
            tracing::subscriber::with_default(
                subscriber,
                || tracing::enabled!(target: "agent_chat_acp::host", tracing::Level::WARN),
            )
        };
        assert!(
            !enabled("vantage_point=info"),
            "この訊き方は、target の無い directive を見分ける"
        );
        assert!(enabled(DAEMON_DEFAULT_FILTER), "既定");
        assert!(enabled(&vp_log_directive("warn")), "VP_LOG / VANTAGE_DEBUG");
        assert!(
            enabled(&rust_log_from_settings(&with_level("warn")).expect("directive")),
            "settings.kdl"
        );
    }
}
