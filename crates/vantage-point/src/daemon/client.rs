//! Daemon への Unison チャネルクライアント
//!
//! Daemon (daemon :32000) に QUIC 接続し、daemon-repo / events channel を通じて
//! Process lifecycle の取得・event log の emit/query を行う。
//!
//! 接続時に channel を best-effort open し、以降は各 channel の
//! request() メソッドでリクエスト/レスポンスを行う。

use anyhow::{Context, Result};
use unison::network::MessageType;
use unison::{ProtocolClient, UnisonChannel};

use super::protocol::*;

/// daemon QUIC ポート（Daemon 統合: [::1]:32000）。
///
/// VP_PROFILE 分離: brew=32000 / dev=32100。 daemon port と同一 (`vp_paths::default_daemon_port()`)。
pub fn daemon_quic_port() -> u16 {
    crate::cli::daemon_port()
}

/// Daemon への Unison チャネルクライアント
///
/// daemon-repo / events channel を保持し、用途別にリクエストをルーティングする:
/// - daemon_repo_ch: VP-154 PR-2 — Process lifecycle (list / subscribe)
/// - events_ch: L2 (doc 27 §5-3) — event log (emit / query)
pub struct DaemonClient {
    /// VP-154 PR-2: daemon-repo チャネル（Process snapshot / lifecycle stream）
    /// open 失敗時は None (= daemon が古い binary で channel 不在のとき silent fallback)。
    daemon_repo_ch: Option<UnisonChannel>,
    /// L2 (doc 27 §5-3): events チャネル（event log の emit / query）。
    /// best-effort open、古い daemon で不在なら None（呼び出し時 error）。
    events_ch: Option<UnisonChannel>,
}

impl DaemonClient {
    /// Daemon に接続し、daemon-repo / events チャネルを best-effort open する（リトライ付き）
    ///
    /// 最大 `retries` 回、200ms 間隔で接続を試みる。
    pub async fn connect(port: u16, retries: u32) -> Result<Self> {
        let addr = format!("[::1]:{}", port);
        // VP-184: Builder API 移行 (dev default を明示、 PR-3 で mesh keypair に差し替え)。
        let transport = unison::network::quic::QuicClient::builder()
            .trust_anchors(unison::network::TrustAnchors::SkipVerification)
            .build()
            .context("QUIC クライアントの作成に失敗")?;
        let client = ProtocolClient::new(transport);

        for attempt in 0..retries {
            match client.connect(&addr).await {
                Ok(_) => {
                    tracing::info!("Daemon に接続 ({})", addr);

                    // VP-154 PR-2: daemon-repo は best-effort オープン (= 古い daemon で
                    // channel 不在なら None で fallback、 list/subscribe 呼び出し時 error 化)。
                    let daemon_repo_ch = match client.open_channel("daemon-repo").await {
                        Ok(ch) => Some(ch),
                        Err(e) => {
                            tracing::debug!(
                                "daemon-repo チャネル不在 (古い daemon バイナリ?): {}",
                                e
                            );
                            None
                        }
                    };

                    // L2: events も best-effort open（古い daemon は None で fallback）。
                    let events_ch = match client.open_channel("events").await {
                        Ok(ch) => Some(ch),
                        Err(e) => {
                            tracing::debug!("events チャネル不在 (古い daemon バイナリ?): {}", e);
                            None
                        }
                    };

                    return Ok(Self {
                        daemon_repo_ch,
                        events_ch,
                    });
                }
                Err(_) if attempt < retries - 1 => {
                    tracing::debug!(
                        "Daemon 接続リトライ ({}/{}): {}",
                        attempt + 1,
                        retries,
                        addr
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "Daemon 接続失敗 ({}回リトライ後): {} - {}",
                        retries,
                        addr,
                        e
                    ));
                }
            }
        }

