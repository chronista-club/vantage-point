//! R-Peek Plugin Host（`vp-rpeek` v1）— 外部ツールが KDL マニフェストで名乗り出て、Unison `vp-rpeek`
//! チャネル上の宣言的 `PaneSnapshot` を R-Peek にネイティブ GPUI で描かせる汎用の受け口。
//!
//! 契約の正本は lnx の spec 04 / design 06（`PluginManifest` / `PaneSnapshot` / `DispatchAction` の型は
//! `lnx_client::rpeek` = `lnx-vp-plugin`）。VP 側の責務と配置は design 95 §5。
//!
//! - [`discovery`]: マニフェストの発見と重複解決（calculation + 薄い action）。
//! - [`model`]: アイコン / ショートカット / 開閉 / バックオフ / 合流などの純粋計算。
//! - [`render`]: `PaneNode` 10 種を creo-ui-gpui のプリミティブで描く。
//! - この file: VpShell が持つ状態、接続ワーカー（tokio）、操作の送信（action）。
//!
//! 接続は `Plugins` タブを表示している間だけ持つ（0 Idle CPU: 見えていなければ接続も再描画もしない）。
//! 表示中は `PaneChanged` を待つだけ（待機中は CPU を使わない）。畳む・外す・R-Peek を閉じると接続を畳み、
//! 次に表示したときに繋ぎ直す。切れたら [`model::reconnect_backoff`]
//! で再接続し、毎回 `connect_manifest` が `endpoint.json` を読み直すので lnx-server の再起動
//! （port / token の更新）に追従する。

pub(crate) mod discovery;
pub(crate) mod model;
pub(crate) mod render;

use std::collections::HashMap;
use std::sync::Arc;

use creo_ui_gpui::CreoInput;
use gpui::{AppContext, Context, Entity, ScrollHandle, Task, Window};
use lnx_client::RpeekClient;
use lnx_client::rpeek::{
    ActionValue, DispatchActionReply, DispatchActionRequest, NoticeTone, PaneChangedEvent,
    PaneNode, PaneSnapshot, PluginManifest,
};

use super::VpShell;
use super::rrail::RrailTab;
use discovery::{DiscoveryReport, ManifestCandidate};
use model::{ConnState, FoldState, LatestWins};

/// `Hello` で名乗る client id / 表示名（lnx-server 側で `"vp"` に統一される、design 06）。
pub(crate) const RPEEK_CLIENT_ID: &str = "vp";
pub(crate) const RPEEK_DISPLAY_NAME: &str = "Vantage Point";

/// 接続ワーカー → UI。
#[derive(Debug)]
enum WorkerEvent {
    Connecting {
        attempt: u32,
    },
    /// `generation` は接続ごとに 1 から増える（返答がどの接続のものかを見分ける）。
    Connected {
        generation: u64,
        pane: PaneSnapshot,
    },
    Changed(PaneChangedEvent),
    Waiting {
        attempt: u32,
        retry_in: std::time::Duration,
        error: String,
    },
    Reply {
        /// 送った接続の世代（未接続で返したものは 0）。
        generation: u64,
        request: DispatchActionRequest,
        result: Result<DispatchActionReply, String>,
    },
}

/// 1 plugin の接続と表示状態。drop するとワーカーも止まる（command channel が閉じる）。
pub(crate) struct PluginSession {
    pub(crate) manifest: PluginManifest,
    pub(crate) conn: ConnState,
    pub(crate) pane: Option<PaneSnapshot>,
    /// 直近の `DispatchActionReply` の notice / error（次の操作か再接続で消える）。
    pub(crate) feedback: Option<(NoticeTone, String)>,
    /// いまの接続の世代（`WorkerEvent::Connected`）。古い接続の返答の `pane` を採らない。
    generation: u64,
    sliders: LatestWins,
    cmd_tx: async_channel::Sender<DispatchActionRequest>,
    _ui_task: Task<()>,
}

