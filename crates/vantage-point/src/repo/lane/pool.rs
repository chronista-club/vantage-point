use std::collections::HashMap;

use super::address::LaneAddress;
use super::info::{LaneInfo, LaneState};
use crate::conversation::engine_profile::seed_for_new_session;
use crate::conversation::{ChatEngineSlot, ChatHost, EngineKind};
use crate::lane::session_registry::{self, SessionKey, SessionMode};

#[derive(Debug, thiserror::Error)]
#[error("{error}")]
struct ChatEngineSpawnError {
    session: SessionKey,
    #[source]
    error: anyhow::Error,
}

/// 0 = 未初期化（最初の読み取りで settings.kdl から入れる）。
#[cfg(not(test))]
static IDLE_TEARDOWN_AFTER_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// 値を変える test が並列の test の判定を動かさないよう、test では thread ごとに持つ（`SettingsFile` の test 用と同じ）。
#[cfg(test)]
thread_local! {
    static IDLE_TEARDOWN_AFTER_MS: &'static std::sync::atomic::AtomicU64 =
        Box::leak(Box::new(std::sync::atomic::AtomicU64::new(0)));
}

fn idle_teardown_cell() -> &'static std::sync::atomic::AtomicU64 {
    #[cfg(not(test))]
    return &IDLE_TEARDOWN_AFTER_MS;
    #[cfg(test)]
    return IDLE_TEARDOWN_AFTER_MS.with(|cell| *cell);
}

fn idle_minutes_to_ms(minutes: u64) -> u64 {
    minutes.max(1).saturating_mul(60_000)
}

fn idle_teardown_after_ms() -> u64 {
    load_or_init_idle_ms(idle_teardown_cell(), || {
        crate::settings_file::SettingsFile::load().idle_timeout_minutes_effective()
    })
}

/// 読み込み中に [`set_idle_teardown_after_minutes`] が入れた値を、古い file の値で上書きしない。
fn load_or_init_idle_ms(
    cell: &std::sync::atomic::AtomicU64,
    load_minutes: impl FnOnce() -> u64,
) -> u64 {
    use std::sync::atomic::Ordering;
    match cell.load(Ordering::Relaxed) {
        0 => {
            let loaded = idle_minutes_to_ms(load_minutes());
            match cell.compare_exchange(0, loaded, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => loaded,
                Err(newer) => newer,
            }
        }
        ms => ms,
    }
}

