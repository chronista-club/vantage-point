//! tracing-subscriber 初期化。
//! Windows の GUI subsystem では stderr が NUL 化され redirect も効かないので、log は file に直接書く。

use std::path::PathBuf;

pub use vp_paths::kdl_log::{LOG_KEEP_FILES, LOG_MAX_BYTES};

pub struct LogInitResult {
    pub log_dir: PathBuf,
}

pub fn init_tracing() -> LogInitResult {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    let log_file = vp_paths::kdl_log::chronista_log_file("vp-app");
    let log_dir = log_file
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(vp_paths::kdl_log::chronista_log_dir);
    let _ = std::fs::create_dir_all(&log_dir);
    // 現行ファイルは bare 名 `vp-app.kdl.log` のまま（`tail -F` / `vp logs -f` を壊さない）、
    // 上限超過後の次の書き込み前に世代 `.1`.. へ逃がして行の分断を防ぐ。
    let file_appender = std::sync::Mutex::new(file_rotate::FileRotate::new(
        log_file,
        file_rotate::suffix::AppendCount::new(LOG_KEEP_FILES),
        file_rotate::ContentLimit::BytesSurpassed(LOG_MAX_BYTES),
        file_rotate::compression::Compression::None,
        None,
    ));

    // ⚠️ EnvFilter は明示されていない target を OFF にするので、RUST_LOG に vp_app が無いと vp_app が完全 silent になる。
    // 未指定なら `vp_app=info` を補い、noise 源（hyper_util 等）は読み込み後に `add_directive` で warn に上書きする。
    let mut env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| {
            tracing_subscriber::EnvFilter::new(
                "vp_app=info,vp_app::webview::terminal_ipc=warn,vantage_point=info",
            )
        })
        .add_directive("hyper_util=warn".parse().expect("static directive"))
        .add_directive("hyper=warn".parse().expect("static directive"))
        .add_directive("reqwest=warn".parse().expect("static directive"))
        .add_directive("h2=warn".parse().expect("static directive"))
        .add_directive("rustls=warn".parse().expect("static directive"));
    let user_rust_log = std::env::var("RUST_LOG").unwrap_or_default();
    if !user_rust_log
        .split(',')
        .any(|d| d.trim().starts_with("vp_app"))
    {
        env_filter = env_filter.add_directive("vp_app=info".parse().expect("static directive"));
    }
    // webview console bridge（target="webview"）も同じ理由で、未指定なら info を補う。
    if !user_rust_log
        .split(',')
        .any(|d| d.trim().starts_with("webview"))
    {
        env_filter = env_filter.add_directive("webview=info".parse().expect("static directive"));
    }

    let _ = tracing_subscriber::registry()
        .with(env_filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .event_format(crate::log_format::KdlFormatter)
                .with_writer(file_appender),
        )
        .try_init();

    tracing::info!(
        log_dir = %log_dir.display(),
        "vp-app 起動 (Creo UI mint-dark)"
    );

    LogInitResult { log_dir }
}