/// VpShell が持つ Plugin Host の状態。
pub(crate) struct RpeekHostState {
    /// 発見済み（`plugin_id` 昇順・重複解決済み）。
    pub(crate) plugins: Vec<ManifestCandidate>,
    pub(crate) discovery_errors: Vec<(std::path::PathBuf, String)>,
    pub(crate) sessions: HashMap<String, PluginSession>,
    pub(crate) folds: FoldState,
    /// `PromptInput` の入力欄（key = (plugin_id, node id)）。
    pub(crate) inputs: HashMap<(String, String), Entity<CreoInput>>,
    pub(crate) scroll: ScrollHandle,
    /// ⇧⌘D で開いた plugin（本文の先頭に積む）。
    pub(crate) focused_plugin: Option<String>,
}

impl RpeekHostState {
    pub(crate) fn new(report: DiscoveryReport) -> Self {
        Self {
            plugins: report.plugins,
            discovery_errors: report.errors,
            sessions: HashMap::new(),
            folds: FoldState::default(),
            inputs: HashMap::new(),
            scroll: ScrollHandle::new(),
            focused_plugin: None,
        }
    }

    #[must_use]
    pub(crate) fn has_plugins(&self) -> bool {
        !self.plugins.is_empty()
    }

    /// ⇧⌘D を引き受ける plugin（`shortcut = cmd-shift-d`）。
    #[must_use]
    pub(crate) fn devices_shortcut_plugin(&self) -> Option<String> {
        model::devices_shortcut_plugin(self.plugins.iter().map(|c| {
            (
                c.manifest.plugin_id.as_str(),
                c.manifest.shortcut.as_deref(),
            )
        }))
    }

    /// R-Rail / 見出しのタイトルとアイコン。
    #[must_use]
    pub(crate) fn tab_presentation(&self) -> (String, creo_ui_gpui::CreoIconName) {
        model::tab_presentation(
            self.plugins
                .iter()
                .map(|c| (c.manifest.title.as_str(), c.manifest.icon.as_str())),
        )
    }

    /// レールの aria ラベルに出すキー。v1 で実際にキーへ割り当てるのは Devices のキー（macOS ⇧⌘D、
    /// 他 OS は Devices と同じ割り当て）だけなので、それを名乗る plugin があるときだけ返す。
    #[must_use]
    pub(crate) fn shortcut_hint(&self) -> Option<&'static str> {
        self.devices_shortcut_plugin().map(|_| {
            crate::ui::lrail::section_shortcut_hint(
                crate::ui::NavSection::Devices,
                cfg!(target_os = "macos"),
            )
        })
    }

    /// 1 件だけのときにレールへ重ねる `PaneBadge`（接続中のみ）。
    #[must_use]
    pub(crate) fn rail_badge(&self) -> Option<(Option<u32>, creo_ui_gpui::PresenceState)> {
        let [only] = self.plugins.as_slice() else {
            return None;
        };
        let session = self.sessions.get(&only.manifest.plugin_id)?;
        model::rail_badge(
            &session.conn,
            session.pane.as_ref().and_then(|p| p.badge.as_ref()),
        )
    }

    /// snapshot から消えた `PromptInput` の入力欄を捨てる（Entity を溜めない）。
    fn prune_inputs(&mut self, plugin_id: &str) {
        let live: std::collections::HashSet<String> = self
            .sessions
            .get(plugin_id)
            .and_then(|s| s.pane.as_ref())
            .map(|p| model::prompt_input_ids(&p.sections).into_iter().collect())
            .unwrap_or_default();
        self.inputs
            .retain(|(pid, nid), _| pid != plugin_id || live.contains(nid));
    }

    /// 見出しの 1 行表示。1 plugin なら badge（件数）と接続状態、複数なら接続数。
    #[must_use]
    pub(crate) fn summary(&self) -> String {
        if self.plugins.is_empty() {
            return "未検出".into();
        }
        if let [only] = self.plugins.as_slice() {
            let Some(session) = self.sessions.get(&only.manifest.plugin_id) else {
                return ConnState::Idle.summary();
            };
            let badge = session
                .pane
                .as_ref()
                .and_then(|p| p.badge.as_ref())
                .and_then(|b| b.count);
            return match (badge, &session.conn) {
                (Some(n), ConnState::Connected) => format!("{n} 件 · 接続中"),
                (_, conn) => conn.summary(),
            };
        }
        let connected = self
            .sessions
            .values()
            .filter(|s| s.conn == ConnState::Connected)
            .count();
        format!("{connected}/{} 接続", self.plugins.len())
    }
}

