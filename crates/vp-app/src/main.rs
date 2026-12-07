//! vp-app バイナリエントリポイント。
//! Windows は GUI subsystem で build する（console subsystem だと新 console が allocate され stdout/stderr の redirect が効かない）。
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

fn main() -> anyhow::Result<()> {
    // rustls の CryptoProvider を最初の QUIC 接続より前に install する。
    // 未 install だと rustls が panic し、購読スレッドが silent death して sidebar に lane が出なくなる。
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    vp_app::app::run()
}