/// 設定の保存に合わせて呼ぶ。次の判定から効く（daemon の再起動は要らない）。
pub fn set_idle_teardown_after_minutes(minutes: u64) {
    idle_teardown_cell().store(
        idle_minutes_to_ms(minutes),
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// settings.kdl を読み直さず必ず [`idle_teardown_after_ms`] から導く（GUI 表示と teardown 判定の値をずらさない）。
pub fn idle_teardown_after_minutes() -> u64 {
    idle_teardown_after_ms() / 60_000
}

#[derive(Default)]
pub struct LanePool {
    #[cfg(test)]
    pub(crate) claude_cli_for_test: Option<String>,
    conversation_progress: std::sync::Arc<crate::conversation::progress::ConversationProgressStore>,
    lanes: HashMap<LaneAddress, LaneInfo>,
    /// `Mutex` で包むのは PtySlot が Sync でないため（pool は `Arc<RwLock<_>>` で thread 間共有される）。
    pty_slots: HashMap<
        LaneAddress,
        HashMap<SessionKey, std::sync::Mutex<crate::daemon::pty_slot::PtySlot>>,
    >,
    /// resize は slot 登録より先に届きうるので intent として預かり、`insert_pty_slot` が登録直後に適用する。
    /// ⚠️ guard を握ったまま `resize_lane` を呼ぶと自己 deadlock する。値を copy してから guard を落とすこと。
    desired_size: std::sync::Mutex<DesiredSizes>,
    /// ⚠️ `pty_slots` の双子。key も lifecycle も必ず一致させる（片方だけ動かすと端末出力が無音で壊れる）。
    term_attaches:
        HashMap<LaneAddress, HashMap<SessionKey, crate::terminal::term_attach::TermAttach>>,
    /// 2-phase nudge は sleep 中 PtySlot lock を手放すので、lane 単位で直列化しないと並行 nudge の text が混ざる。
    nudge_locks: std::sync::Mutex<HashMap<LaneAddress, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    /// 同一 session の slot と chat engine は排他（`pty_slots[addr][key]` xor `chat_engines[addr][key]`）。
    chat_engines: HashMap<LaneAddress, HashMap<SessionKey, ChatEngineSlot>>,
    codex_question_sessions: std::sync::Mutex<
        HashMap<(LaneAddress, SessionKey), crate::conversation::CodexQuestionSession>,
    >,
    /// セッションタイトル自動更新完了時などに `SystemEvent::LanesProjectionChanged` を送る通知口。
    projection_notify: Option<crate::repo::session_title_watcher::TitleUpdateNotifier>,
    /// ローカル Claude CLI の `initialize` から得た repo 共通の model / effort catalog キャッシュ
    /// （当該 lane の稼働中 host を優先しつつ、休眠後や未起動 lane でも選択肢を維持する）。
    claude_catalog: std::sync::Arc<
        std::sync::Mutex<Option<crate::conversation::claude_settings::ClaudeCatalog>>,
    >,
    /// 各 chat engine session に紐づく裏タイトル監視ハンドル（`submit_identified_chat` から user 発話も渡す）。
    title_watchers: HashMap<
        (LaneAddress, SessionKey),
        std::sync::Arc<crate::repo::session_title_watcher::SessionTitleHandle>,
    >,
}

#[derive(Debug, Clone)]
pub struct ResolvedSession {
    pub key: SessionKey,
    pub agent: String,
    pub focused: bool,
    pub conversation: Option<String>,
    /// chat 経路の gate は root の mode ではなく当該 session の mode で判定する（root で見ると非 root の chat を弾く）。
    pub mode: SessionMode,
    pub settings: Option<crate::conversation::EngineSettings>,
    pub permission_mode: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ChatSessionInfo {
    pub key: SessionKey,
    pub agent: String,
    pub engine_session_id: Option<String>,
    pub live: bool,
    pub focused: bool,
    pub root: bool,
    pub mode: SessionMode,
    pub chat_capable: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SlotInfo {
    pub session: SessionKey,
    pub pid: u32,
    pub alive: bool,
    pub root: bool,
    pub attached: bool,
}

impl std::fmt::Debug for LanePool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let slots: Vec<(&LaneAddress, Vec<&SessionKey>)> = self
            .pty_slots
            .iter()
            .map(|(addr, sessions)| (addr, sessions.keys().collect()))
            .collect();
        f.debug_struct("LanePool")
            .field("lanes", &self.lanes)
            .field("pty_slots", &slots)
            .finish()
    }
}

type DesiredSizes = HashMap<LaneAddress, HashMap<SessionKey, (u16, u16)>>;

impl LanePool {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with_conversation_progress(
        mut self,
        progress: std::sync::Arc<crate::conversation::progress::ConversationProgressStore>,
    ) -> Self {
        self.conversation_progress = progress;
        self
    }

    pub(crate) fn with_projection_notify(
        mut self,
        notify: crate::repo::session_title_watcher::TitleUpdateNotifier,
    ) -> Self {
        self.projection_notify = Some(notify);
        self
    }

    pub fn with_root(repo_id: impl Into<String>, cwd: impl Into<String>) -> Self {
        Self::with_root_agent(repo_id, cwd, &crate::settings_file::default_lane_agent())
    }

    /// `default_agent` は root session が未永続（新規 repo / world）の時だけ使う。
    /// 永続済みなら、ユーザーが選んだ root の agent をそのまま尊重する。
    pub(crate) fn with_root_agent(
        repo_id: impl Into<String>,
        cwd: impl Into<String>,
        default_agent: &str,
    ) -> Self {
        let repo_id = repo_id.into();
        let cwd = cwd.into();
        let mut pool = Self::new();
        let addr = LaneAddress::root(&repo_id);

        let label = addr.name.as_str();
        let agent_name = if session_registry::exists(&repo_id, label) {
            session_registry::root_snapshot(&repo_id, label)
                .map(|root| root.agent)
                .unwrap_or_else(|| default_agent.to_string())
        } else {
            let mode = session_registry::default_mode_for_agent(default_agent);
            if let Err(e) = session_registry::set_root_mode(&repo_id, label, default_agent, mode) {
                tracing::warn!(
                    "main 既定レンズの永続失敗（Tui 相当で継続）: repo={repo_id} err={e}"
                );
            }
            default_agent.to_string()
        };
        let info = LaneInfo {
            id: crate::lane::lane_id::load_or_create(&repo_id, label),
            address: addr.clone(),
            state: LaneState::Running,
            agent: agent_name,
            created_at: chrono::Utc::now().to_rfc3339(),
            pid: None,
            cwd,
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        };
        pool.lanes.insert(addr.clone(), info);
        pool
    }

    pub fn list(&self) -> Vec<LaneInfo> {
        let mut v: Vec<LaneInfo> = self.lanes.values().cloned().collect();
        v.sort_by(|a, b| {
            use std::cmp::Ordering;
            match (a.address.is_root(), b.address.is_root()) {
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
                _ => a
                    .created_at
                    .cmp(&b.created_at)
                    .then_with(|| a.address.name.cmp(&b.address.name)),
            }
        });
        v
    }

    pub fn get(&self, addr: &LaneAddress) -> Option<&LaneInfo> {
        self.lanes.get(addr)
    }

    pub fn insert(&mut self, info: LaneInfo) {
        self.lanes.insert(info.address.clone(), info);
    }

    /// ⚠️ `None` の既定は root（chat 系の `None` = focused とは意図的に違う）。
    fn slot_session(addr: &LaneAddress, session: Option<SessionKey>) -> SessionKey {
        session.unwrap_or_else(|| {
            session_registry::root(&addr.repo, crate::repo::agent_spawner::lane_label(addr))
        })
    }

    #[cfg(test)]
    pub fn root_session_key(addr: &LaneAddress) -> SessionKey {
        Self::slot_session(addr, None)
    }

    pub fn insert_pty_slot(
        &mut self,
        addr: LaneAddress,
        session: Option<SessionKey>,
        slot: crate::daemon::pty_slot::PtySlot,
        term_rx: tokio::sync::broadcast::Receiver<Vec<u8>>,
    ) {
        let key = Self::slot_session(&addr, session);
        self.pty_slots
            .entry(addr.clone())
            .or_default()
            .insert(key, std::sync::Mutex::new(slot));
        // grid dims は PtySlot の初期 winsize (120x48) と一致させる。ずれると未 attach lane の capture が再 wrap で崩れる。
        let term_attach = crate::terminal::term_attach::TermAttach::spawn(term_rx, 120, 48);
        // ⚠️ pty_slots の双子。同じ key で必ず対に insert する。
        self.term_attaches
            .entry(addr.clone())
            .or_default()
            .insert(key, term_attach);
        // ⚠️ guard を握ったまま resize_lane を呼ぶと self-deadlock（同じ Mutex を取る）。
        let pending = self
            .desired_size
            .lock()
            .ok()
            .and_then(|d| d.get(&addr).and_then(|m| m.get(&key)).copied());
        if let Some((cols, rows)) = pending {
            if let Err(e) = self.resize_lane(&addr, session, cols, rows) {
                tracing::warn!("保留 resize の適用に失敗: {addr} session={key}: {e}");
            } else {
                tracing::debug!("保留 resize を適用: {addr} session={key} {cols}x{rows}");
            }
        }
    }

    pub fn chat_engine_sessions(&self, addr: &LaneAddress) -> Vec<SessionKey> {
        let mut keys: Vec<SessionKey> = self
            .chat_engines
            .get(addr)
            .map(|m| m.keys().copied().collect())
            .unwrap_or_default();
        keys.sort_unstable();
        keys
    }

    pub fn chat_engine_pid(&self, addr: &LaneAddress, key: SessionKey) -> Option<u32> {
        self.chat_engines.get(addr)?.get(&key)?.host.pid()
    }

    pub fn clear_lane_pid_if(&mut self, addr: &LaneAddress, pids: &[u32]) {
        if let Some(info) = self.lanes.get_mut(addr)
            && info.pid.is_some_and(|pid| pids.contains(&pid))
        {
            info.pid = None;
        }
    }

    pub fn drop_slot_public(&mut self, addr: &LaneAddress, key: SessionKey) -> bool {
        self.drop_slot(addr, key)
    }

    pub fn refresh_lane_representation(&mut self, addr: &LaneAddress) {
        let root_mode = self.root_mode(addr);
        let root_key = Self::slot_session(addr, None);
        let root_pid = self
            .pty_slots
            .get(addr)
            .and_then(|m| m.get(&root_key))
            .and_then(|slot| slot.lock().ok().map(|s| s.pid()));
        let (state, pid) = crate::repo::lane::reconcile::lane_state_of(root_mode, root_pid);
        if let Some(info) = self.lanes.get_mut(addr) {
            info.state = state;
            info.pid = pid;
        }
    }

    fn drop_slot(&mut self, addr: &LaneAddress, key: SessionKey) -> bool {
        // 順序: term_attaches → pty_slots（broadcast::Sender は pty_slots が保持するので attach を先に畳む）。
        if let Some(attaches) = self.term_attaches.get_mut(addr) {
            attaches.remove(&key);
            if attaches.is_empty() {
                self.term_attaches.remove(addr);
            }
        }
        let Some(slots) = self.pty_slots.get_mut(addr) else {
            return false;
        };
        let dropped = slots.remove(&key).is_some();
        if slots.is_empty() {
            self.pty_slots.remove(addr);
        }
        if let Ok(mut desired) = self.desired_size.lock()
            && let Some(m) = desired.get_mut(addr)
        {
            m.remove(&key);
            if m.is_empty() {
                desired.remove(addr);
            }
        }
        dropped
    }

    pub fn remove(&mut self, addr: &LaneAddress) -> Option<LaneInfo> {
        // 順序: term_attaches → pty_slots → lanes（broadcast::Sender は pty_slots が保持）。
        self.term_attaches.remove(addr);
        self.pty_slots.remove(addr);
        if let Ok(mut desired) = self.desired_size.lock() {
            desired.remove(addr);
        }
        self.chat_engines.remove(addr);
        self.title_watchers.retain(|(lane, _), watcher| {
            if lane == addr {
                watcher.cancel();
                false
            } else {
                true
            }
        });
        self.conversation_progress.remove_lane(&addr.canonical());
        self.codex_question_sessions
            .lock()
            .expect("question sessions lock")
            .retain(|(lane, _), _| lane != addr);
        self.lanes.remove(addr)
    }

    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.lanes.len()
    }

    /// 非 root slot の死はその slot を畳むだけ。lane を Dead にするのは root slot の死だけ。
    pub fn detect_and_mark_dead(&mut self) -> usize {
        let mut dead_slots: Vec<(LaneAddress, SessionKey)> = Vec::new();
        for (addr, slots) in &self.pty_slots {
            for (key, slot_mutex) in slots {
                if let Ok(mut slot) = slot_mutex.lock()
                    && !slot.is_alive()
                {
                    dead_slots.push((addr.clone(), *key));
                }
            }
        }

        let mut transitioned = 0;
        for (addr, key) in dead_slots {
            let is_root = key == Self::slot_session(&addr, None);
            if is_root
                && let Some(info) = self.lanes.get_mut(&addr)
                && info.state != LaneState::Dead
            {
                tracing::warn!(
                    "Lane lifecycle: dead detected addr={} session={} prev_state={:?} pid={:?}",
                    addr,
                    key,
                    info.state,
                    info.pid
                );
                info.state = LaneState::Dead;
                transitioned += 1;
            }
            if !is_root {
                tracing::info!(
                    "slot lifecycle: 非 root slot が終了 addr={addr} session={key}（lane は Running のまま）"
                );
            }
            self.drop_slot(&addr, key);
        }
        transitioned
    }

    /// ⚠️ registry file を消して既定に倒さない。不在の file は `load` では Tui、`with_root` では既定レンズと観測者で型が変わる。
    fn clear_fresh_lane_state(
        addr: &LaneAddress,
        default_agent: &str,
        root_mode: SessionMode,
    ) -> anyhow::Result<()> {
        let lane_label = crate::repo::agent_spawner::lane_label(addr).to_string();
        let reg = session_registry::load(&addr.repo, &lane_label, default_agent);
        for s in &reg.sessions {
            let label = session_registry::session_label(&lane_label, s.key);
            crate::conversation::replay_log::clear(&addr.repo, &label).map_err(|e| {
                anyhow::anyhow!(
                    "fresh restart: replay log の破棄に失敗（addr={addr}, session={}）: {e}",
                    s.key
                )
            })?;
            crate::conversation::vpcode_transcript::clear(&addr.repo, &label).map_err(|e| {
                anyhow::anyhow!(
                    "fresh restart: vpcode transcript の破棄に失敗（addr={addr}, session={}）: {e}",
                    s.key
                )
            })?;
        }
        session_registry::reset_to_single(
            &addr.repo,
            &lane_label,
            default_agent,
            root_mode,
            seed_for_new_session(default_agent, None),
        )
        .map_err(|e| {
            anyhow::anyhow!("fresh restart: session registry の初期化に失敗（addr={addr}）: {e}")
        })?;
        Ok(())
    }

    pub fn drop_root_entities(&mut self, addr: &LaneAddress) {
        let root_key = Self::slot_session(addr, None);
        self.drop_slot(addr, root_key);
        self.drop_chat_engine_by_key(addr, root_key);
        tracing::info!("lane restart: root の実体を破棄（reconcile が立て直す）: addr={addr}");
    }

    pub fn reset_lane(&mut self, addr: &LaneAddress) -> anyhow::Result<()> {
        let info = self
            .lanes
            .get(addr)
            .ok_or_else(|| anyhow::anyhow!("Lane not found: {}", addr))?;
        let agent = info.agent.clone();
        // 破棄より前に読む（破棄後は registry が消えて既定 Tui に化ける）。
        let root_mode = self.root_mode(addr);
        let lane_label = crate::repo::agent_spawner::lane_label(addr).to_string();

        // 順序: intent（registry）を既定形へ → 全実体の破棄 → PTY replay の破棄。
        // intent が書けなければ何も壊さず返す（実体だけ殺すと resume の矢印が残る）。
        // 書き戻す mode は Reset 直前の root の mode（tui の pane を chat に化けさせない）。
        Self::clear_fresh_lane_state(addr, &agent, root_mode)?;
        self.term_attaches.remove(addr);
        self.pty_slots.remove(addr);
        if let Ok(mut desired) = self.desired_size.lock() {
            desired.remove(addr);
        }
        self.chat_engines.remove(addr);
        self.title_watchers.retain(|(lane, _), watcher| {
            if lane == addr {
                watcher.cancel();
                false
            } else {
                true
            }
        });
        self.conversation_progress.remove_lane(&addr.canonical());
        self.codex_question_sessions
            .lock()
            .expect("question sessions lock")
            .retain(|(lane, _), _| lane != addr);
        // PTY replay の破棄は必ず実体の破棄の後（`PtySlot::drop` の最終 flush が書き戻すため）。best-effort。
        if let Err(e) = crate::daemon::pty_slot::clear_replay_in(
            &crate::config::vp_state_dir(),
            &addr.repo,
            &lane_label,
        ) {
            tracing::warn!(
                "Reset: term replay の破棄に失敗（ghost replay の恐れ）: addr={addr}: {e}"
            );
        }
        tracing::info!(
            "lane reset: 素に戻した（mode={} を維持）: addr={addr}",
            root_mode.as_str()
        );
        Ok(())
    }

    pub fn capture_lane(&self, addr: &LaneAddress, session: Option<SessionKey>) -> Option<String> {
        let key = Self::slot_session(addr, session);
        self.term_attaches
            .get(addr)
            .and_then(|m| m.get(&key))
            .map(|t| t.grid_text())
    }

    pub fn slot_sessions(&self, addr: &LaneAddress) -> Vec<SessionKey> {
        let mut keys: Vec<SessionKey> = self
            .pty_slots
            .get(addr)
            .map(|m| m.keys().copied().collect())
            .unwrap_or_default();
        keys.sort_unstable();
        keys
    }

    /// attach と同一 read guard 内で呼ぶこと（列挙と subscribe の間の slot 差替を防ぐのは呼び手の guard）。
    pub fn slot_pids(&self, addr: &LaneAddress) -> Vec<(SessionKey, u32)> {
        let Some(slots) = self.pty_slots.get(addr) else {
            return Vec::new();
        };
        let mut out: Vec<(SessionKey, u32)> = slots
            .iter()
            .map(|(key, slot_mutex)| {
                let pid = slot_mutex.lock().map(|s| s.pid()).unwrap_or(0);
                (*key, pid)
            })
            .collect();
        out.sort_unstable_by_key(|(k, _)| *k);
        out
    }

    pub fn slot_inventory(&self, addr: &LaneAddress) -> Vec<SlotInfo> {
        let root = Self::slot_session(addr, None);
        let Some(slots) = self.pty_slots.get(addr) else {
            return Vec::new();
        };
        let mut out: Vec<SlotInfo> = slots
            .iter()
            .map(|(key, slot_mutex)| {
                let (pid, alive) = match slot_mutex.lock() {
                    Ok(mut slot) => (slot.pid(), slot.is_alive()),
                    Err(_) => (0, false),
                };
                SlotInfo {
                    session: *key,
                    pid,
                    alive,
                    root: *key == root,
                    attached: self
                        .term_attaches
                        .get(addr)
                        .is_some_and(|m| m.contains_key(key)),
                }
            })
            .collect();
        out.sort_by_key(|s| s.session);
        out
    }

    pub fn acp_configs(
        &self,
        addr: &LaneAddress,
    ) -> HashMap<SessionKey, crate::conversation::acp_config::AcpConfigView> {
        self.chat_engines
            .get(addr)
            .into_iter()
            .flatten()
            .filter_map(|(key, slot)| {
                let view = slot.host.acp_config()?;
                if let ChatHost::Grok(h)
                | ChatHost::OpenCode(h)
                | ChatHost::Agy(h)
                | ChatHost::Muse(h)
                | ChatHost::Bokka(h) = &slot.host
                {
                    crate::conversation::engine_profile::observe_acp(
                        h.engine_name(),
                        &view.options,
                    );
                }
                Some((*key, view))
            })
            .collect()
    }

    pub fn claude_catalog(
        &self,
        addr: &LaneAddress,
    ) -> Option<crate::conversation::claude_settings::ClaudeCatalog> {
        if let Some(live) =
            self.chat_engines
                .get(addr)
                .into_iter()
                .flatten()
                .find_map(|(_, slot)| match &slot.host {
                    ChatHost::Claude(h) if !h.is_finished() => h.catalog(),
                    _ => None,
                })
        {
            let mut cached = self
                .claude_catalog
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cached.as_ref() != Some(&live) {
                *cached = Some(live.clone());
            }
            return Some(live);
        }
        self.claude_catalog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn claude_live_config_handle(
        &self,
        addr: &LaneAddress,
        session: SessionKey,
    ) -> Option<crate::conversation::ClaudeConfigHandle> {
        let slot = self.chat_engines.get(addr)?.get(&session)?;
        match &slot.host {
            ChatHost::Claude(host) if !host.is_finished() => Some(host.config_handle()),
            _ => None,
        }
    }

    /// registry の session 名を稼働中の Claude へ渡す。居なければ何もしない（次の起動時に host が渡す）。
    pub(crate) fn sync_claude_title(&self, addr: &LaneAddress, session: SessionKey) {
        if let Some(handle) = self.claude_live_config_handle(addr, session) {
            handle.spawn_title_sync();
        }
    }

    pub fn intent_config_handle(
        &self,
        kind: EngineKind,
        addr: &LaneAddress,
        session: SessionKey,
    ) -> Result<crate::conversation::AcpConfigHandle, String> {
        let slot = self
            .chat_engines
            .get(addr)
            .and_then(|m| m.get(&session))
            .ok_or_else(|| {
                format!("{} の chat が起動していません（chat を開いてから切り替えてください、session={session}）", kind.agent_name())
            })?;
        match &slot.host {
            ChatHost::Agy(h) if kind == EngineKind::Agy => Ok(h.config_handle()),
            ChatHost::Muse(h) if kind == EngineKind::Muse => Ok(h.config_handle()),
            ChatHost::Bokka(h) if kind == EngineKind::Bokka => Ok(h.config_handle()),
            _ => Err(format!(
                "session {session} は {} ではありません",
                kind.agent_name()
            )),
        }
    }

    pub fn grok_config_handle(
        &self,
        addr: &LaneAddress,
        session: SessionKey,
    ) -> Result<crate::conversation::AcpConfigHandle, String> {
        let slot = self
            .chat_engines
            .get(addr)
            .and_then(|m| m.get(&session))
            .ok_or_else(|| format!("grok の chat が起動していません（session={session}）"))?;
        match &slot.host {
            ChatHost::Grok(host) => Ok(host.config_handle()),
            _ => Err(format!("session {session} は grok ではありません")),
        }
    }

    /// `None` は host の既定の探し方。test は本物の CLI の代わりを差し込む。
    fn claude_cli_path(&self) -> Option<String> {
        #[cfg(test)]
        return self.claude_cli_for_test.clone();
        #[cfg(not(test))]
        None
    }

    #[cfg(test)]
    pub(crate) fn set_last_activity_for_test(
        &self,
        addr: &LaneAddress,
        session: SessionKey,
        ms: u64,
    ) {
        self.chat_engines[addr][&session]
            .last_event_at
            .store(ms, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn session_activity(&self, addr: &LaneAddress) -> HashMap<SessionKey, u64> {
        let mut out: HashMap<SessionKey, u64> = HashMap::new();
        if let Some(slots) = self.pty_slots.get(addr) {
            for (key, slot) in slots {
                let slot = slot.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(ms) = slot.last_output_at_ms() {
                    out.insert(*key, ms);
                }
            }
        }
        if let Some(engines) = self.chat_engines.get(addr) {
            for (key, engine) in engines {
                let ms = engine
                    .last_event_at
                    .load(std::sync::atomic::Ordering::Relaxed);
                if ms > 0 {
                    let e = out.entry(*key).or_insert(0);
                    // slot と engine は排他なので通常は片方だけ。max は排他が破れた時に古い値を勝たせない保険。
                    *e = (*e).max(ms);
                }
            }
        }
        out
    }

    #[cfg(test)]
    pub fn subscribe_output(
        &self,
        addr: &LaneAddress,
        session: Option<SessionKey>,
    ) -> Option<tokio::sync::broadcast::Receiver<Vec<u8>>> {
        let key = Self::slot_session(addr, session);
        let slot_mutex = self.pty_slots.get(addr)?.get(&key)?;
        let slot = slot_mutex.lock().ok()?;
        Some(slot.subscribe_output())
    }

    pub fn attach_output(
        &self,
        addr: &LaneAddress,
        session: Option<SessionKey>,
    ) -> Option<(Vec<u8>, tokio::sync::broadcast::Receiver<Vec<u8>>)> {
        let key = Self::slot_session(addr, session);
        let slot_mutex = self.pty_slots.get(addr)?.get(&key)?;
        let slot = slot_mutex.lock().ok()?;
        Some(slot.attach_output())
    }

    /// `nudge_locks` の std Mutex は await を跨がず即 drop する。
    fn nudge_lock_handle(
        &self,
        addr: &LaneAddress,
    ) -> anyhow::Result<std::sync::Arc<tokio::sync::Mutex<()>>> {
        let mut locks = self
            .nudge_locks
            .lock()
            .map_err(|_| anyhow::anyhow!("nudge_locks mutex poisoned: {}", addr))?;
        Ok(locks
            .entry(addr.clone())
            .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(())))
            .clone())
    }

    pub fn write_to_lane(
        &self,
        addr: &LaneAddress,
        session: Option<SessionKey>,
        data: &[u8],
    ) -> anyhow::Result<()> {
        self.write_to_lane_checked(addr, session, data, false)
    }

    pub fn write_to_lane_checked(
        &self,
        addr: &LaneAddress,
        session: Option<SessionKey>,
        data: &[u8],
        require_tui_agent: bool,
    ) -> anyhow::Result<()> {
        let key = Self::slot_session(addr, session);
        if require_tui_agent {
            let default_agent = self
                .lanes
                .get(addr)
                .map(|l| l.agent.as_str())
                .unwrap_or("claude");
            let reg = crate::lane::session_registry::load(
                &addr.repo,
                crate::repo::agent_spawner::lane_label(addr),
                default_agent,
            );
            let entry =
                reg.sessions.iter().find(|e| e.key == key).ok_or_else(|| {
                    anyhow::anyhow!("session {key} はこの lane にありません: {addr}")
                })?;
            if entry.mode != SessionMode::Tui
                || !crate::conversation::engine::EngineKind::from_agent(&entry.agent)
                    .is_some_and(|k| k.tui_agent_capable())
            {
                anyhow::bail!(
                    "lane_nudge 拒否: session {} (agent={}, mode={}) は対話 TUI エージェントを持たないため wire nudge を送れません",
                    key,
                    entry.agent,
                    entry.mode.as_str()
                );
            }
        }
        let slot_mutex = self
            .pty_slots
            .get(addr)
            .and_then(|m| m.get(&key))
            .ok_or_else(|| anyhow::anyhow!("Lane has no PtySlot: {} (session={})", addr, key))?;
        let mut slot = slot_mutex
            .lock()
            .map_err(|_| anyhow::anyhow!("PtySlot mutex poisoned: {} (session={})", addr, key))?;
        slot.write(data)
    }

    /// ⚠️ これは intent であって実体ではない。「今 PTY に打てるか」は [`Self::slot_sessions`] 系を見ること。
    pub fn root_mode(&self, addr: &LaneAddress) -> SessionMode {
        let lane_label = crate::repo::agent_spawner::lane_label(addr);
        session_registry::root_mode(&addr.repo, lane_label)
    }

    pub fn contains(&self, addr: &LaneAddress) -> bool {
        self.lanes.contains_key(addr)
    }

    pub fn create_console_session(
        &self,
        addr: &LaneAddress,
        agent_override: Option<&str>,
    ) -> anyhow::Result<SessionKey> {
        let info = self
            .lanes
            .get(addr)
            .ok_or_else(|| anyhow::anyhow!("Lane not found: {}", addr))?;
        let lane_component = info.agent.clone();
        let lane_label = crate::repo::agent_spawner::lane_label(addr).to_string();
        let reg = session_registry::load(&addr.repo, &lane_label, &lane_component);
        let agent = match agent_override.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => s.to_string(),
            None => reg
                .sessions
                .iter()
                .find(|s| s.key == reg.root)
                .map(|s| s.agent.clone())
                .unwrap_or_else(|| lane_component.clone()),
        };
        // 未知 agent は入口で弾く。通すと shell だけの console を reconcile が毎回立て続ける（intent を汚さない）。
        if EngineKind::from_agent(&agent).is_none() && agent != "shell" {
            anyhow::bail!(
                "engine が未知の agent では console を立てられません（addr={addr}, agent={agent}）。\
                 engine を明示指定してください（conversation / codex / grok / opencode / shell）"
            );
        }
        if EngineKind::from_agent(&agent) == Some(EngineKind::Bokka) {
            anyhow::bail!(
                "bokka は Chat（gui）専用のため console（tui）を作成できません（addr={addr}）"
            );
        }
        // focused と root は動かさない（PTY を持つ session に focused を向けると次の submit が排他で拒否される）。
        let key = session_registry::create_seeded(
            &addr.repo,
            &lane_label,
            &lane_component,
            &agent,
            SessionMode::Tui,
            false,
            seed_for_new_session(&agent, None),
        )
        .map_err(|e| anyhow::anyhow!("session 作成に失敗（addr={addr}）: {e}"))?;
        tracing::info!("console session create: addr={addr} session={key} agent={agent}");
        Ok(key)
    }

    /// `None` は focused。registry は disk が SSOT なので cache せず毎回 file read する（供給を 2 系統に割らない）。
    pub fn resolve_chat_session(
        &self,
        addr: &LaneAddress,
        session: Option<SessionKey>,
    ) -> anyhow::Result<ResolvedSession> {
        let info = self
            .lanes
            .get(addr)
            .ok_or_else(|| anyhow::anyhow!("Lane not found: {}", addr))?;
        let lane_label = crate::repo::agent_spawner::lane_label(addr);
        let reg = session_registry::load(&addr.repo, lane_label, &info.agent);
        let key = session.unwrap_or(reg.focused);
        let entry = reg.sessions.iter().find(|s| s.key == key).ok_or_else(|| {
            anyhow::anyhow!("session が存在しません（addr={addr}, session={key}）")
        })?;
        Ok(ResolvedSession {
            key,
            agent: entry.agent.clone(),
            focused: key == reg.focused,
            conversation: entry.conversation.clone(),
            mode: entry.mode,
            settings: entry.settings.clone(),
            permission_mode: entry.permission_mode.clone(),
        })
    }

    pub fn list_chat_sessions(&self, addr: &LaneAddress) -> anyhow::Result<Vec<ChatSessionInfo>> {
        let info = self
            .lanes
            .get(addr)
            .ok_or_else(|| anyhow::anyhow!("Lane not found: {}", addr))?;
        let lane_label = crate::repo::agent_spawner::lane_label(addr);
        let reg = session_registry::load(&addr.repo, lane_label, &info.agent);
        let live = self.chat_engines.get(addr);
        Ok(reg
            .sessions
            .iter()
            .map(|s| ChatSessionInfo {
                key: s.key,
                agent: s.agent.clone(),
                engine_session_id: s.conversation.clone(),
                live: live.is_some_and(|m| m.contains_key(&s.key)),
                focused: s.key == reg.focused,
                root: s.key == reg.root,
                mode: s.mode,
                chat_capable: EngineKind::from_agent(&s.agent)
                    .is_some_and(EngineKind::chat_capable),
            })
            .collect())
    }

    pub fn create_chat_session(
        &self,
        addr: &LaneAddress,
        agent: Option<&str>,
        focus: bool,
    ) -> anyhow::Result<SessionKey> {
        let info = self
            .lanes
            .get(addr)
            .ok_or_else(|| anyhow::anyhow!("Lane not found: {}", addr))?;
        let agent = agent.unwrap_or(&info.agent);
        if EngineKind::from_agent(agent).is_none() {
            anyhow::bail!("未知の agent です（addr={addr}, agent={agent}）");
        }
        let lane_label = crate::repo::agent_spawner::lane_label(addr);
        let key = session_registry::create_seeded(
            &addr.repo,
            lane_label,
            &info.agent,
            agent,
            SessionMode::Gui,
            focus,
            seed_for_new_session(agent, None),
        )
        .map_err(|e| anyhow::anyhow!("session 作成に失敗（addr={addr}）: {e}"))?;
        tracing::info!(
            "chat session create: addr={addr} session={key} agent={agent} focus={focus}"
        );
        Ok(key)
    }

    /// 分岐した会話を開く chat session を作り、注視を移す。設定は分岐元から引き継ぐ。
    pub(crate) fn create_forked_session(
        &self,
        addr: &LaneAddress,
        source: &ResolvedSession,
        conversation: &str,
    ) -> anyhow::Result<SessionKey> {
        let info = self
            .lanes
            .get(addr)
            .ok_or_else(|| anyhow::anyhow!("Lane not found: {}", addr))?;
        let key = session_registry::create_with_conversation_in(
            &crate::config::vp_state_dir(),
            &addr.repo,
            crate::repo::agent_spawner::lane_label(addr),
            &info.agent,
            &source.agent,
            SessionMode::Gui,
            true,
            Some(conversation),
            crate::conversation::SessionSeed {
                settings: source.settings.clone(),
                permission_mode: source.permission_mode.clone(),
                start_model: None,
            },
        )
        .map_err(|e| anyhow::anyhow!("分岐した session の作成に失敗（addr={addr}）: {e}"))?;
        tracing::info!(
            "chat session fork: addr={addr} source={} session={key}",
            source.key
        );
        Ok(key)
    }

    pub fn create_root_session(
        &self,
        addr: &LaneAddress,
        agent_override: Option<&str>,
    ) -> anyhow::Result<SessionKey> {
        let info = self
            .lanes
            .get(addr)
            .ok_or_else(|| anyhow::anyhow!("Lane not found: {}", addr))?;
        let lane_label = crate::repo::agent_spawner::lane_label(addr);
        let reg = session_registry::load(&addr.repo, lane_label, &info.agent);
        let agent = match agent_override.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => s.to_string(),
            None => reg
                .sessions
                .iter()
                .find(|s| s.key == reg.root)
                .map(|s| s.agent.clone())
                .unwrap_or_else(|| info.agent.clone()),
        };
        let mode = session_registry::default_mode_for_agent(&agent);
        let key = session_registry::create_root_seeded(
            &addr.repo,
            lane_label,
            &info.agent,
            &agent,
            mode,
            seed_for_new_session(&agent, None),
        )
        .map_err(|e| anyhow::anyhow!("root session 作成に失敗（addr={addr}）: {e}"))?;
        tracing::info!(
            "new root session: addr={addr} session={key} agent={agent}（旧 root はタブに残存）"
        );
        Ok(key)
    }

    pub fn switch_root_session(&self, addr: &LaneAddress, key: SessionKey) -> anyhow::Result<()> {
        let info = self
            .lanes
            .get(addr)
            .ok_or_else(|| anyhow::anyhow!("Lane not found: {}", addr))?;
        let lane_label = crate::repo::agent_spawner::lane_label(addr);
        let reg = session_registry::load(&addr.repo, lane_label, &info.agent);
        let entry = reg.sessions.iter().find(|s| s.key == key).ok_or_else(|| {
            anyhow::anyhow!("session が存在しません（addr={addr}, session={key}）")
        })?;
        if crate::conversation::EngineKind::from_agent(&entry.agent).is_none() {
            anyhow::bail!(
                "engine が未知の session への root 切替は未対応です（addr={addr}, session={key}: agent={} は shell 層のみで engine を持たない）",
                entry.agent
            );
        }
        session_registry::set_root(&addr.repo, lane_label, &info.agent, key)
            .map_err(|e| anyhow::anyhow!("root 切替に失敗（addr={addr}, session={key}）: {e}"))?;
        tracing::info!("switch root session: addr={addr} session={key}（旧 root はタブに残存）");
        Ok(())
    }

    pub fn focus_chat_session(&self, addr: &LaneAddress, key: SessionKey) -> anyhow::Result<()> {
        let info = self
            .lanes
            .get(addr)
            .ok_or_else(|| anyhow::anyhow!("Lane not found: {}", addr))?;
        let lane_label = crate::repo::agent_spawner::lane_label(addr);
        session_registry::focus(&addr.repo, lane_label, &info.agent, key)
            .map_err(|e| anyhow::anyhow!("session focus に失敗（addr={addr}）: {e}"))?;
        tracing::info!("chat session focus: addr={addr} session={key}");
        Ok(())
    }

    /// session 名を registry に書く。`key` 省略時は focused。engine へは呼び手が [`Self::sync_claude_title`] で渡す。
    pub fn set_session_title(
        &self,
        addr: &LaneAddress,
        key: Option<SessionKey>,
        title: Option<&str>,
    ) -> anyhow::Result<(SessionKey, Option<String>)> {
        let info = self
            .lanes
            .get(addr)
            .ok_or_else(|| anyhow::anyhow!("Lane not found: {}", addr))?;
        let lane_label = crate::repo::agent_spawner::lane_label(addr);
        let (key, title) =
            session_registry::set_title(&addr.repo, lane_label, &info.agent, key, title)
                .map_err(|e| anyhow::anyhow!("session 名の保存に失敗（addr={addr}）: {e}"))?;
        tracing::info!("session title: addr={addr} session={key} title={title:?}");
        Ok((key, title))
    }

    /// session の命名 handle を返す（GUI の pump が作った handle があればそれ、無ければ作って保持する）。
    ///
    /// TUI / wire で進む session（pump を持たない）は、ここで作った handle に transcript の窓を渡して
    /// GUI と同じ規則で命名する。GUI の spawn は同じ key を置き換え、旧 handle を cancel する。
    /// lane が pool に無ければ `None`。
    pub(crate) fn title_handle_for(
        &mut self,
        addr: &LaneAddress,
        key: SessionKey,
    ) -> Option<std::sync::Arc<crate::repo::session_title_watcher::SessionTitleHandle>> {
        if let Some(h) = self.title_watchers.get(&(addr.clone(), key))
            && !h.is_cancelled()
        {
            return Some(std::sync::Arc::clone(h));
        }
        let info = self.lanes.get(addr)?;
        let handle = std::sync::Arc::new(
            crate::repo::session_title_watcher::SessionTitleHandle::for_session(
                crate::repo::session_title_watcher::SessionTitleTarget {
                    state_dir: crate::config::vp_state_dir(),
                    repo: addr.repo.clone(),
                    lane: crate::repo::agent_spawner::lane_label(addr).to_string(),
                    default_agent: info.agent.clone(),
                    session: key,
                    cwd: (!info.cwd.is_empty()).then(|| std::path::PathBuf::from(&info.cwd)),
                },
                self.projection_notify.clone(),
            ),
        );
        if let Some(prev) = self
            .title_watchers
            .insert((addr.clone(), key), std::sync::Arc::clone(&handle))
        {
            prev.cancel();
        }
        Some(handle)
    }

    /// GUI Chat セッションの watcher が保持している直近ターンの命名窓を読む（副作用なし）。
    pub(crate) fn peek_title_snapshot(
        &self,
        addr: &LaneAddress,
        key: SessionKey,
    ) -> Option<crate::repo::session_title_watcher::CompletedTurnSnapshot> {
        self.title_watchers
            .get(&(addr.clone(), key))
            .and_then(|h| h.current_snapshot())
    }

    /// ⚠️ replay の破棄（[`Self::discard_session_traces`]）は reconcile の後。逆だと `PtySlot::drop` の最終 flush が書き戻す。
    pub fn remove_session(
        &self,
        addr: &LaneAddress,
        key: SessionKey,
    ) -> anyhow::Result<SessionKey> {
        let info = self
            .lanes
            .get(addr)
            .ok_or_else(|| anyhow::anyhow!("Lane not found: {}", addr))?;
        let agent = info.agent.clone();
        let lane_label = crate::repo::agent_spawner::lane_label(addr).to_string();
        // io::Error の kind を型のまま残す（呼び手が NotFound を冪等な成功として扱う）。
        let new_focused =
            session_registry::remove(&addr.repo, &lane_label, &agent, key).map_err(|e| {
                anyhow::Error::new(e).context(format!(
                    "session remove に失敗（addr={addr}, session={key}）"
                ))
            })?;
        tracing::info!("session remove: addr={addr} session={key} → focused={new_focused}");
        self.codex_question_sessions
            .lock()
            .expect("question sessions lock")
            .remove(&(addr.clone(), key));
        Ok(new_focused)
    }

    pub fn discard_session_traces(&self, addr: &LaneAddress, key: SessionKey) {
        let lane_label = crate::repo::agent_spawner::lane_label(addr).to_string();
        let label = session_registry::session_label(&lane_label, key);
        if let Err(e) = crate::conversation::replay_log::clear(&addr.repo, &label) {
            tracing::warn!(
                "session remove: replay_log の破棄に失敗（addr={addr}, session={key}）: {e}"
            );
        }
        if let Err(e) = crate::conversation::vpcode_transcript::clear(&addr.repo, &label) {
            tracing::warn!(
                "session remove: vpcode transcript の破棄に失敗（addr={addr}, session={key}）: {e}"
            );
        }
        crate::daemon::pty_slot::clear_replay_session(&addr.repo, &lane_label, key);
    }

    pub fn chat_in_flight(
        &self,
        addr: &LaneAddress,
        session: Option<SessionKey>,
    ) -> Option<crate::conversation::InFlight> {
        let resolved = self.resolve_chat_session(addr, session).ok()?;
        self.chat_engines
            .get(addr)?
            .get(&resolved.key)
            .map(|slot| slot.host.in_flight())
    }

    pub fn chat_session_init(
        &self,
        addr: &LaneAddress,
        session: Option<SessionKey>,
    ) -> Option<crate::conversation::ConversationEvent> {
        let resolved = self.resolve_chat_session(addr, session).ok()?;
        self.chat_engines
            .get(addr)?
            .get(&resolved.key)?
            .host
            .session_init()
    }

    /// 回答を待っている `Question` / `PermissionRequest`（届いた順）。engine が居なければ空。
    pub(crate) fn chat_pending_interactions(
        &self,
        addr: &LaneAddress,
        session: SessionKey,
    ) -> Vec<crate::conversation::ConversationEvent> {
        self.chat_engines
            .get(addr)
            .and_then(|slots| slots.get(&session))
            .map(|slot| slot.host.pending_interaction_events())
            .unwrap_or_default()
    }

    /// 走っている shell（始まった順）。engine が居なければ空。
    pub(crate) fn chat_running_shells(
        &self,
        addr: &LaneAddress,
        session: SessionKey,
    ) -> Vec<crate::conversation::ConversationEvent> {
        self.chat_engines
            .get(addr)
            .and_then(|slots| slots.get(&session))
            .map(|slot| slot.host.running_shell_events())
            .unwrap_or_default()
    }

    /// engine のある session ごとの、走っている shell。
    pub(crate) fn lane_running_shells(
        &self,
        addr: &LaneAddress,
    ) -> Vec<(SessionKey, Vec<crate::conversation::ConversationEvent>)> {
        self.chat_engines
            .get(addr)
            .into_iter()
            .flatten()
            .map(|(key, slot)| (*key, slot.host.running_shell_events()))
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn prompt_suggestions_for_test(
        &self,
        addr: &LaneAddress,
        key: SessionKey,
    ) -> crate::conversation::PromptSuggestions {
        self.chat_engines[addr][&key]
            .host
            .prompt_suggestions()
            .expect("Claude host")
    }

    /// 次の発話の候補を出し得る session（今出しているとは限らない）。
    pub(crate) fn lane_prompt_suggestions(
        &self,
        addr: &LaneAddress,
    ) -> Vec<(SessionKey, crate::conversation::PromptSuggestions)> {
        self.chat_engines
            .get(addr)
            .into_iter()
            .flatten()
            .filter_map(|(key, slot)| Some((*key, slot.host.prompt_suggestions()?)))
            .collect()
    }

    /// 発話の行方が分かる session（今待っている発話があるとは限らない）。
    pub(crate) fn lane_send_queues(
        &self,
        addr: &LaneAddress,
    ) -> Vec<(SessionKey, crate::conversation::SendQueue)> {
        self.chat_engines
            .get(addr)
            .into_iter()
            .flatten()
            .filter_map(|(key, slot)| Some((*key, slot.host.send_queue()?)))
            .collect()
    }

    /// 稼働中の Claude に Context の値を取り直させる（結果は会話の event として届く）。
    pub(crate) fn refresh_claude_context(&self, addr: &LaneAddress, session: SessionKey) {
        if let Some(link) = self
            .chat_engines
            .get(addr)
            .and_then(|slots| slots.get(&session))
            .and_then(|slot| slot.host.context_link())
        {
            link.request_refresh();
        }
    }

    pub fn chat_commit_seq(&self, addr: &LaneAddress, session: Option<SessionKey>) -> Option<u64> {
        let resolved = self.resolve_chat_session(addr, session).ok()?;
        self.chat_engines
            .get(addr)?
            .get(&resolved.key)
            .map(|slot| slot.host.commit_seq())
    }

    pub fn set_session_mode(
        &self,
        addr: &LaneAddress,
        session: SessionKey,
        mode: SessionMode,
    ) -> anyhow::Result<()> {
        let info = self
            .lanes
            .get(addr)
            .ok_or_else(|| anyhow::anyhow!("Lane not found: {}", addr))?;
        let lane_label = crate::repo::agent_spawner::lane_label(addr).to_string();
        let default_agent = info.agent.clone();

        let reg = session_registry::load(&addr.repo, &lane_label, &default_agent);
        let entry = reg
            .sessions
            .iter()
            .find(|s| s.key == session)
            .ok_or_else(|| {
                anyhow::anyhow!("session が存在しません（addr={addr}, session={session}）")
            })?;
        if entry.mode == mode {
            return Ok(());
        }
        let session_agent = entry.agent.clone();

        if mode == SessionMode::Gui
            && !EngineKind::from_agent(&session_agent).is_some_and(EngineKind::chat_capable)
        {
            anyhow::bail!(
                "gui（chat）は gui host を持つ engine の session のみ（addr={addr}, session={session}, agent={session_agent}）"
            );
        }
        if mode == SessionMode::Tui
            && EngineKind::from_agent(&session_agent) == Some(EngineKind::Bokka)
        {
            anyhow::bail!(
                "bokka は Chat（gui）専用のため console（tui）へ切り替えられません（addr={addr}, session={session}）"
            );
        }

        // 永続に失敗したら Err（成功を返すと次の reconcile で黙って戻る）。
        session_registry::set_session_mode(&addr.repo, &lane_label, &default_agent, session, mode)
            .map_err(|e| {
                anyhow::anyhow!("session mode の永続に失敗（addr={addr}, session={session}）: {e}")
            })?;
        tracing::info!(
            "session mode → {}: addr={addr} session={session}",
            mode.as_str()
        );
        Ok(())
    }

    pub(crate) fn codex_question_session(
        &self,
        addr: &LaneAddress,
        key: SessionKey,
    ) -> crate::conversation::CodexQuestionSession {
        self.codex_question_sessions
            .lock()
            .expect("question sessions lock")
            .entry((addr.clone(), key))
            .or_default()
            .clone()
    }

    pub(crate) async fn ensure_chat_engine_reported(
        &mut self,
        addr: &LaneAddress,
        session: Option<SessionKey>,
        topic_router: &std::sync::Arc<crate::repo::topic_router::TopicRouter>,
    ) -> anyhow::Result<()> {
        let result = self.ensure_chat_engine(addr, session, topic_router);
        if let Err(error) = &result
            && let Some(spawn) = error.downcast_ref::<ChatEngineSpawnError>()
        {
            let thread_id = self
                .resolve_chat_session(addr, Some(spawn.session))
                .ok()
                .and_then(|resolved| resolved.conversation);
            tracing::warn!(lane = %addr, session = spawn.session, ?thread_id,
                stage = "spawn", "chat engine spawn failed");
            topic_router
                .route(crate::protocol::RepoMessage::ConversationEvent {
                    lane: addr.canonical(),
                    session: spawn.session,
                    event: crate::conversation::ConversationEvent::Error {
                        message: error.to_string(),
                    },
                    context_breakdown: Vec::new(),
                    checkpoint: None,
                })
                .await;
        }
        result
    }

    /// demand で lazy spawn するので reconcile の導出では防げず、入口 guard を持つ。
    pub fn ensure_chat_engine(
        &mut self,
        addr: &LaneAddress,
        session: Option<SessionKey>,
        topic_router: &std::sync::Arc<crate::repo::topic_router::TopicRouter>,
    ) -> anyhow::Result<()> {
        let resolved = self.resolve_chat_session(addr, session)?;
        let cwd = self
            .lanes
            .get(addr)
            .ok_or_else(|| anyhow::anyhow!("Lane not found: {}", addr))?
            .cwd
            .clone();
        if resolved.mode != SessionMode::Gui {
            anyhow::bail!(
                "chat engine には mode=gui が必要（addr={}, session={}、現在 {:?}。session_set_mode で切替）",
                addr,
                resolved.key,
                resolved.mode
            );
        }
        if self
            .pty_slots
            .get(addr)
            .is_some_and(|m| m.contains_key(&resolved.key))
        {
            anyhow::bail!(
                "不変条件違反: 同一 session に PTY slot（tui）と chat engine（gui）は同居できません（addr={}, session={}）",
                addr,
                resolved.key
            );
        }
        match self
            .chat_engines
            .get(addr)
            .and_then(|m| m.get(&resolved.key))
            .map(|slot| {
                // 起動失敗は保持する。履歴 demand で同じ失敗を繰り返さず、submit の
                // Err → drop → retry 経路で明示的な再送時だけ再作成する。
                slot.host.exited()
                    && !matches!(&slot.host, ChatHost::Codex(h) if h.startup_failed())
            }) {
            Some(false) => return Ok(()),
            // 終了した host は畳んで作り直す（load / resume で履歴が戻る）。
            Some(true) => {
                tracing::info!(
                    "終了した chat engine を作り直す: addr={addr} session={}",
                    resolved.key
                );
                self.drop_chat_engine(addr, Some(resolved.key));
            }
            None => {}
        }

        // `.vp.kdl` は本体の checkout のものを読む（worktree からの相対 path にしない）。
        let additional_directories = if resolved.agent == EngineKind::Agy.agent_name() {
            self.lanes
                .iter()
                .find(|(a, _)| a.is_root() && a.repo == addr.repo)
                .map(|(_, root)| {
                    crate::lane::config::additional_directories(std::path::Path::new(&root.cwd))
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let lane_label = crate::repo::agent_spawner::lane_label(addr).to_string();
        let label = session_registry::session_label(&lane_label, resolved.key);
        let spawn_started = std::time::Instant::now();
        let spawn_repo = addr.repo.clone();
        let spawn_lane = lane_label.clone();
        let spawn_session = resolved.key;
        let spawn_agent = resolved.agent.clone();
        let emit_spawn_err = |reason: &'static str| {
            let elapsed_ms = u64::try_from(spawn_started.elapsed().as_millis()).unwrap_or(u64::MAX);
            tracing::warn!(
                target: "vantage_point::engine",
                repo = %spawn_repo,
                lane = %spawn_lane,
                session = spawn_session,
                engine = %spawn_agent,
                mode = "gui",
                event = "spawn_err",
                reason,
                elapsed_ms,
                "engine spawn failed"
            );
        };
        let spawn_error = |error: anyhow::Error| {
            emit_spawn_err("spawn_failed");
            ChatEngineSpawnError {
                session: resolved.key,
                error,
            }
        };
        if let Some(reason) = crate::conversation::engine_profile::mode_refusal(
            &resolved.agent,
            resolved.permission_mode.as_deref(),
        ) {
            emit_spawn_err("mode_refused");
            return Err(ChatEngineSpawnError {
                session: resolved.key,
                error: anyhow::anyhow!(reason),
            }
            .into());
        }
        let host = match EngineKind::from_agent(&resolved.agent) {
            Some(EngineKind::Codex) => ChatHost::Codex(
                crate::conversation::CodexAgentHost::spawn_with_question_session(
                    crate::conversation::CodexRpcHostConfig {
                        cwd: cwd.clone(),
                        repo: addr.repo.clone(),
                        lane: label.clone(),
                        lane_label: lane_label.clone(),
                        session_key: resolved.key,
                        thread_id: resolved.conversation.clone(),
                    },
                    self.codex_question_session(addr, resolved.key),
                )
                .map_err(spawn_error)?,
            ),
            Some(EngineKind::Grok) => ChatHost::Grok(
                crate::conversation::AcpAgentHost::spawn(crate::conversation::AcpHostConfig {
                    engine: crate::conversation::AcpEngine::Grok,
                    cwd: cwd.clone(),
                    repo: addr.repo.clone(),
                    lane: label.clone(),
                    lane_label: lane_label.clone(),
                    session_key: resolved.key,
                    session_id: resolved.conversation.clone(),
                    // Grok は再開した会話の設定を自分で戻すので、新しい会話を始める時だけ当てる。
                    config_intent: resolved
                        .settings
                        .as_ref()
                        .filter(|_| resolved.conversation.is_none())
                        .and_then(crate::conversation::EngineSettings::grok)
                        .map(crate::conversation::grok_settings::GrokSettings::config_pairs)
                        .unwrap_or_default(),
                    additional_directories: Vec::new(),
                })
                .map_err(spawn_error)?,
            ),
            Some(EngineKind::OpenCode) => ChatHost::OpenCode(
                crate::conversation::AcpAgentHost::spawn(crate::conversation::AcpHostConfig {
                    engine: crate::conversation::AcpEngine::OpenCode,
                    cwd: cwd.clone(),
                    repo: addr.repo.clone(),
                    lane: label.clone(),
                    lane_label: lane_label.clone(),
                    session_key: resolved.key,
                    session_id: resolved.conversation.clone(),
                    config_intent: Vec::new(),
                    additional_directories: Vec::new(),
                })
                .map_err(spawn_error)?,
            ),
            Some(EngineKind::Agy) => ChatHost::Agy(
                crate::conversation::AcpAgentHost::spawn_with_title_notifier(
                    crate::conversation::AcpHostConfig {
                        engine: crate::conversation::AcpEngine::Agy,
                        cwd: cwd.clone(),
                        repo: addr.repo.clone(),
                        lane: label.clone(),
                        lane_label: lane_label.clone(),
                        session_key: resolved.key,
                        session_id: resolved.conversation.clone(),
                        config_intent: resolved
                            .settings
                            .as_ref()
                            .and_then(crate::conversation::EngineSettings::agy)
                            .map(crate::conversation::agy_settings::AgySettings::config_pairs)
                            .unwrap_or_default(),
                        additional_directories,
                    },
                    self.projection_notify.clone(),
                )
                .map_err(spawn_error)?,
            ),
            Some(EngineKind::Muse) => ChatHost::Muse(
                crate::conversation::AcpAgentHost::spawn(crate::conversation::AcpHostConfig {
                    engine: crate::conversation::AcpEngine::Muse,
                    cwd: cwd.clone(),
                    repo: addr.repo.clone(),
                    lane: label.clone(),
                    lane_label: lane_label.clone(),
                    session_key: resolved.key,
                    session_id: resolved.conversation.clone(),
                    config_intent: resolved
                        .settings
                        .as_ref()
                        .and_then(crate::conversation::EngineSettings::muse)
                        .map(crate::conversation::muse_settings::MuseSettings::config_pairs)
                        .unwrap_or_default(),
                    additional_directories: Vec::new(),
                })
                .map_err(spawn_error)?,
            ),
            Some(EngineKind::Bokka) => ChatHost::Bokka(
                crate::conversation::AcpAgentHost::spawn(crate::conversation::AcpHostConfig {
                    engine: crate::conversation::AcpEngine::Bokka,
                    cwd: cwd.clone(),
                    repo: addr.repo.clone(),
                    lane: label.clone(),
                    lane_label: lane_label.clone(),
                    session_key: resolved.key,
                    session_id: resolved.conversation.clone(),
                    config_intent: resolved
                        .settings
                        .as_ref()
                        .and_then(crate::conversation::EngineSettings::bokka)
                        .map(crate::conversation::bokka_settings::BokkaSettings::config_pairs)
                        .unwrap_or_default(),
                    additional_directories: Vec::new(),
                })
                .map_err(spawn_error)?,
            ),
            Some(EngineKind::Vpcode) => ChatHost::Vpcode(
                crate::conversation::VpcodeHost::spawn(crate::conversation::VpcodeHostConfig {
                    cwd: cwd.clone(),
                    repo: addr.repo.clone(),
                    lane: label.clone(),
                    lane_label: lane_label.clone(),
                    session_key: resolved.key,
                    session_id: resolved.conversation.clone(),
                    model: resolved
                        .settings
                        .as_ref()
                        .and_then(crate::conversation::EngineSettings::vpcode)
                        .map(|s| s.model.clone()),
                    permission_mode: resolved.permission_mode.clone(),
                })
                .map_err(spawn_error)?,
            ),
            Some(EngineKind::Claude) => {
                // 会話が成立した id だけ resume に渡す（stale/phantom id だと "No conversation found" で落ちる）。
                let resume = resolved
                    .conversation
                    .clone()
                    .filter(|id| crate::lane::cc_session::transcript_has_conversation(id));
                let settings = resolved
                    .settings
                    .as_ref()
                    .and_then(crate::conversation::EngineSettings::claude)
                    .cloned()
                    .unwrap_or_default();
                ChatHost::Claude(Box::new(
                    crate::conversation::ClaudeHost::spawn_with_projection_observer(
                        crate::conversation::ClaudeHostConfig {
                            cwd: cwd.clone(),
                            repo: addr.repo.clone(),
                            lane: label.clone(),
                            lane_label: lane_label.clone(),
                            session_key: resolved.key,
                            resume_session_id: resume,
                            settings,
                            permission_mode: resolved.permission_mode.clone(),
                            claude_cli_path: self.claude_cli_path(),
                        },
                        Some(std::sync::Arc::clone(&self.claude_catalog)),
                        self.projection_notify.clone(),
                    )
                    .map_err(spawn_error)?,
                ))
            }
            // engine を持たない agent。focused は上流の mode ガードで塞がれるが、非 focused はここが唯一の防壁。
            None => {
                emit_spawn_err("unsupported_agent");
                anyhow::bail!(
                    "agent '{}' は gui chat host を持ちません（addr={}, session={}）",
                    resolved.agent,
                    addr,
                    resolved.key
                );
            }
        };
        let spawn_elapsed_ms =
            u64::try_from(spawn_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        tracing::info!(
            target: "vantage_point::engine",
            repo = %addr.repo,
            lane = %lane_label,
            session = resolved.key,
            engine = %resolved.agent,
            mode = "gui",
            event = "spawn_ok",
            elapsed_ms = spawn_elapsed_ms,
            "engine spawned"
        );
        // ⚠️ この判定は `conversation_replay::replay_once` / `conversation_ops` / `replay_log.rs` と対で更新する。
        let replay_tap = match EngineKind::from_agent(&resolved.agent) {
            Some(EngineKind::Vpcode) => Some(crate::conversation::replay_log::ReplayLogTap {
                repo: addr.repo.clone(),
                label: label.clone(),
            }),
            _ => None,
        };
        let (last_event_at, turn_active) = crate::conversation::engine::fresh_activity();
        let history_recovery = match &host {
            ChatHost::Codex(host) => Some(host.history_recovery()),
            _ => None,
        };
        let default_agent = self
            .lanes
            .get(addr)
            .map(|l| l.agent.clone())
            .unwrap_or_else(|| resolved.agent.clone());
        let title_watcher = self
            .title_handle_for(addr, resolved.key)
            .unwrap_or_else(|| {
                std::sync::Arc::new(
                    crate::repo::session_title_watcher::SessionTitleHandle::for_session(
                        crate::repo::session_title_watcher::SessionTitleTarget {
                            state_dir: crate::config::vp_state_dir(),
                            repo: addr.repo.clone(),
                            lane: lane_label.clone(),
                            default_agent,
                            session: resolved.key,
                            cwd: Some(std::path::PathBuf::from(&cwd)),
                        },
                        self.projection_notify.clone(),
                    ),
                )
            });
        if let ChatHost::Claude(host) = &host {
            title_watcher.bind_engine(host.config_handle());
        }
        let pump = crate::repo::conversation_pump::spawn_recovering_conversation_pump_with_engine(
            addr.to_string(),
            resolved.key,
            host.subscribe(),
            topic_router.clone(),
            replay_tap,
            std::sync::Arc::clone(&last_event_at),
            std::sync::Arc::clone(&turn_active),
            history_recovery,
            host.take_replay_port(),
            Some(std::sync::Arc::clone(&title_watcher)),
            host.context_link(),
            host.prompt_suggestions(),
            host.send_queue(),
            Some(crate::repo::conversation_pump::EngineMetricContext {
                repo: addr.repo.clone(),
                lane: lane_label.clone(),
                engine: resolved.agent.clone(),
            }),
        );
        // lane の代表 pid は focused session に紐づける（非 focused の spawn は sidebar を動かさない）。
        let pid = host.pid();
        if resolved.focused
            && let Some(info) = self.lanes.get_mut(addr)
        {
            info.pid = pid;
            info.state = LaneState::Running;
        }
        if let Some(prev) = self.title_watchers.insert(
            (addr.clone(), resolved.key),
            std::sync::Arc::clone(&title_watcher),
        ) && !std::sync::Arc::ptr_eq(&prev, &title_watcher)
        {
            prev.cancel();
        }
        self.chat_engines.entry(addr.clone()).or_default().insert(
            resolved.key,
            ChatEngineSlot {
                host,
                pump,
                last_event_at,
                turn_active,
            },
        );
        tracing::info!(
            "chat engine start: addr={addr} session={} pid={pid:?}",
            resolved.key
        );
        Ok(())
    }

    fn chat_slot(
        &self,
        addr: &LaneAddress,
        session: Option<SessionKey>,
    ) -> anyhow::Result<&ChatEngineSlot> {
        let resolved = self.resolve_chat_session(addr, session)?;
        self.chat_engines
            .get(addr)
            .and_then(|m| m.get(&resolved.key))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "chat engine 未起動（addr={}, session={}）",
                    addr,
                    resolved.key
                )
            })
    }

    pub fn configure_codex(
        &self,
        addr: &LaneAddress,
        session: SessionKey,
        selection: crate::conversation::codex_settings::CodexSelection,
    ) -> Result<crate::conversation::event::CodexConfigView, String> {
        let slot = self
            .chat_slot(addr, Some(session))
            .map_err(|error| error.to_string())?;
        match &slot.host {
            crate::conversation::engine::ChatHost::Codex(host) => {
                host.configure_selection(selection)
            }
            _ => Err("Codex の Chat を開いてから変更してください。".into()),
        }
    }

    /// 返す future は pool を借りない（engine の応答待ちで lane 全体の lock を持たない）。
    pub fn codex_input(
        &self,
        addr: &LaneAddress,
        session: SessionKey,
        thread: &str,
        action: &serde_json::Value,
    ) -> anyhow::Result<impl std::future::Future<Output = anyhow::Result<()>> + Send + 'static>
    {
        let slot = self.chat_slot(addr, Some(session))?;
        // 待たせていた発話の開始などで turn が始まる。host が覚えるのは future が動いてからなので、それまでを猶予で守る。
        slot.touch();
        match &slot.host {
            crate::conversation::engine::ChatHost::Codex(host) => {
                Ok(host.codex_input(thread, action))
            }
            _ => anyhow::bail!("Codex の Chat を開いてから操作してください。"),
        }
    }

    pub fn request_codex_history(
        &self,
        addr: &LaneAddress,
        session: SessionKey,
    ) -> anyhow::Result<()> {
        let slot = self.chat_slot(addr, Some(session))?;
        match &slot.host {
            crate::conversation::engine::ChatHost::Codex(host) => {
                host.request_history();
                Ok(())
            }
            _ => anyhow::bail!("Codex の chat host がありません"),
        }
    }

    #[cfg(test)]
    pub(crate) fn insert_chat_engine_for_test(
        &mut self,
        addr: &LaneAddress,
        session: SessionKey,
        slot: ChatEngineSlot,
    ) {
        self.chat_engines
            .entry(addr.clone())
            .or_default()
            .insert(session, slot);
    }

    pub fn request_acp_replay(
        &self,
        addr: &LaneAddress,
        session: SessionKey,
    ) -> anyhow::Result<()> {
        let slot = self.chat_slot(addr, Some(session))?;
        if slot.host.request_replay() {
            Ok(())
        } else {
            anyhow::bail!("履歴を配れる chat host がありません")
        }
    }

    /// ⚠️ 投入の瞬間に `turn_active` を立てる。投入は出力を生まないので、最初の event までの窓に idle sweep が重なると投入直後の engine を殺す。
    #[cfg(test)]
    pub async fn submit_chat(
        &self,
        addr: &LaneAddress,
        session: Option<SessionKey>,
        prompt: &str,
        images: &[crate::conversation::ImageInput],
    ) -> anyhow::Result<()> {
        self.submit_identified_chat(
            addr,
            session,
            prompt,
            crate::conversation::SubmitMedia::images(images),
            crate::conversation::SubmitOrigin::HUMAN,
        )
        .await
    }

    pub async fn submit_identified_chat(
        &self,
        addr: &LaneAddress,
        session: Option<SessionKey>,
        prompt: &str,
        media: crate::conversation::SubmitMedia<'_>,
        origin: crate::conversation::SubmitOrigin<'_>,
    ) -> anyhow::Result<()> {
        let resolved = self.resolve_chat_session(addr, session)?;
        let slot = self
            .chat_engines
            .get(addr)
            .and_then(|m| m.get(&resolved.key))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "chat engine 未起動（addr={}, session={}）",
                    addr,
                    resolved.key
                )
            })?;
        // live 経路で UserMessage を emit しない engine（Claude / ACP / Vpcode）でも
        // 裏セッション命名が実質ユーザー発話を確実に受け取れるよう送信直前に記録する。
        if let Some(watcher) = self.title_watchers.get(&(addr.clone(), resolved.key)) {
            watcher.record_user_prompt(prompt);
        }
        slot.touch();
        match &slot.host {
            crate::conversation::engine::ChatHost::Codex(host) => {
                anyhow::ensure!(
                    media.files.is_empty(),
                    "このエンジンはファイルの添付に対応していません"
                );
                host.submit_images_with_activity(
                    prompt,
                    media.images,
                    origin.client_id(),
                    Some(&slot.turn_active),
                )
                .await
            }
            _ => {
                slot.turn_active
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                slot.host.submit_from(origin, prompt, media).await
            }
        }
    }

    pub async fn interrupt_chat(
        &self,
        addr: &LaneAddress,
        session: Option<SessionKey>,
    ) -> anyhow::Result<()> {
        self.chat_slot(addr, session)?.host.interrupt().await
    }

    pub async fn set_permission_mode_chat(
        &self,
        addr: &LaneAddress,
        session: Option<SessionKey>,
        mode: &str,
    ) -> anyhow::Result<()> {
        let resolved = self.resolve_chat_session(addr, session)?;
        let key = resolved.key;
        let slot = self.chat_slot(addr, Some(key))?;
        let Some(kind @ (EngineKind::Claude | EngineKind::Vpcode)) =
            EngineKind::from_agent(&resolved.agent)
        else {
            return slot.host.set_permission_mode(mode).await;
        };
        // 控えた値は次の起動引数になるので、語彙に無い値は送る前に断る。
        anyhow::ensure!(
            crate::conversation::engine_profile::is_valid_mode(kind, mode),
            "{} の permission mode が不正です: {mode:?}",
            resolved.agent
        );
        // engine は休眠から戻る時に作り直されるので、選んだ mode を控えて同じ mode で起こす。
        // 先に控える: 控えられないまま切り替えると、戻った時に前の（緩いかもしれない）mode で動く。
        let default_agent = self.lanes.get(addr).map_or("", |info| &info.agent);
        let save = |mode: Option<&str>| {
            session_registry::set_permission_mode(
                &addr.repo,
                crate::repo::agent_spawner::lane_label(addr),
                default_agent,
                key,
                mode,
            )
        };
        save(Some(mode)).map_err(|e| {
            anyhow::anyhow!(
                "permission mode を保存できないため変更しません（addr={addr}, session={key}）: {e}"
            )
        })?;
        if let Err(e) = slot.host.set_permission_mode(mode).await {
            if let Err(undo) = save(resolved.permission_mode.as_deref()) {
                tracing::warn!(
                    "permission mode の巻き戻しに失敗（addr={addr}, session={key}）: {undo}"
                );
            }
            return Err(e);
        }
        Ok(())
    }

    /// ensure しない: pending 質問は質問した engine に紐づくので、engine が居なければ Err。
    pub async fn respond_permission_chat(
        &self,
        addr: &LaneAddress,
        session: Option<SessionKey>,
        request_id: &str,
        decision: crate::conversation::PermissionDecision,
    ) -> anyhow::Result<()> {
        let slot = self
            .chat_slot(addr, session)
            .map_err(|e| anyhow::anyhow!("{e} — 応答先が無い"))?;
        slot.touch();
        // 回答が届かなかった時は、自分が立てた turn_active だけ下ろす（立てたままだと engine が居座る）。
        let was_active = slot
            .turn_active
            .swap(true, std::sync::atomic::Ordering::Relaxed);
        let result = slot.host.respond_permission(request_id, decision).await;
        if result.is_err() && !was_active {
            slot.turn_active
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
        result
    }

    /// ⚠️ [`Self::drop_chat_engine`] は registry 解決を通すので、registry から消えた session の engine を畳めない。こちらは生 key で畳む。
    pub fn drop_chat_engine_by_key(&mut self, addr: &LaneAddress, key: SessionKey) -> bool {
        self.conversation_progress.stop(&addr.canonical(), key);
        if let Some(watcher) = self.title_watchers.remove(&(addr.clone(), key)) {
            watcher.cancel();
        }
        let Some(slots) = self.chat_engines.get_mut(addr) else {
            return false;
        };
        let dropped = slots.remove(&key).is_some();
        if slots.is_empty() {
            self.chat_engines.remove(addr);
        }
        dropped
    }

    pub fn drop_chat_engine(&mut self, addr: &LaneAddress, session: Option<SessionKey>) -> bool {
        let Ok(resolved) = self.resolve_chat_session(addr, session) else {
            return false;
        };
        let dropped = self.drop_chat_engine_by_key(addr, resolved.key);
        if dropped
            && resolved.focused
            && let Some(info) = self.lanes.get_mut(addr)
        {
            info.pid = None;
        }
        dropped
    }

    pub fn lanes_with_chat_engines(&self) -> Vec<LaneAddress> {
        self.chat_engines.keys().cloned().collect()
    }

    /// 落とすのは engine だけで registry は動かさない。会話は次の `ensure_chat_engine` が `--resume` で継ぐ。
    pub fn drop_idle_chat_engines(&mut self, addr: &LaneAddress, now_ms: u64) -> Vec<SessionKey> {
        let Some(slots) = self.chat_engines.get(addr) else {
            return Vec::new();
        };
        let idle: Vec<SessionKey> = slots
            .iter()
            .filter(|(_, slot)| {
                // 活動時刻だけで判定すると無音の長い tool 実行中の engine を殺すので turn を先に見る。
                if slot.turn_active.load(std::sync::atomic::Ordering::Relaxed)
                    || slot.host.is_busy()
                {
                    return false;
                }
                // 背景の shell は turn の外で無音のまま走る。engine を落とすと結果を受け取る相手が居なくなる。
                if slot.host.has_background_shell() {
                    return false;
                }
                // turn の終わりや replay は turn_active を下ろすので、残っている質問は host に直接訊く。
                if slot.host.awaits_answer() {
                    return false;
                }
                // 活動未観測（0）はまだ暇と決めない（u64 の 0 を「大昔」に化けさせない）。
                match slot
                    .last_event_at
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    0 => false,
                    last => now_ms.saturating_sub(last) >= idle_teardown_after_ms(),
                }
            })
            .map(|(key, _)| *key)
            .collect();
        for key in &idle {
            self.drop_chat_engine_by_key(addr, *key);
        }
        idle
    }

    pub fn resize_lane(
        &self,
        addr: &LaneAddress,
        session: Option<SessionKey>,
        cols: u16,
        rows: u16,
    ) -> anyhow::Result<()> {
        let key = Self::slot_session(addr, session);
        // intent は実体の有無に関わらず残す（client には撃ち直す契機が無い）。`insert_pty_slot` が登録直後に適用する。
        if let Ok(mut desired) = self.desired_size.lock() {
            desired
                .entry(addr.clone())
                .or_default()
                .insert(key, (cols, rows));
        }
        let Some(slot_mutex) = self.pty_slots.get(addr).and_then(|m| m.get(&key)) else {
            // 実体待ちはエラーにしない（失敗ではなく順序。intent は既に預かった）。
            tracing::debug!("resize 保留（slot 未登録）: {addr} session={key} {cols}x{rows}");
            return Ok(());
        };
        let slot = slot_mutex
            .lock()
            .map_err(|_| anyhow::anyhow!("PtySlot mutex poisoned: {} (session={})", addr, key))?;
        slot.resize(cols, rows)?;
        if let Some(term_attach) = self.term_attaches.get(addr).and_then(|m| m.get(&key)) {
            term_attach.resize(cols, rows);
        }
        Ok(())
    }
}