/// 接続ワーカー（tokio 上）。UI 側の受け口（`ui_tx`）か command（`cmd_rx`）が閉じたら終わる。
async fn run_worker(
    rt: tokio::runtime::Handle,
    manifest: PluginManifest,
    ui_tx: async_channel::Sender<WorkerEvent>,
    cmd_rx: async_channel::Receiver<DispatchActionRequest>,
) {
    let mut attempt: u32 = 0;
    let mut generation: u64 = 0;
    loop {
        if ui_tx
            .send(WorkerEvent::Connecting { attempt })
            .await
            .is_err()
        {
            return;
        }
        let error = match RpeekClient::connect_manifest(
            &manifest,
            RPEEK_CLIENT_ID,
            RPEEK_DISPLAY_NAME,
        )
        .await
        {
            Ok((client, pane)) => {
                attempt = 0;
                generation += 1;
                if ui_tx
                    .send(WorkerEvent::Connected { generation, pane })
                    .await
                    .is_err()
                {
                    let _ = client.close().await;
                    return;
                }
                let client = Arc::new(client);
                let reason = loop {
                    tokio::select! {
                        // event は Unison の受信キュー（mpsc）から読むのでキャンセルしても取りこぼさない
                        ev = client.recv_event() => match ev {
                            Ok(ev) => {
                                if ui_tx.send(WorkerEvent::Changed(ev)).await.is_err() {
                                    let _ = client.close().await;
                                    return;
                                }
                            }
                            Err(err) => break format!("{err:#}"),
                        },
                        cmd = cmd_rx.recv() => match cmd {
                            Ok(request) => {
                                // 返答待ちで PaneChanged の受信を止めない
                                let client = client.clone();
                                let ui_tx = ui_tx.clone();
                                rt.spawn(async move {
                                    let result = client
                                        .dispatch_action(&request)
                                        .await
                                        .map_err(|e| format!("{e:#}"));
                                    let _ = ui_tx
                                        .send(WorkerEvent::Reply { generation, request, result })
                                        .await;
                                });
                            }
                            Err(_) => {
                                let _ = client.close().await;
                                return;
                            }
                        },
                    }
                };
                let _ = client.close().await;
                reason
            }
            Err(err) => format!("{err:#}"),
        };
        let retry_in = model::reconnect_backoff(attempt);
        tracing::debug!(plugin = %manifest.plugin_id, attempt, ?retry_in, %error, "vp-rpeek: 再接続待ち");
        if ui_tx
            .send(WorkerEvent::Waiting {
                attempt,
                retry_in,
                error,
            })
            .await
            .is_err()
        {
            return;
        }
        attempt = attempt.saturating_add(1);
        // 待機中に来た操作は「未接続」で返す（UI のスライダー合流を詰まらせない）
        let deadline = tokio::time::Instant::now() + retry_in;
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => break,
                cmd = cmd_rx.recv() => match cmd {
                    Ok(request) => {
                        let _ = ui_tx
                            .send(WorkerEvent::Reply {
                                generation: 0,
                                request,
                                result: Err("未接続のため送れませんでした".into()),
                            })
                            .await;
                    }
                    Err(_) => return,
                },
            }
        }
    }
}

