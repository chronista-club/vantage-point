//! `vp remote` — Remote World listener の状態表示と、予備のペアリングトークンの発行・失効。

use anyhow::Result;
use clap::Subcommand;

use crate::daemon::remote::{RemoteInfo, auth, local_endpoints, pairing, remote_port, tls};

#[derive(Subcommand, Debug)]
pub enum RemoteCommands {
    /// 待ち受け状態・接続先・証明書の指紋（cert_sha256）を表示
    Status,
    /// ペアリングトークンを発行し、`vp://pair` URL を表示（発行済みなら同じものを再表示）
    Pair,
    /// ペアリングトークンを失効させる
    Revoke,
}

pub fn execute(cmd: RemoteCommands) -> Result<()> {
    match cmd {
        RemoteCommands::Status => status(),
        RemoteCommands::Pair => pair(),
        RemoteCommands::Revoke => revoke(),
    }
}

/// 稼働中の daemon が実際に使っている値。
fn running_info() -> Option<RemoteInfo> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .ok()?;
    let health: serde_json::Value = client
        .get(format!(
            "http://[::1]:{}/api/health",
            crate::cli::daemon_port()
        ))
        .send()
        .ok()?
        .json()
        .ok()?;
    from_health(&health)
}

pub(crate) fn from_health(health: &serde_json::Value) -> Option<RemoteInfo> {
    serde_json::from_value(health.get("remote")?.clone()).ok()
}

pub(crate) fn print_info(info: &RemoteInfo) {
    println!("  Remote QUIC: port {}", info.port);
    for endpoint in local_endpoints(info.port) {
        println!("    - {endpoint}");
    }
    println!("  cert_sha256: {}", info.cert_sha256);
}

fn status() -> Result<()> {
    let dir = vp_paths::vp_state_dir();
    match running_info() {
        Some(info) => {
            println!("📡 Remote Machine: 待ち受け中");
            print_info(&info);
        }
        None => {
            println!(
                "📡 Remote Machine: 停止中（daemon が未起動か、Remote listener が起動していません）"
            );
            match tls::load(&dir)? {
                Some(tls) => println!("  cert_sha256: {}", tls.cert_sha256),
                None => println!("  証明書: 未生成（daemon の起動時に作ります）"),
            }
        }
    }
    println!(
        "  Creo ID: {}",
        match auth::local_owner_sub() {
            Some(_) => "ログイン済み（同じアカウントの端末だけ接続できます）",
            None => "未ログイン（`vp auth login` するまで Creo ID では接続できません）",
        }
    );
    match pairing::load(&pairing::path(&dir))? {
        Some(pairing) => println!("  ペアリングトークン: 有効（発行 {}）", pairing.created_at),
        None => println!("  ペアリングトークン: なし"),
    }
    Ok(())
}

fn pair() -> Result<()> {
    let dir = vp_paths::vp_state_dir();
    let info = match running_info() {
        Some(info) => info,
        None => {
            println!("⚠️ Remote listener が動いていません。daemon の起動後に接続できます。");
            RemoteInfo {
                port: remote_port(crate::cli::daemon_port())?,
                cert_sha256: tls::load_or_create(&dir)?.cert_sha256,
            }
        }
    };
    let pairing = pairing::load_or_create(&pairing::path(&dir))?;
    println!("📱 Remote Machine ペアリング");
    print_info(&info);
    let endpoints = local_endpoints(info.port);
    if endpoints.is_empty() {
        println!("⚠️ 接続できる network interface がありません");
    }
    let name = hostname::get()
        .map(|h| h.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "Mac".into());
    println!("\n  同じ network の URL を 1 つ選んで端末で開いてください:");
    for endpoint in &endpoints {
        println!(
            "    {}",
            pair_url(endpoint, &info.cert_sha256, &pairing.credential(), &name)
        );
    }
    println!("\n  この URL を持つ人は誰でも接続できます。止める時は `vp remote revoke`。");
    Ok(())
}

fn revoke() -> Result<()> {
    if pairing::revoke(&pairing::path(&vp_paths::vp_state_dir()))? {
        println!("🔒 ペアリングトークンを失効させました（新しい接続とチャネルは拒否します）。");
        println!("   既に開いているチャネルは、端末が切断するか daemon を再起動するまで残ります。");
    } else {
        println!("ペアリングトークンはありません");
    }
    Ok(())
}

fn pair_url(host: &str, cert_sha256: &str, token: &str, name: &str) -> String {
    // form の `+` は空白だが iOS の URLComponents は `+` のまま読むので %20 にする（元の `+` は %2B になっている）。
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("host", host)
        .append_pair("cert_sha256", cert_sha256)
        .append_pair("token", token)
        .append_pair("name", name)
        .finish()
        .replace('+', "%20");
    format!("vp://pair?{query}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_url_round_trips_ipv6_token_and_name() {
        let raw = pair_url("[2001:db8::1]:32001", "ab", "pair:00ff", "書斎 Mac+1");
        assert!(!raw.contains('+') && !raw.contains(' '), "{raw}");
        let url = url::Url::parse(&raw).unwrap();
        assert_eq!((url.scheme(), url.host_str()), ("vp", Some("pair")));
        let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
        let expected = [
            ("host", "[2001:db8::1]:32001"),
            ("cert_sha256", "ab"),
            ("token", "pair:00ff"),
            ("name", "書斎 Mac+1"),
        ];
        assert_eq!(pairs, expected.map(|(k, v)| (k.to_string(), v.to_string())));
    }

    #[test]
    fn health_without_remote_means_not_listening() {
        assert_eq!(from_health(&serde_json::json!({"status": "ok"})), None);
        let health = serde_json::json!({"remote": {"port": 32001, "cert_sha256": "ab"}});
        assert_eq!(from_health(&health).unwrap().port, 32001);
    }
}