        anyhow::bail!("Daemon 接続失敗: {}", addr)
    }

    // =========================================================================
    // VP-154 PR-2: daemon-repo 操作
    // =========================================================================

    /// daemon-repo.list — 現在の Process snapshot を取得する。
    ///
    /// 古い daemon バイナリで channel 不在なら error。 caller は `vp daemon stop && start`
    /// でバイナリ更新を促すか、 `/api/health` の agents field に fallback する。
    pub async fn daemon_processes_list(&self) -> Result<Vec<ProcessSnapshot>> {
        let ch = self.daemon_repo_ch.as_ref().ok_or_else(|| {
            anyhow::anyhow!("daemon-repo チャネル不在 (= daemon バイナリが古い、 PR-2 未反映)")
        })?;
        let resp = ch
            .request::<serde_json::Value, serde_json::Value>("list", &serde_json::json!({}))
            .await
            .map_err(|e| anyhow::anyhow!("daemon-repo.list 失敗: {}", e))?;
        let processes: Vec<ProcessSnapshot> = serde_json::from_value(resp["processes"].clone())
            .context("daemon-repo.list レスポンスの processes パースに失敗")?;
        Ok(processes)
    }

    /// L2 (doc 27 §5-3): event log に 1 件 emit し、払い出された seq を返す。
    pub async fn events_emit(
        &self,
        kind: &str,
        source: Option<&str>,
        data: serde_json::Value,
    ) -> Result<u64> {
        let ch = self.events_ch.as_ref().ok_or_else(|| {
            anyhow::anyhow!("events チャネル不在 (= daemon バイナリが古い、 event log 未対応)")
        })?;
        let payload = serde_json::json!({ "kind": kind, "source": source, "data": data });
        let resp = ch
            .request::<serde_json::Value, serde_json::Value>("emit", &payload)
            .await
            .map_err(|e| anyhow::anyhow!("events.emit 失敗: {}", e))?;
        resp["seq"]
            .as_u64()
            .context("events.emit レスポンスに seq なし")
    }

    /// L2 (doc 27 §5-3): event log を `since` cursor 以降で query する（古い順、最大 limit 件、0=全件）。
    pub async fn events_query(
        &self,
        since: u64,
        limit: usize,
    ) -> Result<Vec<super::event_log::LoggedEvent>> {
        let ch = self.events_ch.as_ref().ok_or_else(|| {
            anyhow::anyhow!("events チャネル不在 (= daemon バイナリが古い、 event log 未対応)")
        })?;
        let payload = serde_json::json!({ "since": since, "limit": limit });
        let resp = ch
            .request::<serde_json::Value, serde_json::Value>("query", &payload)
            .await
            .map_err(|e| anyhow::anyhow!("events.query 失敗: {}", e))?;
        serde_json::from_value(resp["events"].clone())
            .context("events.query レスポンスの events パースに失敗")
    }

    /// daemon-repo.subscribe — 現在の subscriber stream を確立し、 lifecycle event を
    /// `recv()` で取り出すための reference を返す。
    ///
    /// caller は返された channel reference に対して `recv().await` を loop で呼んで
    /// `ProcessLifecycleEvent` を取得する。 channel 不在は error。
    /// subscribe ack は内部で 1 回 request() で確認、 失敗時は error。
    pub async fn daemon_processes_subscribe(&self) -> Result<&UnisonChannel> {
        let ch = self.daemon_repo_ch.as_ref().ok_or_else(|| {
            anyhow::anyhow!("daemon-repo チャネル不在 (= daemon バイナリが古い、 PR-2 未反映)")
        })?;
        ch.request::<serde_json::Value, serde_json::Value>("subscribe", &serde_json::json!({}))
            .await
            .map_err(|e| anyhow::anyhow!("daemon-repo.subscribe 失敗: {}", e))?;
        Ok(ch)
    }

    /// subscribe stream から次の lifecycle event を取得する helper。
    ///
    /// `recv()` は internal の Event queue から ProtocolMessage を取り出し、
    /// method = "event" で来た payload を `ProcessLifecycleEvent` に decode する。
    /// 想定外の method (= 別 event 種別) は warn + skip する design (= 将来 拡張可能性)。
    pub async fn daemon_processes_recv_event(ch: &UnisonChannel) -> Result<ProcessLifecycleEvent> {
        loop {
            let msg = ch
                .recv()
                .await
                .map_err(|e| anyhow::anyhow!("daemon-repo recv 失敗: {}", e))?;
            if msg.msg_type != MessageType::Event {
                tracing::debug!("daemon-repo 想定外 msg_type を skip: {:?}", msg.msg_type);
                continue;
            }
            if msg.method != "event" {
                tracing::warn!("daemon-repo 想定外 event method を skip: {}", msg.method);
                continue;
            }
            let payload = msg
                .payload_as_value()
                .map_err(|e| anyhow::anyhow!("event payload パース失敗: {}", e))?;
            let event: ProcessLifecycleEvent =
                serde_json::from_value(payload).context("ProcessLifecycleEvent decode に失敗")?;
            return Ok(event);
        }
    }
}