/// claude の TUI は入力の burst を paste と見なし、`text + \r` を 1 write にすると `\r` を改行として飲み込み submit しない。
/// text → 50ms → 単独 `\r` の 2-phase を 1-write へ畳まないこと。
/// PtySlot の lock は write ごとに取って即 drop し、sleep 中は保持しない。
pub async fn deliver_nudge(
    pool: &std::sync::Arc<tokio::sync::RwLock<LanePool>>,
    addr: &LaneAddress,
    session: Option<SessionKey>,
    text: &str,
) -> anyhow::Result<()> {
    deliver_nudge_checked(pool, addr, session, text, false).await
}

pub async fn deliver_nudge_checked(
    pool: &std::sync::Arc<tokio::sync::RwLock<LanePool>>,
    addr: &LaneAddress,
    session: Option<SessionKey>,
    text: &str,
    require_tui_agent: bool,
) -> anyhow::Result<()> {
    // handle を取ったら pool の read guard はこの文で手放す（guard を持ったまま nudge lock を待つと詰まる）。
    let nudge_lock = pool.read().await.nudge_lock_handle(addr)?;
    let _serialized = nudge_lock.lock().await;

    // `require_tui_agent` は両 phase で同じ read lock 下の検証を通し、sleep 窓の root 切替で素の shell に撃ち込まない。
    let body = text.trim_end_matches(['\r', '\n']);
    pool.read()
        .await
        .write_to_lane_checked(addr, session, body.as_bytes(), require_tui_agent)?;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    pool.read()
        .await
        .write_to_lane_checked(addr, session, b"\r", require_tui_agent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn question_sessions_follow_session_lifetime_not_display_mode() {
        let _state = crate::test_env::state_dir();
        let mut pool = LanePool::new();
        let addr = LaneAddress::root("question-handoff");
        let other = LaneAddress::root("question-handoff-other");
        insert_lane(&mut pool, &addr, SessionMode::Gui);
        insert_lane(&mut pool, &other, SessionMode::Gui);
        let key = pool
            .create_chat_session(&addr, Some("codex"), false)
            .unwrap();
        for (lane, session) in [(&addr, 1), (&addr, key), (&other, 1)] {
            pool.codex_question_session(lane, session);
        }
        for mode in [SessionMode::Tui, SessionMode::Gui] {
            pool.set_session_mode(&addr, key, mode).unwrap();
            assert_eq!(pool.codex_question_sessions.lock().unwrap().len(), 3);
        }
        pool.remove_session(&addr, key).unwrap();
        assert!(
            !pool
                .codex_question_sessions
                .lock()
                .unwrap()
                .contains_key(&(addr.clone(), key))
        );
        pool.reset_lane(&addr).unwrap();
        assert_eq!(pool.codex_question_sessions.lock().unwrap().len(), 1);
        pool.remove(&other);
        assert!(pool.codex_question_sessions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn grok_settings_rpc_reaches_only_the_selected_live_host() {
        use crate::conversation::acp_host::testing::{FakeAgent, Script};
        use crate::conversation::{AcpAgentHost, AcpEngine, AcpHostConfig};
        use crate::repo::state::{build_test_app_state, insert_test_lane};
        use crate::repo::unison_server::dispatch_repo_method;
        use serde_json::json;
        let _state = crate::test_env::state_dir_async().await;
        let state = build_test_app_state().await;
        let addr = insert_test_lane(&state, "vptest-grok-rpc", SessionMode::Tui).await;
        let session = session_registry::create(
            &addr.repo,
            "lead",
            "claude",
            "grok",
            SessionMode::Gui,
            false,
        )
        .unwrap();
        let model = |value: &str| {
            json!({"id":"model","name":"Model","type":"select","currentValue":value,
            "options":[{"value":"old","name":"Old"},{"value":"new","name":"New"}]})
        };
        let effort = |values: &[&str]| {
            json!({"id":"reasoning_effort","name":"Effort","type":"select","currentValue":"xhigh",
            "options":values.iter().map(|v|json!({"value":v,"name":v})).collect::<Vec<_>>()})
        };
        let (agent, connector) = FakeAgent::new(Script {
            config: vec![model("old"), effort(&["xhigh", "high"])],
            config_after_model: Some(vec![model("new"), effort(&["high"])]),
            ..Default::default()
        });
        let host = AcpAgentHost::spawn_with(
            AcpHostConfig {
                engine: AcpEngine::Grok,
                cwd: "/tmp".into(),
                repo: addr.repo.clone(),
                lane: format!("lead#{session}"),
                lane_label: "lead".into(),
                session_key: session,
                session_id: None,
                config_intent: vec![],
                additional_directories: Vec::new(),
            },
            connector,
        )
        .unwrap();
        host.take_replay_port()
            .unwrap()
            .source
            .attach()
            .await
            .unwrap();
        state
            .lane_pool
            .write()
            .await
            .chat_engines
            .entry(addr.clone())
            .or_default()
            .insert(
                session,
                ChatEngineSlot {
                    host: ChatHost::Grok(host),
                    pump: tokio::spawn(async {}),
                    last_event_at: Default::default(),
                    turn_active: Default::default(),
                },
            );
        dispatch_repo_method(
            &state,
            "conversation_set_settings",
            json!({
                "lane":addr.to_string(),"session":session,"settings":{"grok":{"model":"new"}}
            }),
        )
        .await
        .unwrap();
        let view = state.lane_pool.read().await.acp_configs(&addr);
        assert_eq!(
            view.get(&session).unwrap().notice.as_ref().unwrap().message,
            "effort を xhigh → high に揃えました"
        );
        assert_eq!(
            agent
                .methods()
                .iter()
                .filter(|m| *m == "session/set_config_option")
                .count(),
            2
        );
        let handle = state
            .lane_pool
            .read()
            .await
            .grok_config_handle(&addr, session)
            .unwrap();
        handle.set("reasoning_effort", "xhigh").await.unwrap();
        crate::repo::lane::lifecycle::build_lanes_snapshot(&state).await;
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let observed = state.lane_pool.read().await.acp_configs(&addr);
                if observed.get(&session).unwrap().options[1].current_value == "high" {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let saved = session_registry::load(&addr.repo, "lead", "claude");
        assert!(saved.sessions.iter().all(|s| s.settings.is_none()));
        assert!(
            dispatch_repo_method(
                &state,
                "conversation_set_settings",
                json!({
                    "lane":addr.to_string(),"session":1,"settings":{"grok":{"model":"new"}}
                })
            )
            .await
            .is_err()
        );
        assert_eq!(
            agent
                .methods()
                .iter()
                .filter(|m| *m == "session/set_config_option")
                .count(),
            4
        );

        let grok = |model: &str, effort: Option<&str>| {
            crate::conversation::EngineSettings::Grok(
                crate::conversation::grok_settings::GrokSettings {
                    model: Some(model.into()),
                    reasoning_effort: effort.map(Into::into),
                },
            )
        };
        session_registry::set_settings(
            &addr.repo,
            "lead",
            "claude",
            session,
            Some(grok("seeded", Some("high"))),
        )
        .unwrap();
        dispatch_repo_method(
            &state,
            "conversation_set_settings",
            json!({
                "lane":addr.to_string(),"session":session,"settings":{"grok":{"model":"new"}}
            }),
        )
        .await
        .unwrap();
        let saved = session_registry::load(&addr.repo, "lead", "claude");
        assert_eq!(
            saved
                .sessions
                .iter()
                .find(|s| s.key == session)
                .unwrap()
                .settings,
            Some(grok("new", Some("high"))),
            "既定プロファイルで始めた session は選び直した model に揃える"
        );
    }

    fn insert_lane(pool: &mut LanePool, addr: &LaneAddress, mode: SessionMode) {
        let lane_label = crate::repo::agent_spawner::lane_label(addr);
        crate::lane::session_registry::set_root_mode(&addr.repo, lane_label, "claude", mode)
            .expect("test registry へ root mode を書けること");
        pool.insert(LaneInfo {
            id: Default::default(),
            address: addr.clone(),
            state: LaneState::Running,
            agent: "claude".to_string(),
            created_at: "2026-07-10T00:00:00Z".to_string(),
            pid: None,
            cwd: "/tmp".to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        });
    }

    fn insert_chat_lane(pool: &mut LanePool, addr: &LaneAddress) {
        insert_lane(pool, addr, SessionMode::Gui);
    }

    async fn reconcile_for_test(
        pool: &std::sync::Arc<tokio::sync::RwLock<LanePool>>,
        addr: &LaneAddress,
    ) -> crate::repo::lane::reconcile::LaneReconcile {
        let pumps = tokio::sync::RwLock::new(Default::default());
        let router = std::sync::Arc::new(crate::repo::topic_router::TopicRouter::new());
        crate::repo::lane::reconcile::reconcile_lane(pool, &pumps, &router, addr).await
    }

    #[tokio::test]
    async fn with_root_first_boot_defaults_to_chat_and_does_not_rewrite_existing() {
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vptest-chatdefault");

        let pool = LanePool::with_root("vptest-chatdefault", "/tmp");
        assert_eq!(
            pool.root_mode(&addr),
            SessionMode::Gui,
            "初回作成は既定レンズ Chat（われわれの ChatView）"
        );
        let info = pool.get(&addr).expect("main 登録");
        assert_eq!(info.pid, None, "chat boot は engine-less（PTY を立てない）");
        assert_eq!(info.state, LaneState::Running, "chat-idle は正常形");
        drop(pool);

        session_registry::create(
            "vptest-chatdefault",
            "lead",
            "claude",
            "claude",
            SessionMode::Tui,
            false,
        )
        .expect("user が session #2 を追加");
        let pool = LanePool::with_root("vptest-chatdefault", "/tmp");
        assert_eq!(
            session_registry::load("vptest-chatdefault", "lead", "claude")
                .sessions
                .len(),
            2,
            "既存 registry は初回 gate の外 = 上書き・再初期化されない"
        );
        assert_eq!(
            pool.root_mode(&addr),
            SessionMode::Gui,
            "root の mode も無傷"
        );
    }

    #[test]
    fn chat_restart_clears_conversation_only_when_fresh() {
        let _state = crate::test_env::state_dir();

        let addr = LaneAddress::root("vp");
        let mut pool = LanePool::new();
        insert_chat_lane(&mut pool, &addr);

        let root_conv = || {
            crate::lane::session_registry::load("vp", "lead", "claude")
                .sessions
                .iter()
                .find(|s| s.key == 1)
                .and_then(|s| s.conversation.clone())
        };
        crate::lane::session_registry::set_conversation(
            "vp",
            "lead",
            "claude",
            1,
            Some("old-session-id"),
        )
        .expect("record conversation");

        pool.drop_root_entities(&addr);
        assert_eq!(
            root_conv().as_deref(),
            Some("old-session-id"),
            "restart は resume の矢印を保つ（intent を動かさない）"
        );

        pool.drop_root_entities(&addr);
        assert_eq!(
            root_conv().as_deref(),
            Some("old-session-id"),
            "restart は何度撃っても会話 id を動かさない（べき等）"
        );

        pool.reset_lane(&addr).expect("reset");
        assert_eq!(root_conv(), None, "Reset は resume の矢印を捨てる");
        assert_eq!(
            pool.root_mode(&addr),
            SessionMode::Gui,
            "Reset は会話を捨てるが**見え方（mode）は維持**する（doc 53 §12.8）。\
             registry file ごと消えると load の fallback が mode=Tui 固定なので、\
             ここで書き戻さないと chat lane の Reset が PTY を立ててしまう"
        );

        let info = pool.get(&addr).expect("lane");
        assert_eq!(info.pid, None);
        assert_eq!(info.state, LaneState::Running);
    }

    #[test]
    fn fresh_clear_wipes_stores_regardless_of_console_mode() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        crate::lane::session_registry::set_conversation("vp", "lead", "claude", 1, Some("old-id"))
            .expect("record conversation");
        LanePool::clear_fresh_lane_state(&addr, "claude", SessionMode::Tui).expect("clear");
        assert_eq!(
            crate::lane::session_registry::load("vp", "lead", "claude").sessions[0].conversation,
            None,
            "mode に依らず fresh 破棄で会話 id（registry）が消える"
        );
    }

    #[test]
    fn chat_fresh_restart_clears_all_sessions_and_registry() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        let mut pool = LanePool::new();
        insert_chat_lane(&mut pool, &addr);

        let k2 = pool
            .create_chat_session(&addr, Some("codex"), false)
            .expect("create session");
        assert_eq!(k2, 2);
        crate::lane::session_registry::set_conversation("vp", "lead", "claude", 1, Some("cc-id-1"))
            .expect("record #1");
        crate::lane::session_registry::set_conversation(
            "vp",
            "lead",
            "claude",
            2,
            Some("0199-codex-id"),
        )
        .expect("record #2");
        crate::conversation::replay_log::append(
            "vp",
            "lead#2",
            &crate::conversation::ConversationEvent::MessageChunk {
                text: "old codex reply".to_string(),
            },
        )
        .expect("replay log append #2");

        pool.reset_lane(&addr).expect("reset");

        assert!(
            crate::conversation::replay_log::load("vp", "lead#2").is_empty(),
            "副 session (#2) の replay 源も消える（残すと New Session なのに前会話が replay される）"
        );
        let reg = crate::lane::session_registry::load("vp", "lead", "claude");
        assert_eq!(reg.sessions.len(), 1, "registry は既定形（N=1）へ戻る");
        assert_eq!(reg.focused, 1);
        assert_eq!(reg.sessions[0].conversation, None, "#1 の会話 id も消える");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reset_wipes_term_replay_and_only_after_slots_are_dropped() {
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vp");
        let pool = std::sync::Arc::new(tokio::sync::RwLock::new(LanePool::new()));
        {
            let mut w = pool.write().await;
            insert_lane(&mut w, &addr, SessionMode::Tui);
            if let Some(info) = w.lanes.get_mut(&addr) {
                info.agent = "shell".to_string();
            }
        }
        session_registry::create("vp", "lead", "shell", "shell", SessionMode::Tui, false)
            .expect("非 root term session");

        let file_of = |session: SessionKey| {
            crate::daemon::pty_slot::replay_file_path_session(
                &addr.repo,
                crate::repo::agent_spawner::lane_label(&addr),
                session,
            )
        };
        let (root_file, mate_file) = (file_of(1), file_of(2));

        let (root_slot, _root_rx) =
            spawn_test_slot_with_replay("printf PRE_RESET_ROOT; cat", &root_file).await;
        let (mate_slot, _mate_rx) =
            spawn_test_slot_with_replay("printf PRE_RESET_MATE; cat", &mate_file).await;
        {
            let mut w = pool.write().await;
            w.insert_pty_slot(addr.clone(), Some(1), root_slot, _root_rx.resubscribe());
            w.insert_pty_slot(addr.clone(), Some(2), mate_slot, _mate_rx.resubscribe());
        }

        pool.write().await.reset_lane(&addr).expect("reset");
        reconcile_for_test(&pool, &addr).await;

        // 見るのは file の存在ではなく旧画面が残っていないか（立て直した root が同じ path に flush するのは正常）。
        let has = |path: &std::path::Path, needle: &str| {
            std::fs::read(path)
                .map(|b| String::from_utf8_lossy(&b).contains(needle))
                .unwrap_or(false)
        };
        assert!(
            !has(&root_file, "PRE_RESET_ROOT"),
            "root の旧画面が残っている（Reset 後 root は必ず key=1 = 同じ path を再利用する。\
             掃除が PtySlot::drop より前だと最終 flush で書き戻される）"
        );
        assert!(
            !has(&mate_file, "PRE_RESET_MATE"),
            "非 root の旧画面が残っている（Reset で採番が N=1 に戻り、次の session も key=2 になる）"
        );
    }

    #[test]
    fn switching_root_does_not_move_any_replay_file_identity() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        let mut pool = LanePool::new();
        insert_lane(&mut pool, &addr, SessionMode::Tui);
        let lane_label = crate::repo::agent_spawner::lane_label(&addr);
        let path_of = |session: SessionKey| {
            crate::daemon::pty_slot::replay_file_path_session(&addr.repo, lane_label, session)
        };

        session_registry::create("vp", "lead", "claude", "claude", SessionMode::Tui, false)
            .expect("非 root session");
        let (p1_before, p2_before) = (path_of(1), path_of(2));
        assert_ne!(p1_before, p2_before, "session ごとに別 file");

        pool.switch_root_session(&addr, 2).expect("root 付け替え");
        assert_eq!(session_registry::root("vp", "lead"), 2, "root が動いた");

        assert_eq!(
            path_of(1),
            p1_before,
            "旧 root(#1) の file は付け替え後も同じ（生存 slot が書き続ける先が変わらない）"
        );
        assert_eq!(
            path_of(2),
            p2_before,
            "新 root(#2) は自分の file を読む（旧 root の画面を seed しない）"
        );
        assert_ne!(path_of(1), path_of(2), "付け替え後も衝突しない");
    }

    #[tokio::test]
    async fn console_mode_guard_applies_only_to_focused_session() {
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vp");
        let mut pool = LanePool::new();
        insert_lane(&mut pool, &addr, SessionMode::Tui);
        let router = std::sync::Arc::new(crate::repo::topic_router::TopicRouter::new());

        let lane_label = crate::repo::agent_spawner::lane_label(&addr);
        let k = crate::lane::session_registry::create(
            &addr.repo,
            lane_label,
            "claude",
            "cursor",
            SessionMode::Gui,
            false,
        )
        .expect("create legacy session");

        let err = pool
            .ensure_chat_engine(&addr, None, &router)
            .expect_err("Tui mode の focused ensure は Err");
        assert!(
            err.to_string().contains("mode=gui が必要"),
            "focused は mode ガード: {err}"
        );

        let err = pool
            .ensure_chat_engine(&addr, Some(k), &router)
            .expect_err("legacy agent session の ensure は Err");
        assert!(
            err.to_string().contains("gui chat host を持ちません"),
            "非 focused は mode ガードを通過して能力防壁に到達する: {err}"
        );
    }

    #[test]
    fn resolve_chat_session_defaults_and_validates() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        let mut pool = LanePool::new();
        insert_chat_lane(&mut pool, &addr);

        let r = pool.resolve_chat_session(&addr, None).expect("resolve");
        assert_eq!((r.key, r.agent.as_str(), r.focused), (1, "claude", true));

        assert!(pool.resolve_chat_session(&addr, Some(9)).is_err());

        assert!(
            pool.create_chat_session(&addr, Some("nonsense"), true)
                .is_err()
        );

        let k = pool
            .create_chat_session(&addr, Some("codex"), true)
            .expect("create");
        let r = pool.resolve_chat_session(&addr, None).expect("resolve");
        assert_eq!((r.key, r.agent.as_str(), r.focused), (k, "codex", true));
        let r1 = pool
            .resolve_chat_session(&addr, Some(1))
            .expect("resolve #1");
        assert!(!r1.focused);
        assert_eq!(r1.agent, "claude");
    }

    #[test]
    fn remove_chat_session_drops_slot_and_conversation_ids() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        let mut pool = LanePool::new();
        insert_chat_lane(&mut pool, &addr);

        let k2 = pool
            .create_chat_session(&addr, Some("codex"), true)
            .expect("create #2");
        crate::lane::session_registry::set_conversation("vp", "lead", "claude", 1, Some("cc-id-1"))
            .expect("record #1");
        crate::lane::session_registry::set_conversation(
            "vp",
            "lead",
            "claude",
            2,
            Some("0199-codex-id"),
        )
        .expect("record #2");
        crate::conversation::replay_log::append(
            "vp",
            "lead#2",
            &crate::conversation::ConversationEvent::MessageChunk {
                text: "codex reply".to_string(),
            },
        )
        .expect("replay log append #2");
        let term_replay = crate::daemon::pty_slot::replay_file_path_session(&addr.repo, "lead", 2);
        std::fs::create_dir_all(term_replay.parent().expect("parent")).expect("mkdir");
        std::fs::write(&term_replay, b"old screen").expect("write term replay");

        let focused = pool.remove_session(&addr, k2).expect("remove #2");
        pool.discard_session_traces(&addr, k2);
        assert_eq!(focused, 1);
        let reg = crate::lane::session_registry::load("vp", "lead", "claude");
        assert!(
            reg.sessions.iter().all(|s| s.key != 2),
            "閉じた session (#2) は registry から消える = 会話 id も道連れ（doc 40 SSOT）"
        );
        assert!(
            !term_replay.exists(),
            "閉じた session の **term replay file** も破棄される（残すと孤児 file が溜まる。\
             team-b 10 回目 2026-07-25）: {term_replay:?}"
        );
        assert!(
            crate::conversation::replay_log::load("vp", "lead#2").is_empty(),
            "閉じた session の replay 源も破棄される（slot で会話が蘇る嘘を防ぐ）"
        );
        assert_eq!(
            reg.sessions
                .iter()
                .find(|s| s.key == 1)
                .and_then(|s| s.conversation.as_deref()),
            Some("cc-id-1"),
            "残る session (#1) の会話 id は無傷"
        );

        assert!(pool.remove_session(&addr, 1).is_err());
    }

    #[tokio::test]
    async fn boot_restores_non_root_term_slots() {
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vp");

        let lane_label = crate::repo::agent_spawner::lane_label(&addr);
        session_registry::set_root_mode("vp", lane_label, "claude", SessionMode::Gui)
            .expect("root を chat に");
        let term_key =
            session_registry::create("vp", lane_label, "claude", "shell", SessionMode::Tui, false)
                .expect("非 root term session");

        let pool = std::sync::Arc::new(tokio::sync::RwLock::new(LanePool::new()));
        {
            let mut w = pool.write().await;
            insert_chat_lane(&mut w, &addr);
        }
        let pumps = std::sync::Arc::new(tokio::sync::RwLock::new(Default::default()));
        let router = std::sync::Arc::new(crate::repo::topic_router::TopicRouter::new());
        crate::repo::lane::reconcile::reconcile_lane(&pool, &pumps, &router, &addr).await;

        let slots = pool.read().await.slot_sessions(&addr);
        assert!(
            slots.contains(&term_key),
            "非 root の term session に slot が立つ（無いと pane が空で無反応になる）: got={slots:?}"
        );
        assert!(
            !slots.contains(&1),
            "root=chat には PTY を立てない（1 会話 2 エンジンを作らない）"
        );
    }

    #[tokio::test]
    async fn remove_session_drops_pty_slot_too() {
        // PtySlot::spawn は reader task を立てるので tokio runtime が要る。
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vp");
        let pool = std::sync::Arc::new(tokio::sync::RwLock::new(LanePool::new()));
        {
            let mut w = pool.write().await;
            insert_chat_lane(&mut w, &addr);
        }

        let key = {
            let mut w = pool.write().await;
            let key = w
                .create_chat_session(&addr, Some("claude"), false)
                .expect("create session");
            let (slot, rx) = crate::daemon::pty_slot::PtySlot::spawn(
                &std::env::temp_dir().to_string_lossy(),
                "/bin/sh",
                &["-c".to_string(), "cat".to_string()],
                &[],
                80,
                24,
                None,
            )
            .expect("spawn slot");
            w.insert_pty_slot(addr.clone(), Some(key), slot, rx);
            assert!(
                w.slot_sessions(&addr).contains(&key),
                "前提: session に slot が居る"
            );
            key
        };

        pool.read()
            .await
            .remove_session(&addr, key)
            .expect("remove");
        reconcile_for_test(&pool, &addr).await;

        assert!(
            !pool.read().await.slot_sessions(&addr).contains(&key),
            "session を閉じたら PtySlot も畳まれる（孤児 PTY を残さない）"
        );
    }

    #[test]
    fn list_chat_sessions_joins_registry_and_conversations() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        let mut pool = LanePool::new();
        insert_chat_lane(&mut pool, &addr);

        pool.create_chat_session(&addr, Some("codex"), false)
            .expect("create");
        crate::lane::session_registry::set_conversation("vp", "lead", "claude", 1, Some("cc-id-1"))
            .expect("record");

        let sessions = pool.list_chat_sessions(&addr).expect("list");
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].key, 1);
        assert_eq!(sessions[0].engine_session_id.as_deref(), Some("cc-id-1"));
        assert!(sessions[0].focused);
        assert!(!sessions[0].live, "engine 未 spawn は live=false");
        assert_eq!(sessions[1].key, 2);
        assert_eq!(sessions[1].agent, "codex");
        assert_eq!(
            sessions[1].engine_session_id, None,
            "Draft session は会話 id を持たない（doc 38 §1.1）"
        );
    }

    #[test]
    fn switch_root_validates_engine_and_moves_root() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::root("vp");
        let mut pool = LanePool::new();
        insert_lane(&mut pool, &addr, SessionMode::Tui);

        session_registry::create("vp", "lead", "claude", "claude", SessionMode::Gui, false)
            .expect("create #2");
        pool.switch_root_session(&addr, 2)
            .expect("同 engine への切替は通る");
        let reg = session_registry::load("vp", "lead", "claude");
        assert_eq!(reg.root, 2);
        assert_eq!(reg.focused, 2);

        session_registry::create("vp", "lead", "claude", "codex", SessionMode::Gui, false)
            .expect("create #3");
        pool.switch_root_session(&addr, 3)
            .expect("cross-engine（codex）への切替は P4 で通る");
        let reg = session_registry::load("vp", "lead", "claude");
        assert_eq!(reg.root, 3, "root は codex session #3 へ");
        assert_eq!(reg.focused, 3);

        session_registry::create("vp", "lead", "claude", "cursor", SessionMode::Gui, false)
            .expect("create #4");
        let err = pool
            .switch_root_session(&addr, 4)
            .expect_err("未知 engine は拒否");
        assert!(err.to_string().contains("engine が未知"), "err={err}");

        assert!(pool.switch_root_session(&addr, 99).is_err());

        let chat = LaneAddress::sub("vp", "chatty");
        insert_chat_lane(&mut pool, &chat);
        session_registry::create("vp", "chatty", "claude", "claude", SessionMode::Gui, false)
            .expect("chatty に #2 を作る");
        pool.switch_root_session(&chat, 2)
            .expect("root=chat でも engine を持つ session への付け替えは通る");
        assert_eq!(
            session_registry::root("vp", "chatty"),
            2,
            "root が移っている"
        );
    }

    #[test]
    fn moving_root_updates_the_restart_predicate() {
        let _state = crate::test_env::state_dir();
        let addr = LaneAddress::sub("vp", "proj");
        let mut pool = LanePool::new();

        insert_chat_lane(&mut pool, &addr);
        assert_eq!(pool.root_mode(&addr), SessionMode::Gui);
        session_registry::create("vp", "proj", "claude", "claude", SessionMode::Tui, false)
            .expect("非 root tui session");

        pool.switch_root_session(&addr, 2)
            .expect("root=chat から tui session への付け替え");
        assert_eq!(
            pool.root_mode(&addr),
            SessionMode::Tui,
            "root が tui に移ったら述語も Tui（Chat のままだと PTY が立たない）"
        );

        session_registry::create("vp", "proj", "claude", "claude", SessionMode::Gui, false)
            .expect("chat session");
        pool.switch_root_session(&addr, 3)
            .expect("tui root から chat session への付け替え");
        assert_eq!(
            pool.root_mode(&addr),
            SessionMode::Gui,
            "root が chat に移ったら述語も Chat（Tui のままだと 1 会話 2 engine）"
        );

        pool.create_root_session(&addr, None)
            .expect("chat root からの New");
        assert_eq!(
            pool.root_mode(&addr),
            SessionMode::Gui,
            "新 root は既定レンズ（Chat）で立つ = 述語も Chat"
        );

        pool.create_root_session(&addr, Some("shell"))
            .expect("shell 指定の New");
        assert_eq!(
            pool.root_mode(&addr),
            SessionMode::Tui,
            "shell の新 root は Tui（default_mode_for_agent の定義側）"
        );
    }

    #[test]
    fn canonical_round_trips_through_parse() {
        for addr in [LaneAddress::root("vp"), LaneAddress::sub("vp", "foo")] {
            let parsed =
                crate::repo::lane::parse_address(&addr.canonical()).expect("canonical は読める");
            assert_eq!(parsed, addr, "往復で同一に戻る");
        }
    }

    /// `LANE_SEGMENT` の pattern が束縛と解釈されると 3 分節が全部 `lane` の枝に吸われる。ここがその検出器。
    #[test]
    fn legacy_address_forms_are_still_accepted() {
        let expected = LaneAddress::sub("vp", "foo");
        for old in ["vp/foo", "vp/sub/foo", "vp/wing/foo"] {
            assert_eq!(
                crate::repo::lane::parse_address(old),
                Some(expected.clone()),
                "旧形 {old} が読めない"
            );
        }
        assert_eq!(
            crate::repo::lane::parse_address("vp/lead"),
            Some(LaneAddress::root("vp")),
            "旧 lead は開発起点へ"
        );
    }

    #[test]
    fn parse_address_normalizes_legacy_reserved_names_to_main() {
        let main = LaneAddress::root("vp");
        for old in [
            "vp/lead",
            "vp/lane/lead",
            "vp/sub/lead",
            "vp/conductor",
            "vp/lane/conductor",
        ] {
            assert_eq!(
                crate::repo::lane::parse_address(old),
                Some(main.clone()),
                "{old} が lead に正規化されない"
            );
        }
        assert_eq!(main.canonical(), "vp/lane/lead");
        assert_eq!(
            crate::repo::lane::parse_address("vp/lane/root-old"),
            Some(LaneAddress::new("vp", "root-old"))
        );
    }

    #[test]
    fn nudge_lock_is_stable_per_lane_and_distinct_across_lanes() {
        let pool = LanePool::new();
        let a = LaneAddress::root("proj-a");
        let b = LaneAddress::root("proj-b");

        let a1 = pool.nudge_lock_handle(&a).unwrap();
        let a2 = pool.nudge_lock_handle(&a).unwrap();
        let b1 = pool.nudge_lock_handle(&b).unwrap();

        assert!(
            std::sync::Arc::ptr_eq(&a1, &a2),
            "同一 lane は同じ nudge lock を共有すべき"
        );
        assert!(
            !std::sync::Arc::ptr_eq(&a1, &b1),
            "別 lane は別の nudge lock を持つべき"
        );
    }

    #[tokio::test]
    async fn nudge_lock_serializes_same_lane() {
        let pool = LanePool::new();
        let addr = LaneAddress::root("proj");
        let lock = pool.nudge_lock_handle(&addr).unwrap();

        let held = lock.lock().await;
        let second = pool.nudge_lock_handle(&addr).unwrap();
        assert!(
            second.try_lock().is_err(),
            "同一 lane の nudge は先行 critical section 完了まで待つべき"
        );
        drop(held);
        assert!(
            second.try_lock().is_ok(),
            "先行 nudge 完了後は次の nudge が進める"
        );
    }

    #[tokio::test]
    async fn lane_pool_with_main_pre_populates_one_lane() {
        // ⚠️ guard 必須: `with_root` は registry file が無ければ書くので、無いと開発機の実 state と並走 test を汚す。
        let _state = crate::test_env::state_dir_async().await;
        // with_root は PtySlot::spawn → spawn_blocking するので tokio runtime が要る。
        let pool = LanePool::with_root("vp", "/tmp");
        assert_eq!(pool.count(), 1);
        let lanes = pool.list();
        assert_eq!(lanes.len(), 1);
        assert!(lanes[0].address.is_root());
        assert_eq!(
            lanes[0].agent,
            crate::settings_file::default_lane_agent(),
            "新規 root は settings.kdl の default-lane に追随する"
        );
    }

    #[tokio::test]
    async fn with_root_first_boot_follows_default_agent_and_keeps_persisted_root() {
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vptest-rootagent");

        let pool = LanePool::with_root_agent("vptest-rootagent", "/tmp", "agy");
        assert_eq!(pool.get(&addr).expect("root 登録").agent, "agy");
        let root = session_registry::root_snapshot("vptest-rootagent", "lead").expect("永続");
        assert_eq!(root.agent, "agy", "初回の root session は既定 agent で作る");
        assert_eq!(root.mode, session_registry::default_mode_for_agent("agy"));
        drop(pool);

        let pool = LanePool::with_root_agent("vptest-rootagent", "/tmp", "codex");
        let root = session_registry::root_snapshot("vptest-rootagent", "lead").expect("永続");
        assert_eq!(
            root.agent, "agy",
            "既定を変えても永続済みの root は上書きしない"
        );
        assert_eq!(
            pool.get(&addr).expect("root 登録").agent,
            "agy",
            "lane の agent も永続済みの root に合わせる"
        );
    }

    #[tokio::test]
    async fn every_new_session_starts_from_its_engine_profile() {
        let _state = crate::test_env::state_dir_async().await;
        crate::settings_file::set_for_test(concat!(
            "engine-profiles {\n",
            "    profile engine=claude model=opus effort=high mode=plan\n",
            "    profile engine=agy model=gemini mode=accept-edits\n",
            "}\n",
        ));
        let repo = "vptest-profile";
        let addr = LaneAddress::root(repo);
        let mut pool = LanePool::with_root_agent(repo, "/tmp", "claude");
        let console = pool.create_console_session(&addr, Some("agy")).unwrap();
        let chat = pool
            .create_chat_session(&addr, Some("claude"), false)
            .unwrap();
        let root = pool.create_root_session(&addr, Some("agy")).unwrap();
        let shell = pool.create_console_session(&addr, Some("shell")).unwrap();
        let grok = pool
            .create_chat_session(&addr, Some("grok"), false)
            .unwrap();
        let state_of = |key: SessionKey| {
            let reg = session_registry::load(repo, "lead", "claude");
            let entry = reg.sessions.into_iter().find(|s| s.key == key).unwrap();
            (
                serde_json::to_value(entry.settings).unwrap(),
                entry.permission_mode,
            )
        };
        let claude = (
            serde_json::json!({"claude": {"model": "opus", "effort": "high"}}),
            Some("plan".to_string()),
        );
        let agy = (
            serde_json::json!({"agy": {"model": "gemini", "mode": "accept-edits"}}),
            None,
        );
        assert_eq!(state_of(1), claude, "初回の root");
        assert_eq!(state_of(chat), claude);
        assert_eq!(state_of(console), agy);
        assert_eq!(state_of(root), agy);
        for untouched in [shell, grok] {
            assert_eq!(state_of(untouched), (serde_json::Value::Null, None));
        }

        crate::settings_file::set_for_test(
            "engine-profiles {\n    profile engine=claude model=sonnet\n}\n",
        );
        assert_eq!(state_of(chat), claude, "既存の session は変えない");
        drop(LanePool::with_root_agent(repo, "/tmp", "claude"));
        assert_eq!(state_of(1), claude, "再起動でも上書きしない");
        pool.lanes.get_mut(&addr).unwrap().agent = "claude".into();
        pool.reset_lane(&addr).unwrap();
        assert_eq!(
            state_of(1),
            (serde_json::json!({"claude": {"model": "sonnet"}}), None),
            "Reset は新しい会話なので今の既定で始める"
        );
    }

    #[tokio::test]
    async fn reported_codex_spawn_failure_warns_without_error_body() {
        use tracing::instrument::WithSubscriber;
        let isolated = crate::test_env::state_dir_async().await;
        let state = crate::repo::state::build_test_app_state().await;
        let addr =
            crate::repo::state::insert_test_lane(&state, "startup-log", SessionMode::Gui).await;
        let mut pool = state.lane_pool.write().await;
        let key = pool
            .create_chat_session(&addr, Some("codex"), true)
            .unwrap();
        session_registry::set_conversation(
            "startup-log",
            "lead",
            "claude",
            key,
            Some("saved-thread"),
        )
        .unwrap();
        let mut lane = pool.get(&addr).unwrap().clone();
        lane.cwd = isolated
            .path()
            .join("absent-cwd")
            .to_string_lossy()
            .into_owned();
        pool.insert(lane);
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_max_level(tracing::Level::WARN)
            .with_writer(std::sync::Mutex::new(log.reopen().unwrap()))
            .finish();
        let error = pool
            .ensure_chat_engine_reported(&addr, Some(key), &state.topic_router)
            .with_subscriber(subscriber)
            .await
            .unwrap_err();
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(
            text.contains("chat engine spawn failed"),
            "missing warning: {text}"
        );
        assert!(
            text.contains("startup-log") && text.contains("saved-thread"),
            "missing context: {text}"
        );
        assert!(
            !text.contains(&error.to_string()),
            "raw error body must not be logged"
        );
    }

    #[tokio::test]
    async fn an_unsaved_root_still_runs_with_the_profile_mode() {
        let _state = crate::test_env::state_dir_async().await;
        crate::settings_file::set_for_test(
            "engine-profiles {\n    profile engine=claude mode=plan\n}\n",
        );
        let sessions = crate::config::vp_state_dir().join("conversation_sessions");
        std::fs::create_dir_all(sessions.parent().unwrap()).unwrap();
        std::fs::write(&sessions, "").unwrap();
        let addr = LaneAddress::root("vptest-unsaved");
        let pool = LanePool::with_root_agent("vptest-unsaved", "/tmp", "claude");
        let input = crate::repo::agent_spawner::build_agent_command(
            "claude",
            &addr,
            std::path::Path::new("/tmp"),
        )
        .initial_input
        .unwrap();
        assert!(input.contains("--permission-mode plan"), "{input}");

        std::fs::remove_file(&sessions).unwrap();
        session_registry::set_session_mode("vptest-unsaved", "lead", "claude", 1, SessionMode::Gui)
            .unwrap();
        assert_eq!(
            pool.resolve_chat_session(&addr, None)
                .unwrap()
                .permission_mode
                .as_deref(),
            Some("plan"),
            "後から台帳ができても権限の指定は残る"
        );
    }

    #[tokio::test]
    async fn with_root_leaves_unreadable_registry_untouched() {
        let _state = crate::test_env::state_dir_async().await;
        let path = crate::config::vp_state_dir()
            .join("conversation_sessions/vptest-rootbroken__lead.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();

        let pool = LanePool::with_root_agent("vptest-rootbroken", "/tmp", "agy");
        let addr = LaneAddress::root("vptest-rootbroken");
        assert_eq!(
            pool.get(&addr).expect("root 登録").agent,
            "agy",
            "読めなければ既定に倒す"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{ not json",
            "既存 file は初回扱いで書き換えない"
        );
    }

    #[test]
    fn legacy_address_string_normalizes() {
        assert_eq!(
            crate::repo::lane::parse_address("vp/sub/foo").unwrap(),
            LaneAddress::new("vp", "foo")
        );
        assert_eq!(
            crate::repo::lane::parse_address("vp/wing/foo").unwrap(),
            LaneAddress::new("vp", "foo")
        );
        assert_eq!(
            crate::repo::lane::parse_address("vp/lead").unwrap(),
            LaneAddress::root("vp")
        );
        assert_eq!(
            crate::repo::lane::parse_address("vp/foo").unwrap(),
            LaneAddress::new("vp", "foo")
        );
    }

    #[test]
    fn parse_address_main_and_sub() {
        let main = crate::repo::lane::parse_address("vp/lead").unwrap();
        assert_eq!(main, LaneAddress::root("vp"));

        let sub = crate::repo::lane::parse_address("vp/sub/foo").unwrap();
        assert_eq!(sub, LaneAddress::sub("vp", "foo"));

        let main2 = crate::repo::lane::parse_address("vantage-point/lead").unwrap();
        assert_eq!(main2, LaneAddress::root("vantage-point"));

        assert_eq!(
            crate::repo::lane::parse_address("vp/foo").unwrap(),
            LaneAddress::new("vp", "foo")
        );

        assert!(crate::repo::lane::parse_address("vp").is_none());
        assert!(crate::repo::lane::parse_address("/lead").is_none());
        assert!(crate::repo::lane::parse_address("vp/").is_none());
        assert!(crate::repo::lane::parse_address("vp/sub/").is_none());
        assert!(crate::repo::lane::parse_address("vp/worker/foo").is_none());

        assert_eq!(
            crate::repo::lane::parse_address("vp/lead").unwrap(),
            LaneAddress::root("vp")
        );
        assert_eq!(
            crate::repo::lane::parse_address("vp/wing/bar").unwrap(),
            LaneAddress::sub("vp", "bar")
        );
    }

    #[cfg(unix)]
    fn spawn_test_slot(
        cmd: &str,
    ) -> (
        crate::daemon::pty_slot::PtySlot,
        tokio::sync::broadcast::Receiver<Vec<u8>>,
    ) {
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        crate::daemon::pty_slot::PtySlot::spawn(
            &cwd,
            "/bin/sh",
            &["-c".to_string(), cmd.to_string()],
            &[],
            80,
            24,
            None,
        )
        .expect("PTY spawn")
    }

    /// `replay_path` 付きの slot だけが Drop で file を書き戻すので、掃除の順序の検証はこの形でないと罠を検出できない。
    #[cfg(unix)]
    async fn spawn_test_slot_with_replay(
        cmd: &str,
        replay: &std::path::Path,
    ) -> (
        crate::daemon::pty_slot::PtySlot,
        tokio::sync::broadcast::Receiver<Vec<u8>>,
    ) {
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let (slot, mut rx) = crate::daemon::pty_slot::PtySlot::spawn(
            &cwd,
            "/bin/sh",
            &["-c".to_string(), cmd.to_string()],
            &[],
            80,
            24,
            Some(replay.to_path_buf()),
        )
        .expect("PTY spawn");
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await;
        (slot, rx)
    }

    #[cfg(unix)]
    async fn wait_until_slot_dead(pool: &LanePool, addr: &LaneAddress, key: SessionKey) {
        for _ in 0..60 {
            if pool
                .slot_inventory(addr)
                .iter()
                .any(|s| s.session == key && !s.alive)
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("slot が終了しない (session={key})");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn slots_coexist_per_session_and_stay_independent() {
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vp");
        let mut pool = LanePool::new();
        insert_lane(&mut pool, &addr, SessionMode::Tui);

        let (slot1, rx1) = spawn_test_slot("cat");
        pool.insert_pty_slot(addr.clone(), Some(1), slot1, rx1);
        let (slot2, rx2) = spawn_test_slot("cat");
        pool.insert_pty_slot(addr.clone(), Some(2), slot2, rx2);

        assert_eq!(
            pool.slot_sessions(&addr),
            vec![1, 2],
            "2 枚の slot が同居する（旧実装は 2 枚目が 1 枚目を replace していた）"
        );
        let inv = pool.slot_inventory(&addr);
        assert_eq!(inv.len(), 2);
        assert!(inv[0].root, "#1 は root（registry 不在 = root=1 の既定形）");
        assert!(!inv[1].root, "#2 は非 root");
        assert!(inv.iter().all(|s| s.alive && s.attached));
        assert_ne!(inv[0].pid, inv[1].pid, "別プロセスとして立っている");

        let (_replay1, mut out1) = pool.attach_output(&addr, Some(1)).expect("attach #1");
        let (_replay2, mut out2) = pool.attach_output(&addr, Some(2)).expect("attach #2");

        pool.write_to_lane(&addr, Some(1), b"vp-slot-one\n")
            .expect("write #1");
        let got = tokio::time::timeout(std::time::Duration::from_secs(5), out1.recv())
            .await
            .expect("#1 の出力が来ない (timeout)")
            .expect("#1 broadcast closed");
        assert!(
            String::from_utf8_lossy(&got).contains("vp-slot-one"),
            "書いた slot の出力に現れる: {:?}",
            String::from_utf8_lossy(&got)
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), out2.recv())
                .await
                .is_err(),
            "書いていない slot には何も届かない（slot 間の独立）"
        );

        let mut captured = String::new();
        for _ in 0..60 {
            captured = pool.capture_lane(&addr, Some(1)).expect("capture #1");
            if captured.contains("vp-slot-one") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            captured.contains("vp-slot-one"),
            "#1 の Term grid に書いた文字が乗る: {captured:?}"
        );
        assert!(
            !pool
                .capture_lane(&addr, Some(2))
                .expect("capture #2")
                .contains("vp-slot-one"),
            "#2 の Term grid には混ざらない（term_attaches も session key で割れている）"
        );

        assert!(
            pool.capture_lane(&addr, None)
                .expect("capture root")
                .contains("vp-slot-one"),
            "session 省略は root（#1）の画面"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn same_session_cannot_hold_both_pty_slot_and_chat_engine() {
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vp");
        let mut pool = LanePool::new();
        insert_lane(&mut pool, &addr, SessionMode::Gui);
        let lane_label = crate::repo::agent_spawner::lane_label(&addr);
        session_registry::set_root_mode(&addr.repo, lane_label, "claude", SessionMode::Gui)
            .expect("root の mode を chat に");
        let router = std::sync::Arc::new(crate::repo::topic_router::TopicRouter::new());

        let k2 = session_registry::create(
            &addr.repo,
            lane_label,
            "claude",
            "cursor",
            SessionMode::Gui,
            false,
        )
        .expect("create #2");

        let (slot, rx) = spawn_test_slot("cat");
        pool.insert_pty_slot(addr.clone(), Some(1), slot, rx);

        let err = pool
            .ensure_chat_engine(&addr, Some(1), &router)
            .expect_err("同一 session の chat engine は拒否される");
        assert!(
            err.to_string().contains("同一 session に PTY slot"),
            "法の番人が session 粒度で弾く: {err}"
        );

        let err = pool
            .ensure_chat_engine(&addr, Some(k2), &router)
            .expect_err("legacy agent は engine を持てない");
        assert!(
            err.to_string().contains("gui chat host を持ちません"),
            "他 session は PTY 排他を通過して能力防壁に到達する: {err}"
        );

        let (slot2, rx2) = spawn_test_slot("cat");
        pool.insert_pty_slot(addr.clone(), Some(k2), slot2, rx2);
        let err = pool
            .ensure_chat_engine(&addr, Some(k2), &router)
            .expect_err("slot を持つ session は非 focused でも拒否");
        assert!(
            err.to_string().contains("同一 session に PTY slot"),
            "非 focused でも同一 session の同居は禁じる: {err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_root_slot_death_marks_lane_dead() {
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vp");
        let mut pool = LanePool::new();
        insert_lane(&mut pool, &addr, SessionMode::Tui);

        let (slot1, rx1) = spawn_test_slot("cat");
        pool.insert_pty_slot(addr.clone(), Some(1), slot1, rx1);
        let (slot2, rx2) = spawn_test_slot("exit 0");
        pool.insert_pty_slot(addr.clone(), Some(2), slot2, rx2);
        wait_until_slot_dead(&pool, &addr, 2).await;

        assert_eq!(
            pool.detect_and_mark_dead(),
            0,
            "非 root slot の死では lane state を動かさない"
        );
        assert_eq!(
            pool.get(&addr).expect("lane").state,
            LaneState::Running,
            "lane は Running のまま（root は生きている）"
        );
        assert_eq!(
            pool.slot_sessions(&addr),
            vec![1],
            "死んだ slot だけが畳まれる"
        );
        assert!(
            pool.capture_lane(&addr, Some(2)).is_none(),
            "双子（TermAttach）も一緒に消える = Dead slot の凍結画面が残らない"
        );

        let (dying, rx) = spawn_test_slot("exit 0");
        pool.insert_pty_slot(addr.clone(), Some(1), dying, rx);
        wait_until_slot_dead(&pool, &addr, 1).await;
        assert_eq!(
            pool.detect_and_mark_dead(),
            1,
            "root slot の死は lane の死（従来どおり）"
        );
        assert_eq!(pool.get(&addr).expect("lane").state, LaneState::Dead);
        assert!(pool.slot_sessions(&addr).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resize_before_slot_registration_is_applied_on_insert() {
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vp");
        let mut pool = LanePool::new();
        insert_lane(&mut pool, &addr, SessionMode::Tui);

        pool.resize_lane(&addr, Some(7), 44, 36)
            .expect("slot 未登録の resize は Ok（intent を預かる）");

        let (slot, rx) = spawn_test_slot("cat");
        pool.insert_pty_slot(addr.clone(), Some(7), slot, rx);

        // ⚠️ 見るのは PTY の実 winsize（`desired_size` だけ見ると適用を外しても緑のまま）。
        let actual = pool
            .pty_slots
            .get(&addr)
            .and_then(|m| m.get(&7))
            .expect("slot が登録されている")
            .lock()
            .expect("PtySlot lock")
            .size()
            .expect("winsize 取得");
        assert_eq!(
            actual,
            (44, 36),
            "登録前に届いた resize が PTY に適用されていない（spawn 既定のまま取り残された）"
        );

        pool.remove(&addr);
        assert!(
            !pool
                .desired_size
                .lock()
                .expect("desired_size lock")
                .contains_key(&addr),
            "lane 消滅後も desired_size に entry が残っている"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remove_lane_drops_every_session_slot_and_twin() {
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vp");
        let mut pool = LanePool::new();
        insert_lane(&mut pool, &addr, SessionMode::Tui);
        for key in [1, 2, 3] {
            let (slot, rx) = spawn_test_slot("cat");
            pool.insert_pty_slot(addr.clone(), Some(key), slot, rx);
        }
        assert_eq!(pool.slot_sessions(&addr), vec![1, 2, 3]);

        pool.remove(&addr);

        assert!(
            !pool.pty_slots.contains_key(&addr),
            "pty_slots に lane の entry が残らない"
        );
        assert!(
            !pool.term_attaches.contains_key(&addr),
            "双子の term_attaches にも残らない（片側だけ消すと凍結画面が生き残る）"
        );
        assert!(pool.slot_sessions(&addr).is_empty());
        assert!(pool.get(&addr).is_none());
    }

    /// lane の agent を `"shell"` にするのは、restart が実 spawn を伴い `"claude"` だと login shell に type-ahead 注入するため。
    #[cfg(unix)]
    #[tokio::test]
    async fn resume_restart_respawns_root_slot_only() {
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vp");
        let pool = std::sync::Arc::new(tokio::sync::RwLock::new(LanePool::new()));
        {
            let mut w = pool.write().await;
            insert_lane(&mut w, &addr, SessionMode::Tui);
            if let Some(info) = w.lanes.get_mut(&addr) {
                info.agent = "shell".to_string();
            }
            session_registry::create("vp", "lead", "shell", "shell", SessionMode::Tui, false)
                .expect("同居人 #2");
            for key in [1, 2] {
                let (slot, rx) = spawn_test_slot("cat");
                w.insert_pty_slot(addr.clone(), Some(key), slot, rx);
            }
        }
        let pid_of = |pool: &LanePool, key: SessionKey| {
            pool.slot_inventory(&addr)
                .into_iter()
                .find(|s| s.session == key)
                .map(|s| s.pid)
        };
        let (root_before, mate_before) = {
            let r = pool.read().await;
            (pid_of(&r, 1), pid_of(&r, 2))
        };

        pool.write().await.drop_root_entities(&addr);
        reconcile_for_test(&pool, &addr).await;

        let pool_r = pool.read().await;
        assert_eq!(
            pool_r.slot_sessions(&addr),
            vec![1, 2],
            "同居人（#2）は restart を生き延びる"
        );
        assert_ne!(
            pid_of(&pool_r, 1),
            root_before,
            "root(#1) の slot は張り替わる"
        );
        assert_eq!(
            pid_of(&pool_r, 2),
            mate_before,
            "非 root(#2) の slot はそのまま（別の住人の restart に巻き込まれない）"
        );
        assert!(
            pool_r.capture_lane(&addr, Some(2)).is_some(),
            "双子（TermAttach）も #2 のぶんは残る"
        );
    }

    /// ⚠️ `ClaudeHost::spawn` の option probe は process 内 OnceLock に cache されるが、cat の出力は判定文言を含まないので本物と同じ `true` に落ちる。
    #[cfg(unix)]
    fn insert_fake_chat_engine(pool: &mut LanePool, addr: &LaneAddress, key: SessionKey) {
        let host = crate::conversation::ClaudeHost::spawn(crate::conversation::ClaudeHostConfig {
            cwd: std::env::temp_dir().to_string_lossy().to_string(),
            repo: addr.repo.clone(),
            lane: "fake-engine".to_string(),
            lane_label: "fake-engine".to_string(),
            session_key: key,
            resume_session_id: None,
            settings: Default::default(),
            permission_mode: None,
            claude_cli_path: Some("/bin/cat".to_string()),
        })
        .expect("偽 engine の spawn");
        pool.chat_engines.entry(addr.clone()).or_default().insert(
            key,
            crate::conversation::ChatEngineSlot {
                host: crate::conversation::ChatHost::Claude(Box::new(host)),
                pump: tokio::spawn(async {}),
                last_event_at: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                turn_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        );
    }

    // pump abort だけでは EngineExited は届かない。
    #[cfg(unix)]
    #[tokio::test]
    async fn sidebar_progress_follows_engine_teardown_and_lane_recreation() {
        use crate::conversation::{ConversationEvent, progress::ProgressPhase};
        let _env = crate::test_env::state_dir_async().await;
        for action in ["stop", "restart", "remove", "reset", "drop_by_key"] {
            let state = crate::repo::state::build_test_app_state().await;
            let addr =
                crate::repo::state::insert_test_lane(&state, "progress-teardown", SessionMode::Gui)
                    .await;
            let store = &state.topic_router.conversation_progress;
            let mut pool = state.lane_pool.write().await;
            insert_fake_chat_engine(&mut pool, &addr, 1);
            for key in [1, 2] {
                store.observe(
                    &addr.canonical(),
                    key,
                    &ConversationEvent::PermissionRequest {
                        request_id: format!("p{key}"),
                        tool_name: "Bash".into(),
                        input: serde_json::json!({}),
                        display_name: None,
                        description: None,
                        tool_use_id: None,
                        suggestions: Vec::new(),
                    },
                );
            }
            match action {
                "stop" => {
                    pool.drop_chat_engine(&addr, Some(1));
                }
                "restart" => pool.drop_root_entities(&addr),
                "drop_by_key" => {
                    pool.drop_chat_engine_by_key(&addr, 1);
                }
                "reset" => pool.reset_lane(&addr).unwrap(),
                "remove" => {
                    let info = pool.remove(&addr).unwrap();
                    pool.insert(info);
                }
                _ => unreachable!(),
            }
            if matches!(action, "remove" | "reset") {
                assert!(
                    store.view(&addr.canonical(), 1).is_none(),
                    "{action}: 新しい lane に持ち越さない"
                );
                assert!(store.view(&addr.canonical(), 2).is_none());
            } else {
                assert_eq!(
                    store.view(&addr.canonical(), 1).unwrap().phase,
                    ProgressPhase::Stopped,
                    "{action}"
                );
                assert_eq!(
                    store.view(&addr.canonical(), 2).unwrap().phase,
                    ProgressPhase::Requesting,
                    "兄弟は保持"
                );
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_activity_reads_chat_engine_last_event() {
        let addr = LaneAddress::sub("vp".to_string(), "act-test".to_string());
        let mut pool = LanePool::default();
        insert_fake_chat_engine(&mut pool, &addr, 1);
        assert!(
            pool.session_activity(&addr).is_empty(),
            "未活動（0）は entry なし"
        );
        pool.chat_engines[&addr][&1]
            .last_event_at
            .store(123_456, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(pool.session_activity(&addr).get(&1), Some(&123_456));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pty_last_output_at_bumps_on_output() {
        let (slot, mut rx) = spawn_test_slot("echo activity");
        tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("PTY 出力 timeout")
            .expect("PTY 出力");
        assert!(slot.last_output_at_ms().is_some());
    }

    #[test]
    fn idle_timeout_follows_the_settings_without_a_restart() {
        use std::sync::atomic::{AtomicU64, Ordering};
        assert_eq!(idle_teardown_after_minutes(), 15, "未設定の既定");
        set_idle_teardown_after_minutes(3);
        assert_eq!(idle_teardown_after_ms(), 3 * 60_000);
        set_idle_teardown_after_minutes(0);
        assert_eq!(idle_teardown_after_minutes(), 1, "0 を無効化と読ませない");
        set_idle_teardown_after_minutes(15);

        let cell = AtomicU64::new(0);
        let ms = load_or_init_idle_ms(&cell, || {
            cell.store(idle_minutes_to_ms(7), Ordering::Relaxed);
            15
        });
        assert_eq!(ms, 7 * 60_000, "読み込み中に保存された値が勝つ");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drop_idle_chat_engines_spares_busy_and_fresh() {
        use std::sync::atomic::Ordering;
        let addr = LaneAddress::sub("vp".to_string(), "idle-test".to_string());
        let mut pool = LanePool::default();
        for key in [1, 2, 3, 4] {
            insert_fake_chat_engine(&mut pool, &addr, key);
        }
        let now: u64 = 24 * 60 * 60_000;
        let slot = |p: &LanePool,
                    k: SessionKey|
         -> (
            std::sync::Arc<std::sync::atomic::AtomicU64>,
            std::sync::Arc<std::sync::atomic::AtomicBool>,
        ) {
            let s = &p.chat_engines[&addr][&k];
            (s.last_event_at.clone(), s.turn_active.clone())
        };
        let (a1, t1) = slot(&pool, 1);
        a1.store(now - idle_teardown_after_ms(), Ordering::Relaxed);
        t1.store(false, Ordering::Relaxed);
        let (a2, t2) = slot(&pool, 2);
        a2.store(now - 60 * 60_000, Ordering::Relaxed);
        t2.store(true, Ordering::Relaxed);
        let (a3, t3) = slot(&pool, 3);
        a3.store(now - 60_000, Ordering::Relaxed);
        t3.store(false, Ordering::Relaxed);
        let (a4, t4) = slot(&pool, 4);
        a4.store(0, Ordering::Relaxed);
        t4.store(false, Ordering::Relaxed);

        let dropped = pool.drop_idle_chat_engines(&addr, now);

        assert_eq!(dropped, vec![1], "暇 + 古い session だけが寝る");
        let alive: Vec<SessionKey> = {
            let mut v: Vec<_> = pool.chat_engines[&addr].keys().copied().collect();
            v.sort_unstable();
            v
        };
        assert_eq!(
            alive,
            vec![2, 3, 4],
            "働いている / 新しい / 未観測 は生き残る"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn submit_marks_turn_active_so_sweep_spares_it() {
        use std::sync::atomic::Ordering;
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vp");
        let mut pool = LanePool::new();
        insert_chat_lane(&mut pool, &addr);
        insert_fake_chat_engine(&mut pool, &addr, 1);
        let now: u64 = 24 * 60 * 60_000;
        let stale = |p: &LanePool| {
            let s = &p.chat_engines[&addr][&1];
            s.last_event_at
                .store(now - idle_teardown_after_ms(), Ordering::Relaxed);
            s.turn_active.store(false, Ordering::Relaxed);
        };

        stale(&pool);
        assert_eq!(
            pool.drop_idle_chat_engines(&addr, now),
            vec![1],
            "前提: 投入前なら sweep の対象"
        );

        insert_fake_chat_engine(&mut pool, &addr, 1);
        stale(&pool);
        let _ = pool.submit_chat(&addr, Some(1), "hello", &[]).await;

        assert!(
            pool.chat_engines[&addr][&1]
                .turn_active
                .load(Ordering::Relaxed),
            "投入で turn_active が立つこと"
        );
        assert!(
            pool.drop_idle_chat_engines(&addr, now).is_empty(),
            "投入直後の engine は活動時刻が古くても落とさない"
        );
    }

    #[tokio::test]
    async fn a_replayed_acp_engine_sleeps_only_when_its_turn_is_over() {
        use crate::conversation::acp_host::testing::{FakeAgent, Script};
        use std::sync::atomic::Ordering;
        let _state = crate::test_env::state_dir_async().await;
        for prompting in [false, true] {
            let addr = LaneAddress::root("vp");
            let mut pool = LanePool::new();
            insert_chat_lane(&mut pool, &addr);
            let (agent, connector) = FakeAgent::new(Script::default());
            let host = crate::conversation::AcpAgentHost::spawn_with(
                crate::conversation::AcpHostConfig {
                    engine: crate::conversation::AcpEngine::Agy,
                    cwd: std::env::temp_dir().to_string_lossy().to_string(),
                    repo: addr.repo.clone(),
                    lane: "fake-engine".into(),
                    lane_label: "fake-engine".into(),
                    session_key: 1,
                    session_id: None,
                    config_intent: Vec::new(),
                    additional_directories: Vec::new(),
                },
                connector,
            )
            .expect("偽の agy");
            let router = std::sync::Arc::new(crate::repo::topic_router::TopicRouter::new());
            let (_id, mut events) = router
                .subscribe("repo/conversation/data/vp~lane~lead/event")
                .await;
            let (last_event_at, turn_active) = crate::conversation::engine::fresh_activity();
            let pump = crate::repo::conversation_pump::spawn_recovering_conversation_pump(
                addr.canonical(),
                1,
                host.subscribe(),
                router,
                None,
                last_event_at.clone(),
                turn_active.clone(),
                None,
                host.take_replay_port(),
            );
            pool.insert_chat_engine_for_test(
                &addr,
                1,
                crate::conversation::ChatEngineSlot {
                    host: crate::conversation::ChatHost::Agy(host),
                    pump,
                    last_event_at: last_event_at.clone(),
                    turn_active: turn_active.clone(),
                },
            );
            if prompting {
                pool.submit_chat(&addr, Some(1), "hello", &[])
                    .await
                    .unwrap();
                agent.wait_for("session/prompt").await;
            } else {
                // 前の turn の終わりを見落とした pump も、replay の控えに合わせる。
                turn_active.store(true, Ordering::Relaxed);
            }
            pool.request_acp_replay(&addr, 1).unwrap();
            let in_flight = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    let (_, message) = events.recv().await.expect("router");
                    if let crate::protocol::RepoMessage::ConversationEvent {
                        event: crate::conversation::ConversationEvent::ReplayEnd { in_flight },
                        ..
                    } = message
                    {
                        return in_flight;
                    }
                }
            })
            .await
            .expect("ReplayEnd");
            assert_eq!(in_flight, prompting);
            // turn の状態は、列を配り終えた後に合わせる。
            let settled = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while turn_active.load(Ordering::Relaxed) != prompting {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            });
            settled.await.expect("turn の状態が控えに揃わない");
            let last = last_event_at.load(Ordering::Relaxed);
            assert!(last > 0);
            let idle = idle_teardown_after_ms();
            assert!(
                pool.drop_idle_chat_engines(&addr, last + idle - 1)
                    .is_empty()
            );
            assert_eq!(
                pool.drop_idle_chat_engines(&addr, last + idle),
                if prompting { vec![] } else { vec![1] },
                "prompting={prompting}"
            );
            if prompting {
                // replay の途中で来た発話は、pump が古い控えで「turn なし」に戻すことがある。
                turn_active.store(false, Ordering::Relaxed);
                assert!(pool.drop_idle_chat_engines(&addr, u64::MAX).is_empty());
            }
        }
    }

    #[tokio::test]
    async fn failed_respond_restores_turn_active() {
        use std::sync::atomic::Ordering;
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vp");
        let mut pool = LanePool::new();
        insert_chat_lane(&mut pool, &addr);
        let (_agent, connector) = crate::conversation::acp_host::testing::FakeAgent::new(
            crate::conversation::acp_host::testing::Script::default(),
        );
        let host = crate::conversation::AcpAgentHost::spawn_with(
            crate::conversation::AcpHostConfig {
                engine: crate::conversation::AcpEngine::Agy,
                cwd: std::env::temp_dir().to_string_lossy().to_string(),
                repo: addr.repo.clone(),
                lane: "fake-engine".into(),
                lane_label: "fake-engine".into(),
                session_key: 1,
                session_id: None,
                config_intent: Vec::new(),
                additional_directories: Vec::new(),
            },
            connector,
        )
        .expect("偽の agy");
        pool.chat_engines.entry(addr.clone()).or_default().insert(
            1,
            crate::conversation::ChatEngineSlot {
                host: crate::conversation::ChatHost::Agy(host),
                pump: tokio::spawn(async {}),
                last_event_at: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
                turn_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        );

        let result = pool
            .respond_permission_chat(
                &addr,
                Some(1),
                "acp-elicit-unknown",
                crate::conversation::PermissionDecision::Allow { answers: None },
            )
            .await;

        assert!(result.is_err(), "未知の request_id は Err");
        assert!(
            !pool.chat_engines[&addr][&1]
                .turn_active
                .load(Ordering::Relaxed),
            "届かなかった回答で turn_active を立てたままにしない"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn add_console_creates_a_session_and_reconcile_stands_it_up() {
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vp");
        let pool = std::sync::Arc::new(tokio::sync::RwLock::new(LanePool::new()));
        let root_pid = {
            let mut w = pool.write().await;
            insert_lane(&mut w, &addr, SessionMode::Tui);
            let (slot, rx) = spawn_test_slot("cat");
            w.insert_pty_slot(addr.clone(), Some(1), slot, rx);
            w.slot_inventory(&addr)[0].pid
        };

        let key = pool
            .read()
            .await
            .create_console_session(&addr, Some("shell"))
            .expect("session が採番される");
        assert_eq!(
            key, 2,
            "新しい session が採番される（既存の再利用ではない）"
        );
        let r = reconcile_for_test(&pool, &addr).await;
        assert_eq!(r.spawned, 1, "reconcile が新 session の slot を 1 枚立てる");

        let pool_r = pool.read().await;
        let inv = pool_r.slot_inventory(&addr);
        assert_eq!(inv.len(), 2, "`vp lane slots` に 2 枚出る: {inv:?}");
        assert_eq!(inv[1].session, 2);
        assert!(inv[1].alive, "立てた console は生きている");
        assert!(
            inv[1].attached,
            "双子（TermAttach）も張られている = capture できる"
        );
        assert!(!inv[1].root, "同居人であって lane の代表ではない");
        assert_eq!(inv[0].pid, root_pid, "root slot は張り替えられていない");
        assert!(
            pool_r.capture_lane(&addr, Some(2)).is_some(),
            "`vp lane capture --session 2` で読める"
        );

        let reg = session_registry::load("vp", "lead", "claude");
        assert_eq!(reg.root, 1, "root は動かない（mailbox の主は root のまま）");
        assert_eq!(
            reg.focused, 1,
            "focused も動かない（chat 動詞の宛先を奪わない）"
        );
        let entry = reg
            .sessions
            .iter()
            .find(|s| s.key == key)
            .expect("registry に新 session");
        assert_eq!(entry.mode, SessionMode::Tui, "console なので tui");
        assert_eq!(entry.agent, "shell", "明示した engine で立つ");
        assert_eq!(
            pool_r.get(&addr).expect("lane").state,
            LaneState::Running,
            "lane の state は代表（root）のもの — 同居人の追加で動かない"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reconcile_keeps_at_most_one_engine_per_session() {
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vp");
        let pool = std::sync::Arc::new(tokio::sync::RwLock::new(LanePool::new()));

        let k2 = {
            let mut w = pool.write().await;
            insert_lane(&mut w, &addr, SessionMode::Tui);
            let k2 =
                session_registry::create("vp", "lead", "claude", "shell", SessionMode::Tui, false)
                    .expect("create #2");
            insert_fake_chat_engine(&mut w, &addr, k2);
            let (slot, rx) = spawn_test_slot("cat");
            w.insert_pty_slot(addr.clone(), Some(1), slot, rx);
            k2
        };

        reconcile_for_test(&pool, &addr).await;
        {
            let w = pool.read().await;
            assert!(
                w.slot_sessions(&addr).contains(&k2),
                "mode=Tui なので console が立つ"
            );
            assert!(
                !w.chat_engine_sessions(&addr).contains(&k2),
                "同じ session の chat engine は畳まれる（1 会話 2 エンジンを残さない）"
            );
        }

        let k3 = {
            let mut w = pool.write().await;
            let k3 =
                session_registry::create("vp", "lead", "claude", "claude", SessionMode::Gui, false)
                    .expect("create #3");
            let (slot, rx) = spawn_test_slot("cat");
            w.insert_pty_slot(addr.clone(), Some(k3), slot, rx);
            k3
        };
        reconcile_for_test(&pool, &addr).await;
        let w = pool.read().await;
        assert!(
            !w.slot_sessions(&addr).contains(&k3),
            "mode=Chat の session に PTY は残らない"
        );
        assert!(
            w.slot_sessions(&addr).contains(&1),
            "隣の pane（root の console）は触られない"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn add_console_rejects_unknown_engine_and_keeps_intent_until_reconcile() {
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vp");
        let pool = std::sync::Arc::new(tokio::sync::RwLock::new(LanePool::new()));
        {
            let mut w = pool.write().await;
            insert_lane(&mut w, &addr, SessionMode::Tui);
        }

        let err = pool
            .read()
            .await
            .create_console_session(&addr, Some("opus-xhigh"))
            .expect_err("未知 agent は拒否");
        assert!(
            err.to_string().contains("engine が未知"),
            "行き止まりの console を作らない: {err}"
        );
        assert_eq!(
            session_registry::load("vp", "lead", "claude")
                .sessions
                .len(),
            1,
            "弾いた入力で session を採番しない"
        );

        let key = pool
            .read()
            .await
            .create_console_session(&addr, Some("shell"))
            .expect("session 採番");
        {
            let w = pool.read().await;
            assert!(
                !w.slot_sessions(&addr).contains(&key),
                "動詞は実体を立てない（立てるのは reconcile）"
            );
        }
        assert!(
            session_registry::load("vp", "lead", "claude")
                .sessions
                .iter()
                .any(|s| s.key == key),
            "intent は残っている = 次の契機で立ち上がれる（巻き戻さない）"
        );

        reconcile_for_test(&pool, &addr).await;
        assert!(
            pool.read().await.slot_sessions(&addr).contains(&key),
            "reconcile が intent に追いつかせる"
        );
    }

    #[test]
    fn reset_always_leaves_a_registry_file_for_both_modes() {
        let _state = crate::test_env::state_dir();
        for mode in [SessionMode::Tui, SessionMode::Gui] {
            let addr = LaneAddress::root("vp");
            let mut pool = LanePool::new();
            insert_lane(&mut pool, &addr, mode);
            session_registry::set_conversation("vp", "lead", "claude", 1, Some("old-id"))
                .expect("record conversation");

            pool.reset_lane(&addr).expect("reset");

            assert!(
                session_registry::exists("vp", "lead"),
                "Reset の後 registry file が存在する（不在だと観測者によって型が変わる）: mode={mode:?}"
            );
            let reg = session_registry::load("vp", "lead", "claude");
            assert_eq!(reg.sessions.len(), 1, "既定形（N=1）へ: mode={mode:?}");
            assert_eq!(
                reg.sessions[0].mode, mode,
                "見え方は維持される: mode={mode:?}"
            );
            assert_eq!(
                reg.sessions[0].conversation, None,
                "会話は捨てる: mode={mode:?}"
            );
            session_registry::clear("vp", "lead").expect("cleanup");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn root_change_adds_panes_but_never_replaces_them() {
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vp");
        let pool = std::sync::Arc::new(tokio::sync::RwLock::new(LanePool::new()));
        {
            let mut w = pool.write().await;
            insert_lane(&mut w, &addr, SessionMode::Tui);
            session_registry::create("vp", "lead", "claude", "codex", SessionMode::Tui, false)
                .expect("create #2");
            for key in [1, 2] {
                let (slot, rx) = spawn_test_slot("cat");
                w.insert_pty_slot(addr.clone(), Some(key), slot, rx);
            }
        }
        let pids = |pool: &LanePool| -> Vec<(SessionKey, u32)> { pool.slot_pids(&addr) };
        let before = pids(&*pool.read().await);
        assert_eq!(before.len(), 2, "前提: console が 2 枚");

        pool.read()
            .await
            .switch_root_session(&addr, 2)
            .expect("switch root");
        let r = reconcile_for_test(&pool, &addr).await;
        assert_eq!(
            (r.spawned, r.dropped_slots),
            (0, 0),
            "Switch root は実体を動かさない（旧実装は root slot を張り替えていた）"
        );
        assert_eq!(
            pids(&*pool.read().await),
            before,
            "どの pane の pid も動かない"
        );
        assert_eq!(
            session_registry::load("vp", "lead", "claude").root,
            2,
            "代表だけが動く"
        );

        let key = pool
            .read()
            .await
            .create_root_session(&addr, Some("shell"))
            .expect("new root");
        assert_eq!(key, 3);
        reconcile_for_test(&pool, &addr).await;
        let after = pids(&*pool.read().await);
        assert!(
            after.iter().any(|(k, _)| *k == 3),
            "新 root の console が立つ: {after:?}"
        );
        for (k, pid) in &before {
            assert!(
                after.contains(&(*k, *pid)),
                "旧 pane (#{k}) が pid ごと残る（代表の変更で会話を捨てない）: {after:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reset_restart_drops_every_slot() {
        let _state = crate::test_env::state_dir_async().await;
        let addr = LaneAddress::root("vp");
        let pool = std::sync::Arc::new(tokio::sync::RwLock::new(LanePool::new()));
        {
            let mut w = pool.write().await;
            insert_chat_lane(&mut w, &addr);
            session_registry::create("vp", "lead", "claude", "codex", SessionMode::Gui, false)
                .expect("create #2");
            for key in [1, 2] {
                let (slot, rx) = spawn_test_slot("cat");
                w.insert_pty_slot(addr.clone(), Some(key), slot, rx);
            }
        }

        pool.write().await.reset_lane(&addr).expect("reset");
        reconcile_for_test(&pool, &addr).await;

        let pool_r = pool.read().await;
        assert!(
            pool_r.slot_sessions(&addr).is_empty(),
            "Reset は registry を N=1 に戻すので全 slot を畳む（orphan slot を残さない）"
        );
        assert!(!pool_r.term_attaches.contains_key(&addr), "双子も残らない");
        assert_eq!(
            session_registry::load("vp", "lead", "claude")
                .sessions
                .len(),
            1,
            "registry も既定形へ（slot を畳む根拠）"
        );
    }
}