impl VpShell {
    /// マニフェストを読み直し、消えた / 変わった plugin の接続を畳む（action）。
    pub(crate) fn rediscover_rpeek_plugins(&mut self, cx: &mut Context<Self>) {
        let report = discovery::scan_default();
        for (path, err) in &report.errors {
            tracing::warn!(path = %path.display(), %err, "vp-rpeek: マニフェストを読めません");
        }
        let host = &mut self.rpeek_host;
        host.sessions.retain(|id, session| {
            report
                .plugins
                .iter()
                .any(|c| &c.manifest.plugin_id == id && c.manifest == session.manifest)
        });
        host.inputs
            .retain(|(id, _), _| report.plugins.iter().any(|c| &c.manifest.plugin_id == id));
        host.plugins = report.plugins;
        host.discovery_errors = report.errors;
        // 何も無くなったらレールのボタンも消えるので、スタックからも外す。閉じている間は開かずに外す
        // （`remove_rrail_tool` は外した結果スタックが空なら閉じる＝開く途中の ⌘] を打ち消してしまう）
        if !self.rpeek_host.has_plugins() && self.rrail_ui.in_stack(RrailTab::Plugins) {
            if self.rrail_ui.open {
                self.remove_rrail_tool(RrailTab::Plugins, cx);
            } else {
                self.rrail_ui.hide_while_closed(RrailTab::Plugins);
            }
        }
        cx.notify();
    }

    /// 発見済みの全 plugin について接続ワーカーを起こす（起動済みはそのまま）。
    pub(crate) fn ensure_rpeek_sessions(&mut self, cx: &mut Context<Self>) {
        let rt = self.runtime.rt_handle.clone();
        let missing: Vec<PluginManifest> = self
            .rpeek_host
            .plugins
            .iter()
            .filter(|c| !self.rpeek_host.sessions.contains_key(&c.manifest.plugin_id))
            .map(|c| c.manifest.clone())
            .collect();
        for manifest in missing {
            let plugin_id = manifest.plugin_id.clone();
            let (ui_tx, ui_rx) = async_channel::unbounded::<WorkerEvent>();
            let (cmd_tx, cmd_rx) = async_channel::unbounded::<DispatchActionRequest>();
            rt.spawn(run_worker(rt.clone(), manifest.clone(), ui_tx, cmd_rx));
            let id_for_task = plugin_id.clone();
            let ui_task = cx.spawn(async move |this, cx| {
                while let Ok(ev) = ui_rx.recv().await {
                    let alive = this
                        .update(cx, |shell, cx| {
                            shell.on_rpeek_worker_event(&id_for_task, ev, cx)
                        })
                        .is_ok();
                    if !alive {
                        break;
                    }
                }
            });
            self.rpeek_host.sessions.insert(
                plugin_id,
                PluginSession {
                    manifest,
                    conn: ConnState::Idle,
                    pane: None,
                    feedback: None,
                    generation: 0,
                    sliders: LatestWins::default(),
                    cmd_tx,
                    _ui_task: ui_task,
                },
            );
        }
    }

