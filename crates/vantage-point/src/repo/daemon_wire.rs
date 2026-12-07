//! unison の client は drop しても UDP socket を解放しないので、接続は 1 本を cache して再利用する（per-call 新造は fd leak）。

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

/// wire_recv の long-poll（≤25s）と unison 内部 timeout 30s より長く取り、daemon wedge 時の無言ハングを防ぐ。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(40);

/// 破棄は必ず `disconnect()` 経由 — drop 任せでは UDP socket が解放されない。
struct WireLink {
    client: unison::ProtocolClient,
    channel: unison::UnisonChannel,
}

static WIRE_LINK: Mutex<Option<Arc<WireLink>>> = Mutex::const_new(None);

pub(crate) fn daemon_port() -> u16 {
    crate::cli::daemon_port()
}

/// lock は接続確立まで保持（同時 reconnect 防止）。request は lock 外 — channel は message_id で多重化されている。
async fn get_or_connect(addr: &str) -> Result<Arc<WireLink>, String> {
    let mut guard = WIRE_LINK.lock().await;
    if let Some(link) = guard.as_ref() {
        if link.client.is_connected().await {
            return Ok(Arc::clone(link));
        }
        if let Some(stale) = guard.take() {
            let _ = stale.client.disconnect().await;
        }
    }
    let transport = unison::network::quic::QuicClient::builder()
        .trust_anchors(unison::network::TrustAnchors::SkipVerification)
        .build()
        .map_err(|e| format!("QUIC client build failed: {e}"))?;
    let client = unison::ProtocolClient::new(transport);
    client.connect(addr).await.map_err(|e| {
        format!(
            "daemon unreachable ({addr}): {e} — wire/delegation store は daemon に \
             中央化されています。 `vp daemon start` を確認してください"
        )
    })?;
    let channel = match client.open_channel("wire").await {
        Ok(ch) => ch,
        Err(e) => {
            let _ = client.disconnect().await;
            return Err(format!("open wire channel 失敗 ({addr}): {e}"));
        }
    };
    let link = Arc::new(WireLink { client, channel });
    *guard = Some(Arc::clone(&link));
    Ok(link)
}

/// `Arc::ptr_eq` で自分が使った接続だけを落とし、他 task が張り直した接続を巻き添えにしない。
async fn invalidate(link: &Arc<WireLink>) {
    let mut guard = WIRE_LINK.lock().await;
    if guard.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, link))
        && let Some(stale) = guard.take()
    {
        let _ = stale.client.disconnect().await;
    }
}

/// 旧 daemon は成功 frame に `{"error": <msg>}` を詰めて断るので、それも Err にする。
pub(crate) async fn call(
    path: &str,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    // QUIC(rustls) は CryptoProvider の install が前提 (install 済みなら no-op)。
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let method = path.strip_prefix("/api/").unwrap_or(path);
    let addr = format!("[::1]:{}", daemon_port());

    // 無条件に cache を破棄すると並行中の健全な呼び出しを巻き添えにし reconnect storm を招く。
    // critical section は await を跨がないので std::sync::Mutex で足りる。
    let used_link: std::sync::Mutex<Option<Arc<WireLink>>> = std::sync::Mutex::new(None);
    let work = async {
        let link = get_or_connect(&addr).await?;
        *used_link.lock().expect("used_link poisoned") = Some(Arc::clone(&link));
        match link
            .channel
            .request::<serde_json::Value, serde_json::Value>(method, &payload)
            .await
        {
            Ok(resp) => {
                // 旧 daemon の success frame に入る {"error":..} も Err に変換する。
                if let Some(err) = resp.get("error").and_then(|v| v.as_str()) {
                    return Err(err.to_string());
                }
                Ok::<serde_json::Value, String>(resp)
            }
            Err(e) => {
                // 接続が死んでいる時だけ破棄する。app 層エラーで生きている接続まで落とさない。
                if !link.client.is_connected().await {
                    invalidate(&link).await;
                }
                Err(format!("wire channel request ({method}) 失敗: {e}"))
            }
        }
    };
    match tokio::time::timeout(REQUEST_TIMEOUT, work).await {
        Ok(result) => result,
        Err(_) => {
            let link = used_link.lock().expect("used_link poisoned").take();
            if let Some(link) = link {
                invalidate(&link).await;
            }
            Err(format!(
                "daemon ({addr}) wire channel ({method}) が {}s 以内に応答しませんでした",
                REQUEST_TIMEOUT.as_secs()
            ))
        }
    }
}