/// daemon の "daemon-control" channel だけを open する軽量クライアント。
///
/// control plane 一元化: repos は daemon 権威 (db/machine) なので、 CLI は repo を経由せず
/// daemon に直接 Unison RPC する。 `DaemonClient` は daemon-repo / events を open するが、
/// one-shot CLI の repos 操作はそれらが不要なので daemon-control のみ open する。
pub struct DaemonControlClient {
    ch: UnisonChannel,
    /// 稼働 repo の read-only 照会用（`registry.list`）。
    ///
    /// 同一 QUIC connection 上の別 stream として open する（Unison の multiplex）。
    /// processes 一覧のために別接続を張らずに済ませるための同居で、古い daemon で
    /// channel 不在なら `None`（呼び出し時に error 化）。
    registry_ch: Option<UnisonChannel>,
    #[allow(dead_code)]
    addr: String,
}

impl DaemonControlClient {
    /// daemon に接続し daemon-control channel を open する（リトライ付き）。
    pub async fn connect(port: u16, retries: u32) -> Result<Self> {
        let addr = format!("[::1]:{}", port);
        let transport = unison::network::quic::QuicClient::builder()
            .trust_anchors(unison::network::TrustAnchors::SkipVerification)
            .build()
            .context("QUIC クライアントの作成に失敗")?;
        let client = ProtocolClient::new(transport);

        for attempt in 0..retries {
            match client.connect(&addr).await {
                Ok(_) => {
                    let ch = client.open_channel("daemon-control").await.map_err(|e| {
                        anyhow::anyhow!("daemon-control チャネルオープン失敗: {}", e)
                    })?;
                    // registry は best-effort（古い daemon で不在なら None）。
                    let registry_ch = client.open_channel("registry").await.ok();
                    return Ok(Self {
                        ch,
                        registry_ch,
                        addr,
                    });
                }
                Err(_) if attempt < retries - 1 => {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
                Err(e) => {
                    return Err(anyhow::anyhow!(
                        "daemon 接続失敗 ({}回リトライ後): {} - {}",
                        retries,
                        addr,
                        e
                    ));
                }
            }
        }
        anyhow::bail!("daemon 接続失敗: {}", addr)
    }

    /// daemon-control method を呼ぶ。daemon の失敗は Error frame で届き、request() が理由を含む
    /// Err に変換する（doc 27 §3.4.7）。Error frame 移行前の daemon（VP-163）は失敗を success frame の
    /// `{"error": ...}` で返すので、それも `Err` 化する。
    async fn call(&self, method: &str, payload: serde_json::Value) -> Result<serde_json::Value> {
        let resp = self
            .ch
            .request::<serde_json::Value, serde_json::Value>(method, &payload)
            .await
            .map_err(|e| anyhow::anyhow!("daemon-control.{} 失敗: {}", method, e))?;
        if let Some(err) = resp.get("error").and_then(|e| e.as_str()) {
            anyhow::bail!("{}", err);
        }
        Ok(resp)
    }

    /// 艦隊スイッチ（`devices/midi`）— VP が MIDI 機材を握るか、他アプリへ譲るか。
    ///
    /// `enabled` が `None` なら**読むだけ**（status）。戻りは `{enabled, devices}`。
    /// CoreMIDI の物理 port は単一 owner なので、OFF の間 ladyland 等が機材を開ける。
    pub async fn devices_midi(&self, enabled: Option<bool>) -> Result<serde_json::Value> {
        let payload = match enabled {
            Some(v) => serde_json::json!({ "enabled": v }),
            None => serde_json::json!({}),
        };
        self.call("devices/midi", payload).await
    }

    pub async fn midi_use(&self, payload: serde_json::Value) -> Result<serde_json::Value> {
        self.call("devices/midi-use", payload).await
    }

    pub async fn midi_nanokontrol(&self, payload: serde_json::Value) -> Result<serde_json::Value> {
        self.call("devices/midi-nanokontrol", payload).await
    }

    /// 登録 repo 一覧 (RepoInfo の JSON 配列、 ord = sidebar 並び順)。
    pub async fn repos_list(&self) -> Result<Vec<serde_json::Value>> {
        let resp = self.call("repos/list", serde_json::json!({})).await?;
        serde_json::from_value(resp).context("repos/list レスポンスのパースに失敗")
    }

    /// repo を追加 (追加された RepoInfo の JSON を返す)。
    pub async fn repos_add(&self, name: &str, path: &str) -> Result<serde_json::Value> {
        self.call(
            "repos/add",
            serde_json::json!({ "name": name, "path": path }),
        )
        .await
    }

    /// repo を削除 (path で特定)。
    pub async fn repos_remove(&self, path: &str) -> Result<()> {
        self.call("repos/remove", serde_json::json!({ "path": path }))
            .await?;
        Ok(())
    }

    /// repo 名を変更。
    pub async fn repos_rename(&self, path: &str, name: &str) -> Result<()> {
        self.call(
            "repos/rename",
            serde_json::json!({ "path": path, "name": name }),
        )
        .await?;
        Ok(())
    }

    /// repo の repo 自動起動 enabled を設定。
    pub async fn repos_set_enabled(&self, path: &str, enabled: bool) -> Result<()> {
        self.call(
            "repos/set_enabled",
            serde_json::json!({ "path": path, "enabled": enabled }),
        )
        .await?;
        Ok(())
    }

    /// 並び順を変更 (path を順に列挙)。
    pub async fn repos_reorder(&self, paths: &[String]) -> Result<()> {
        self.call("repos/reorder", serde_json::json!({ "paths": paths }))
            .await?;
        Ok(())
    }

    /// repo を起動する (旧 `vp sp start` の後継)。
    ///
    /// doc 44 P1 (fold-in): repo は daemon プロセス内の `Arc<RepoState>` なので、
    /// 「起動」は子プロセス spawn ではなく daemon の registry への登録を意味する。
    /// 既に起動済みなら daemon 側で no-op になる (二重起動は map のキー一意性が防ぐ)。
    pub async fn repos_start(&self, name: &str) -> Result<serde_json::Value> {
        self.call("repos/start", serde_json::json!({ "name": name }))
            .await
    }

    /// repo を停止する (旧 `vp sp stop` の後継)。
    pub async fn repos_stop(&self, name: &str) -> Result<()> {
        self.call("repos/stop", serde_json::json!({ "name": name }))
            .await?;
        Ok(())
    }

    // =====================================================================
    // doc 45 段 1 — HTTP `/api/daemon/*` にしか無かった面の Unison client。
    //
    // 旧 HTTP route は本 PR ではまだ残っている（撤去は doc 45 §5 の段 4）ので、
    // 一時的に同じ操作へ 2 経路がある。これは意図した中間状態で、
    // 「新面が動く → 旧面撤去」の順序（doc 44 で確立）を守るための構成。
    // =====================================================================

    /// repo を部分更新する（`name` / `enabled` の指定されたものだけ適用）。
    ///
    /// 両方 None なら daemon 側が `No fields to update` を返す（= 何も指定しない update は
    /// 呼び出し側のバグなので黙って成功にしない）。
    pub async fn repos_update(
        &self,
        path: &str,
        name: Option<&str>,
        enabled: Option<bool>,
    ) -> Result<()> {
        let mut payload = serde_json::json!({ "path": path });
        if let Some(name) = name {
            payload["name"] = serde_json::Value::String(name.to_string());
        }
        if let Some(enabled) = enabled {
            payload["enabled"] = serde_json::Value::Bool(enabled);
        }
        self.call("repos/update", payload).await?;
        Ok(())
    }

    /// ghost repo（dir が実在しない登録）を除去し、除去した repo 名を返す。
    pub async fn repos_sync(&self) -> Result<Vec<String>> {
        let resp = self.call("repos/sync", serde_json::json!({})).await?;
        Ok(resp
            .get("removed")
            .and_then(|r| r.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| e.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// repos.kdl を読み直して daemon の in-memory repos に反映させる。
    pub async fn repos_reload(&self) -> Result<()> {
        self.call("repos/reload", serde_json::json!({})).await?;
        Ok(())
    }

    /// repo を再起動する（daemon 側で stop + start を繋ぐ）。
    ///
    /// 内部に grace sleep + 起動確認が入るため、他の RPC より応答が遅い（数秒オーダー）。
    pub async fn repos_restart(&self, name: &str) -> Result<serde_json::Value> {
        self.call("repos/restart", serde_json::json!({ "name": name }))
            .await
    }

    /// repo の PointView を開く（未起動なら daemon 側が起動してから開く）。
    pub async fn repos_pointview(&self, name: &str) -> Result<()> {
        self.call("repos/pointview", serde_json::json!({ "name": name }))
            .await?;
        Ok(())
    }

    /// 全 repo 横断の lane 一覧（`vp ps` の LANES / STATUS 列の source）。
    ///
    /// 返るのは `LaneInfo` の JSON 配列。個別 lane の詳細操作は repo-proxy 経由。
    pub async fn lanes_list(&self) -> Result<Vec<serde_json::Value>> {
        self.lanes_list_filtered(None, None, None).await
    }

    /// filter 付きの lane 一覧（`repo` / `lane` / `agent`、いずれも省略可 = 無フィルタ）。
    ///
    /// 並びは repo 名昇順 → 同 repo 内は開発起点 (root) 先 → created_at 昇順
    /// （実装は `daemon::control_ops::collect_lanes`。doc 45 段 4 で旧 HTTP `GET /api/daemon/lanes` を
    /// 撤去し、この面が lane 一覧の唯一の入口になった）。
    pub async fn lanes_list_filtered(
        &self,
        repo: Option<&str>,
        lane: Option<&str>,
        agent: Option<&str>,
    ) -> Result<Vec<serde_json::Value>> {
        let mut payload = serde_json::json!({});
        for (key, value) in [("repo", repo), ("lane", lane), ("agent", agent)] {
            if let Some(value) = value {
                payload[key] = serde_json::Value::String(value.to_string());
            }
        }
        let resp = self.call("lanes/list", payload).await?;
        Ok(resp
            .get("lanes")
            .and_then(|l| l.as_array())
            .cloned()
            .unwrap_or_default())
    }

    /// user の「好み」設定（`settings.kdl`）を読む（doc 59）。
    ///
    /// 返るのは**書かれている key だけ**の object（未設定は field ごと省略）。
    pub async fn settings_get(&self) -> Result<serde_json::Value> {
        self.call("settings/get", serde_json::json!({})).await
    }

    /// user の「好み」設定を書き換え、**書き込み後の確定値**を返す（doc 59）。
    ///
    /// `payload` に載せた key だけが変わる（載せない key は不変）。空文字を渡すと
    /// その key は未設定に戻る（= 組み込み既定へ倒れる）。
    ///
    /// ⚠️ **書き手は daemon だけ** — GUI / CLI がそれぞれ file を書くと、同時実行で
    /// 片方の変更が消える。この RPC を通すことでその余地が構造的に無くなる。
    pub async fn settings_set(&self, payload: serde_json::Value) -> Result<serde_json::Value> {
        self.call("settings/set", payload).await
    }

    /// sub lane を作成する（daemon-canonical な descriptor を作る）。
    ///
    /// `branch` / `agent` 省略時は daemon 側で default を導出する
    /// （branch = `wip/<name>`（branch-step）、agent = config の `default_agent` → `claude`）。
    pub async fn lanes_create(
        &self,
        path: &str,
        name: &str,
        branch: Option<&str>,
        agent: Option<&str>,
    ) -> Result<serde_json::Value> {
        let mut payload = serde_json::json!({ "path": path, "name": name });
        for (key, value) in [("branch", branch), ("agent", agent)] {
            if let Some(value) = value {
                payload[key] = serde_json::Value::String(value.to_string());
            }
        }
        self.call("lanes/create", payload).await
    }

    /// repo の active lane (presence、Model Q) を設定する。
    pub async fn lanes_set_active(&self, path: &str, address: &str) -> Result<()> {
        self.call(
            "lanes/set_active",
            serde_json::json!({ "path": path, "address": address }),
        )
        .await?;
        Ok(())
    }

    /// 稼働中 repo の snapshot（`registry.list`）。
    ///
    /// 各要素は `{repo_name, port, pid, repo_path}`。fold-in 後は port=0 /
    /// pid=Daemon 自身なので、意味を持つのは name と path（doc 44 §5.3）。
    pub async fn processes_list(&self) -> Result<Vec<serde_json::Value>> {
        let ch = self
            .registry_ch
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("registry チャネル不在 (daemon バイナリが古い)"))?;
        let resp = ch
            .request::<serde_json::Value, serde_json::Value>("list", &serde_json::json!({}))
            .await
            .map_err(|e| anyhow::anyhow!("registry.list 失敗: {}", e))?;
        Ok(resp
            .get("processes")
            .and_then(|p| p.as_array())
            .cloned()
            .unwrap_or_default())
    }

    /// chronista-hub registry の daemon 一覧を取得する（daemon 経由で `nodes.Discover` を proxy）。
    ///
    /// SSOT 原則: CLI は hub に直接接続せず、daemon の `hub/discover` RPC を叩く。
    /// `CHRONISTA_HUB_ADDR` 未設定時は daemon 側が federation 無効エラーを返す。
    /// 見送り判定を Repo Host の帳簿に記録し、**反映後の滞留一覧**を受け取る
    /// （doc 44 §7.5）。
    ///
    /// 帳簿は db/machine にあり daemon が専有するので CLI からは直接書けない（§8.4）。
    /// 記録と読み出しを 1 往復にまとめてあるのは、`vp lane cleanup` が判定を表示する
    /// その場で「何回目 / 初回いつ」を添えるため（別 RPC にすると表示のたびに 2 往復になる）。
    pub async fn farewell_observe(
        &self,
        repo_path: &str,
        observations: &[crate::host::ledger::FarewellObservation],
    ) -> Result<Vec<crate::host::ledger::FarewellEntry>> {
        let resp = self
            .call(
                "host/farewell_observe",
                serde_json::json!({ "path": repo_path, "observations": observations }),
            )
            .await?;
        let pending = resp.get("pending").cloned().unwrap_or_default();
        serde_json::from_value(pending).context("host/farewell_observe レスポンスのパースに失敗")
    }

    /// 実際に見送った lane を帳簿に記録する（終端 event、doc 44 §7.5）。返り値は記録件数。
    pub async fn farewell_reclaimed(
        &self,
        repo_path: &str,
        lanes: &[crate::host::ledger::FarewellObservation],
    ) -> Result<usize> {
        let resp = self
            .call(
                "host/farewell_reclaimed",
                serde_json::json!({ "path": repo_path, "lanes": lanes }),
            )
            .await?;
        Ok(resp.get("recorded").and_then(|r| r.as_u64()).unwrap_or(0) as usize)
    }

    /// 帳簿の見送り記録を新しい順に読む（`vp lane history`）。`limit` 0 = 無制限。
    pub async fn farewell_log(
        &self,
        repo_path: &str,
        limit: usize,
    ) -> Result<Vec<crate::host::ledger::FarewellEntry>> {
        let resp = self
            .call(
                "host/farewell_log",
                serde_json::json!({ "path": repo_path, "limit": limit }),
            )
            .await?;
        let entries = resp.get("entries").cloned().unwrap_or_default();
        serde_json::from_value(entries).context("host/farewell_log レスポンスのパースに失敗")
    }

    pub async fn hub_discover(&self) -> Result<Vec<serde_json::Value>> {
        let resp = self.call("hub/discover", serde_json::json!({})).await?;
        // 新 daemon は `{ "nodes": [...] }` (channel 慣習 + vp-daemon.kdl の returns と一致)、
        // 旧 daemon は bare array を返す。binary 更新 ↔ daemon 再起動の skew を両対応で吸収。
        let nodes = match resp.get("nodes") {
            Some(w) => w.clone(),
            None => resp,
        };
        serde_json::from_value(nodes).context("hub/discover レスポンスのパースに失敗")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_daemon_quic_port() {
        // profile 準拠 (brew=32000 / dev=32100)。 SSOT と一致することを検証する
        // (32000 固定 assert だと VP_PROFILE=dev 環境の cargo test で偽陽性に落ちる)。
        assert_eq!(daemon_quic_port(), vp_paths::default_daemon_port());
    }

    #[test]
    fn test_addr_format() {
        // 接続アドレスのフォーマット確認
        let port: u16 = 32000;
        let addr = format!("[::1]:{}", port);
        assert_eq!(addr, "[::1]:32000");
    }

    #[tokio::test]
    #[ignore] // QUIC ハンドシェイクタイムアウトが長い（~60秒）ため CI ではスキップ
    async fn test_connect_fails_without_daemon() {
        // Daemon が起動していない場合、接続は失敗する
        let result = DaemonClient::connect(39999, 1).await;
        assert!(result.is_err());
    }
}