    fn on_rpeek_worker_event(&mut self, plugin_id: &str, ev: WorkerEvent, cx: &mut Context<Self>) {
        let Some(session) = self.rpeek_host.sessions.get_mut(plugin_id) else {
            return;
        };
        let mut follow_up: Option<DispatchActionRequest> = None;
        match ev {
            WorkerEvent::Connecting { attempt } => session.conn = ConnState::Connecting { attempt },
            WorkerEvent::Connected { generation, pane } => {
                // 新しい接続では revision が 1 から振り直されるので、無条件で差し替える
                session.conn = ConnState::Connected;
                session.generation = generation;
                session.pane = Some(pane);
                session.feedback = None;
                session.sliders.reset();
            }
            WorkerEvent::Changed(ev) => {
                if model::accept_revision(
                    session.pane.as_ref().map(|p| p.revision),
                    ev.pane.revision,
                ) {
                    session.pane = Some(ev.pane);
                }
            }
            WorkerEvent::Waiting {
                attempt,
                retry_in,
                error,
            } => {
                session.conn = ConnState::Waiting {
                    attempt,
                    retry_in,
                    error,
                };
                session.pane = None;
                session.sliders.reset();
            }
            WorkerEvent::Reply {
                generation,
                request,
                result,
            } => {
                // 再接続をまたいで遅れて届いた古い接続の返答は丸ごと捨てる（pane・feedback・スライダーの
                // 送信中フラグを新しい接続へ持ち込まない）。0 は未接続のまま返したもの。
                if generation != 0 && generation != session.generation {
                    return;
                }
                if matches!(request.value, ActionValue::Number(_))
                    && let Some(next) = session.sliders.finish(&request.action_id)
                {
                    follow_up = Some(DispatchActionRequest {
                        action_id: request.action_id.clone(),
                        value: ActionValue::Number(next),
                    });
                }
                match result {
                    Ok(reply) => {
                        session.feedback = reply
                            .error
                            .map(|e| (NoticeTone::Error, e))
                            .or_else(|| reply.notice.map(|n| (NoticeTone::Info, n)));
                        if session.conn == ConnState::Connected
                            && generation == session.generation
                            && model::accept_revision(
                                session.pane.as_ref().map(|p| p.revision),
                                reply.pane.revision,
                            )
                        {
                            session.pane = Some(reply.pane);
                        }
                    }
                    Err(err) => session.feedback = Some((NoticeTone::Error, err)),
                }
            }
        }
        if let Some(req) = follow_up {
            let _ = session.cmd_tx.try_send(req);
        }
        self.rpeek_host.prune_inputs(plugin_id);
        cx.notify();
    }

    /// 操作を送る。数値（スライダー）は同じ action の送信中なら最新値だけ保留する。
    pub(crate) fn dispatch_rpeek_action(
        &mut self,
        plugin_id: &str,
        action_id: &str,
        value: ActionValue,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.rpeek_host.sessions.get_mut(plugin_id) else {
            return;
        };
        if action_id.is_empty() {
            return;
        }
        let value = match value {
            ActionValue::Number(v) => match session.sliders.begin(action_id, v) {
                Some(v) => ActionValue::Number(v),
                None => return,
            },
            other => other,
        };
        session.feedback = None;
        let _ = session.cmd_tx.try_send(DispatchActionRequest {
            action_id: action_id.to_string(),
            value,
        });
        cx.notify();
    }

    /// 描画が受けた操作を、`model::resolve_action` で `(action_id, value)` にして送る。
    pub(crate) fn dispatch_rpeek_input(
        &mut self,
        plugin_id: &str,
        node: &PaneNode,
        input: model::NodeInput,
        cx: &mut Context<Self>,
    ) {
        if let Some((action_id, value)) = model::resolve_action(node, input) {
            self.dispatch_rpeek_action(plugin_id, &action_id, value, cx);
        }
    }

    /// `PromptInput` の Enter / 送信ボタン。いまの snapshot の node（`enabled` / `action_id`）で解決し、
    /// 送れたら欄を空にする（空文字・無効な欄は送らない）。
    pub(crate) fn submit_rpeek_prompt(
        &mut self,
        plugin_id: &str,
        node_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = (plugin_id.to_string(), node_id.to_string());
        let Some(input) = self.rpeek_host.inputs.get(&key).cloned() else {
            return;
        };
        let Some(node) = self
            .rpeek_host
            .sessions
            .get(plugin_id)
            .and_then(|s| s.pane.as_ref())
            .and_then(|p| {
                p.find_node(|n| {
                    matches!(n, PaneNode::PromptInput { id, .. } if id == node_id)
                        .then(|| n.clone())
                })
            })
        else {
            return;
        };
        let text = input.read(cx).text().to_string();
        let Some((action_id, value)) = model::resolve_action(&node, model::NodeInput::Text(text))
        else {
            return;
        };
        input.update(cx, |input, cx| input.set_text("", window, cx));
        self.dispatch_rpeek_action(plugin_id, &action_id, value, cx);
    }

    /// 入力欄を（無ければ作って）返す。Enter は `CreoInput` の on_submit（IME 変換中は発火しない）。
    pub(crate) fn ensure_rpeek_input(
        &mut self,
        plugin_id: &str,
        node_id: &str,
        placeholder: &str,
        cx: &mut Context<Self>,
    ) -> Entity<CreoInput> {
        let key = (plugin_id.to_string(), node_id.to_string());
        if let Some(existing) = self.rpeek_host.inputs.get(&key) {
            return existing.clone();
        }
        let weak = cx.weak_entity();
        let (pid, nid) = (plugin_id.to_string(), node_id.to_string());
        let placeholder = placeholder.to_string();
        let entity = cx.new(move |cx| {
            CreoInput::new(placeholder, cx).on_submit(move |_text, window, cx| {
                // on_submit は CreoInput の lease 中に走るので、読み直しは defer の後で行う。
                let (weak, pid, nid) = (weak.clone(), pid.clone(), nid.clone());
                window.defer(cx, move |window, cx| {
                    let _ = weak.update(cx, |shell, cx| {
                        shell.submit_rpeek_prompt(&pid, &nid, window, cx);
                    });
                });
            })
        });
        cx.observe(&entity, |_shell, _input, cx| cx.notify())
            .detach();
        self.rpeek_host.inputs.insert(key, entity.clone());
        entity
    }

    /// `PaneSection` / `HostSlot` の見出しの開閉。
    pub(crate) fn toggle_rpeek_fold(
        &mut self,
        key: model::FoldKey,
        collapsible: bool,
        default_collapsed: bool,
        cx: &mut Context<Self>,
    ) {
        self.rpeek_host
            .folds
            .toggle(key, collapsible, default_collapsed);
        cx.notify();
    }

    /// `Plugins` が見えていなければ（畳んだ・外した・R-Peek を閉じた）接続を畳む。
    /// session を drop すると command channel が閉じ、ワーカーは QUIC を閉じて止まる。
    /// 次に表示したときに `ensure_rpeek_sessions` が繋ぎ直す（初回 snapshot は Hello が返す）。
    pub(crate) fn sync_rpeek_visibility(&mut self) {
        if !self.rrail_ui.expanded(RrailTab::Plugins) {
            self.rpeek_host.sessions.clear();
        }
    }

    /// `Plugins` タブが表示された（R-Peek を開いた / タブを選んだ）。発見し直して接続を起こす。
    pub(crate) fn on_plugins_tab_shown(&mut self, cx: &mut Context<Self>) {
        self.rediscover_rpeek_plugins(cx);
        self.ensure_rpeek_sessions(cx);
        let wants_midi = self.rpeek_host.plugins.iter().any(|c| {
            c.manifest
                .host_slots
                .iter()
                .any(|s| s == lnx_client::rpeek::HOST_SLOT_MIDI_NAVIGATION)
        });
        if wants_midi && !self.devices_panel.pending_request {
            // HostSlot `vp.midi_navigation` が Devices と同じ LNX snapshot を読むので取り直す
            self.refresh_midi_devices(cx);
        }
    }

    /// ⇧⌘D。`shortcut = cmd-shift-d` を名乗る plugin があれば R-Peek の Plugins を開いて `true`。
    /// 無ければ `false`（呼び出し側が従来どおり L-Rail Devices を開く）。
    pub(crate) fn open_devices_shortcut_plugin(&mut self, cx: &mut Context<Self>) -> bool {
        self.rediscover_rpeek_plugins(cx);
        let Some(plugin_id) = self.rpeek_host.devices_shortcut_plugin() else {
            return false;
        };
        // 複数 plugin のときは選ばれた plugin を本文の先頭に積み、先頭へスクロールする
        self.rpeek_host.focused_plugin = Some(plugin_id);
        self.rpeek_host
            .scroll
            .set_offset(gpui::point(gpui::px(0.), gpui::px(0.)));
        self.reveal_tool(RrailTab::Plugins, cx);
        true
    }
}
