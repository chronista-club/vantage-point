//! Lanes sidebar panel (Wave 2-B full implementation):
//! - `+ Repo` folder picker trigger (`repo:add`)
//! - Repo accordion with status dot, ↑/↓ reorder (`process:reorder`), Start/Stop/Restart/Remove,
//!   and inline `+ Sub` sub-lane creation form (`CreoInput` + `CreoSelect` → `lane:add_sub`)
//! - Lane rows with `flow_state` badge, git meta, `now` line, Restart/Delete,
//!   inline `LocalUrls` probe dots & browser launch (`local_urls:request`),
//!   and expandable inline Wire Inbox (`wire:fetch` + `wire:ack`)

use std::collections::{HashMap, HashSet};

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, CreoInput, CreoListGap, CreoPill, CreoPillSize, CreoPillVariant, CreoScrollList,
    CreoSelect, CreoSurface, PresenceDot, PresenceState, SurfaceElevation, SurfacePadding,
    logical_px, readable_brand_text, to_hsla, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement, Role,
    SharedString, StatefulInteractiveElement, Styled, Window, div,
};

use super::VpShell;
use super::editor_host::EditorMetrics;
use crate::daemon_wire::LaneInfo;
use crate::generated::sidebar_ipc::LocalUrlsResult;
use crate::pane::{RepoPaneState, SidebarState};

const FALLBACK_AGENTS: &[&str] = &["claude", "codex", "agy", "grok"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WireInboxMessage {
    pub(crate) id: String,
    pub(crate) from: String,
    pub(crate) to: Vec<String>,
    pub(crate) kind: String,
    pub(crate) category: String,
    pub(crate) preview: String,
    pub(crate) inbound: bool,
    pub(crate) acked: bool,
}

impl WireInboxMessage {
    pub(crate) fn needs_ack(&self) -> bool {
        self.inbound && !self.acked && self.category == "command"
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WireInboxSnapshot {
    pub(crate) agent: String,
    pub(crate) unread: usize,
    pub(crate) messages: Vec<WireInboxMessage>,
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalUrlEntryView {
    pub(crate) id: String,
    pub(crate) label: String,
    pub(crate) url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalUrlProbeView {
    pub(crate) state: String,
    pub(crate) message: Option<String>,
}

#[derive(Debug, Clone)]
enum LocalUrlReqMeta {
    Load {
        repo_path: String,
        address: String,
        load_gen: u64,
    },
    Probe {
        repo_path: String,
        address: String,
        entry_id: String,
        load_gen: u64,
    },
    Open {
        repo_path: String,
        address: String,
    },
}

pub(crate) struct LanesPanelState {
    pub(crate) add_sub_repo: Option<String>,
    pub(crate) add_sub_slug: Entity<CreoInput>,
    pub(crate) add_sub_branch: Entity<CreoInput>,
    pub(crate) add_sub_agent: String,
    pub(crate) add_sub_pending: bool,
    pub(crate) add_sub_error: Option<String>,
    pub(crate) confirm_delete_repo: Option<String>,
    pub(crate) confirm_delete_lane: Option<(String, String)>,
    pub(crate) open_wire_lane: Option<(String, String)>,
    /// Wire broker addresses (`agent@<repo>/<lane>`) are globally keyed by `address`.
    pub(crate) wire_loading: HashSet<String>,
    pub(crate) wire_histories: HashMap<String, WireInboxSnapshot>,
    pub(crate) wire_expanded_msgs: HashSet<String>,
    pub(crate) open_links_lane: Option<(String, String)>,
    pub(crate) local_urls_by_lane: HashMap<(String, String), Vec<LocalUrlEntryView>>,
    pub(crate) local_url_probes: HashMap<(String, String, String), LocalUrlProbeView>,
    pub(crate) local_url_errors: HashMap<(String, String), String>,
    pub(crate) local_url_loading: HashSet<(String, String)>,
    local_url_load_gen: HashMap<(String, String), u64>,
    pending_local_url_reqs: HashMap<String, LocalUrlReqMeta>,
    next_local_url_req: u64,
}

impl LanesPanelState {
    pub(crate) fn new(cx: &mut Context<VpShell>) -> Self {
        let weak_slug = cx.weak_entity();
        let add_sub_slug = cx.new(|cx| {
            CreoInput::new("sub-lane slug（例: fix-auth）", cx).on_submit(
                move |_text, window, cx| {
                    let weak = weak_slug.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |shell, cx| {
                            submit_add_sub(shell, window, cx);
                        });
                    });
                },
            )
        });
        let weak_branch = cx.weak_entity();
        let add_sub_branch = cx.new(|cx| {
            CreoInput::new("branch（省略可）", cx).on_submit(move |_text, window, cx| {
                let weak = weak_branch.clone();
                window.defer(cx, move |window, cx| {
                    let _ = weak.update(cx, |shell, cx| {
                        submit_add_sub(shell, window, cx);
                    });
                });
            })
        });
        Self {
            add_sub_repo: None,
            add_sub_slug,
            add_sub_branch,
            add_sub_agent: String::new(),
            add_sub_pending: false,
            add_sub_error: None,
            confirm_delete_repo: None,
            confirm_delete_lane: None,
            open_wire_lane: None,
            wire_loading: HashSet::new(),
            wire_histories: HashMap::new(),
            wire_expanded_msgs: HashSet::new(),
            open_links_lane: None,
            local_urls_by_lane: HashMap::new(),
            local_url_probes: HashMap::new(),
            local_url_errors: HashMap::new(),
            local_url_loading: HashSet::new(),
            local_url_load_gen: HashMap::new(),
            pending_local_url_reqs: HashMap::new(),
            next_local_url_req: 1,
        }
    }

    pub(crate) fn clear_confirmations(&mut self) {
        self.confirm_delete_repo = None;
        self.confirm_delete_lane = None;
    }

    pub(crate) fn on_wire_history_result(
        &mut self,
        address: &str,
        payload: &serde_json::Value,
    ) -> Option<usize> {
        self.wire_loading.remove(address);
        let snap = parse_wire_inbox_payload(payload);
        let unread = snap.error.is_none().then_some(snap.unread);
        self.wire_histories.insert(address.to_string(), snap);
        unread
    }

    /// Handle incoming `LocalUrlsResult` and return any follow-up probe IPC JSON payloads to send.
    pub(crate) fn on_local_urls_result(&mut self, result: &LocalUrlsResult) -> Vec<String> {
        let Some(meta) = self.pending_local_url_reqs.remove(&result.req) else {
            return Vec::new();
        };
        let mut follow_ups = Vec::new();
        match meta {
            LocalUrlReqMeta::Load {
                repo_path,
                address,
                load_gen,
            } => {
                let lane_key = (repo_path.clone(), address.clone());
                let latest_gen = self.local_url_load_gen.get(&lane_key).copied().unwrap_or(0);
                if load_gen != latest_gen {
                    return follow_ups;
                }
                self.local_url_loading.remove(&lane_key);
                if let Some(err) = result.error.as_deref() {
                    self.local_url_errors.insert(lane_key, err.to_string());
                    return follow_ups;
                }
                self.local_url_errors.remove(&lane_key);
                let entries = parse_local_urls_entries(&result.payload);
                self.local_url_probes
                    .retain(|(rp, addr, _), _| rp != &repo_path || addr != &address);
                for entry in &entries {
                    let req = self.alloc_local_url_req(LocalUrlReqMeta::Probe {
                        repo_path: repo_path.clone(),
                        address: address.clone(),
                        entry_id: entry.id.clone(),
                        load_gen,
                    });
                    follow_ups.push(
                        serde_json::json!({
                            "t": "local_urls:request",
                            "req": req,
                            "path": repo_path,
                            "address": address,
                            "payload": { "action": "probe", "id": entry.id },
                        })
                        .to_string(),
                    );
                }
                self.local_urls_by_lane.insert(lane_key, entries);
            }
            LocalUrlReqMeta::Probe {
                repo_path,
                address,
                entry_id,
                load_gen,
            } => {
                let lane_key = (repo_path.clone(), address.clone());
                let latest_gen = self.local_url_load_gen.get(&lane_key).copied().unwrap_or(0);
                if load_gen != latest_gen {
                    return follow_ups;
                }
                let probe = if let Some(err) = result.error.as_deref() {
                    LocalUrlProbeView {
                        state: "failed".into(),
                        message: Some(err.to_string()),
                    }
                } else {
                    parse_local_url_probe(&result.payload)
                };
                self.local_url_probes
                    .insert((repo_path, address, entry_id), probe);
            }
            LocalUrlReqMeta::Open { repo_path, address } => {
                let lane_key = (repo_path, address);
                if let Some(err) = result.error.as_deref() {
                    self.local_url_errors.insert(lane_key, err.to_string());
                } else {
                    self.local_url_errors.remove(&lane_key);
                }
            }
        }
        follow_ups
    }

    pub(crate) fn on_sub_create_result(
        &mut self,
        repo_path: &str,
        error: Option<&str>,
        window: Option<&mut Window>,
        cx: &mut Context<VpShell>,
    ) {
        if self.add_sub_repo.as_deref() != Some(repo_path) {
            return;
        }
        self.add_sub_pending = false;
        if let Some(err) = error {
            self.add_sub_error = Some(err.to_string());
        } else {
            self.add_sub_error = None;
            self.add_sub_repo = None;
            self.add_sub_agent.clear();
            if let Some(win) = window {
                self.add_sub_slug
                    .update(cx, |input, cx| input.set_text("", win, cx));
                self.add_sub_branch
                    .update(cx, |input, cx| input.set_text("", win, cx));
            }
        }
    }

    fn alloc_local_url_req(&mut self, meta: LocalUrlReqMeta) -> String {
        let id = self.next_local_url_req;
        self.next_local_url_req = self.next_local_url_req.wrapping_add(1);
        let req = format!("gpui-lu-{id}");
        self.pending_local_url_reqs.insert(req.clone(), meta);
        req
    }
}

pub(crate) fn is_sub_lane(lane: &LaneInfo) -> bool {
    let name = lane.address.name.as_str();
    name != vp_paths::ROOT_LANE_NAME && !vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&name)
}

pub(crate) fn ordered_repos(state: &SidebarState) -> Vec<&RepoPaneState> {
    let Some(order) = state.currents_order.as_ref() else {
        return state.processes.iter().collect();
    };
    let mut out: Vec<&RepoPaneState> = Vec::with_capacity(state.processes.len());
    for path in order {
        if let Some(p) = state.processes.iter().find(|p| &p.path == path) {
            out.push(p);
        }
    }
    for p in &state.processes {
        if !out.iter().any(|existing| existing.path == p.path) {
            out.push(p);
        }
    }
    out
}

pub(crate) fn reorder_repo_paths(
    current: &[String],
    target_path: &str,
    delta: isize,
) -> Option<Vec<String>> {
    let idx = current.iter().position(|p| p == target_path)?;
    let next_idx = idx as isize + delta;
    if next_idx < 0 || next_idx >= current.len() as isize {
        return None;
    }
    let mut updated = current.to_vec();
    updated.swap(idx, next_idx as usize);
    Some(updated)
}

pub(crate) fn build_add_sub_payload(
    repo_path: &str,
    slug: &str,
    branch: &str,
    agent: &str,
) -> Option<String> {
    let name = slug.trim();
    if repo_path.trim().is_empty() || name.is_empty() {
        return None;
    }
    let mut obj = serde_json::Map::new();
    obj.insert("t".into(), serde_json::json!("lane:add_sub"));
    obj.insert("path".into(), serde_json::json!(repo_path));
    obj.insert("name".into(), serde_json::json!(name));
    let branch_trimmed = branch.trim();
    if !branch_trimmed.is_empty() {
        obj.insert("branch".into(), serde_json::json!(branch_trimmed));
    }
    let agent_trimmed = agent.trim();
    if !agent_trimmed.is_empty() {
        obj.insert("agent".into(), serde_json::json!(agent_trimmed));
    }
    Some(serde_json::Value::Object(obj).to_string())
}

pub(crate) fn short_wire_addr(addr: &str) -> &str {
    addr.strip_prefix("agent@").unwrap_or(addr)
}

pub(crate) fn parse_wire_inbox_payload(payload: &serde_json::Value) -> WireInboxSnapshot {
    if let Some(err) = payload.get("error").and_then(|v| v.as_str()) {
        return WireInboxSnapshot {
            error: Some(err.to_string()),
            ..Default::default()
        };
    }
    if let Some(err) = payload
        .pointer("/history/error")
        .or_else(|| payload.pointer("/unread/error"))
        .and_then(|v| v.as_str())
    {
        return WireInboxSnapshot {
            error: Some(err.to_string()),
            ..Default::default()
        };
    }

    let agent = payload
        .get("agent")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let unread = payload
        .pointer("/unread/total")
        .or_else(|| payload.get("unread_count"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;

    let mut seen_ids = HashSet::new();
    let messages = payload
        .pointer("/history/messages")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let id = m
                        .get("id")?
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?
                        .to_string();
                    if !seen_ids.insert(id.clone()) {
                        return None;
                    }
                    let from = m
                        .get("from")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let to = m
                        .get("to")
                        .and_then(|v| v.as_array())
                        .map(|list| {
                            list.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    let body = m.get("body").and_then(|v| v.as_object());
                    let kind = body
                        .and_then(|b| b.get("kind"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let category = body
                        .and_then(|b| b.get("category"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let preview = body
                        .and_then(|b| {
                            ["summary", "task_spec", "text", "message", "subject"]
                                .iter()
                                .find_map(|k| {
                                    b.get(*k)
                                        .and_then(|v| v.as_str())
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_string)
                                })
                        })
                        .unwrap_or_else(|| {
                            m.get("body")
                                .map(serde_json::Value::to_string)
                                .unwrap_or_default()
                        });
                    let inbound = m.get("inbound").and_then(|v| v.as_bool()).unwrap_or(false);
                    let acked = m.get("acked").and_then(|v| v.as_bool()).unwrap_or(false);
                    Some(WireInboxMessage {
                        id,
                        from,
                        to,
                        kind,
                        category,
                        preview,
                        inbound,
                        acked,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    WireInboxSnapshot {
        agent,
        unread,
        messages,
        error: None,
    }
}

pub(crate) fn parse_local_urls_entries(payload: &serde_json::Value) -> Vec<LocalUrlEntryView> {
    let mut seen = HashSet::new();
    payload
        .get("entries")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|e| {
                    let id = e.get("id")?.as_str()?.to_string();
                    if !seen.insert(id.clone()) {
                        return None;
                    }
                    let url = e.get("url")?.as_str()?.to_string();
                    let label = e
                        .get("label")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(&id)
                        .to_string();
                    Some(LocalUrlEntryView { id, label, url })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn parse_local_url_probe(payload: &serde_json::Value) -> LocalUrlProbeView {
    let probe = payload.get("probe");
    let state = probe
        .and_then(|p| p.get("state"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let message = probe
        .and_then(|p| p.get("message"))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    LocalUrlProbeView { state, message }
}

pub(crate) fn probe_presence_state(probe: Option<&LocalUrlProbeView>) -> PresenceState {
    match probe.map(|p| p.state.as_str()) {
        Some("responding") => PresenceState::Online,
        Some("refused") => PresenceState::Grace,
        Some("failed") => PresenceState::Offline,
        _ => PresenceState::Offline,
    }
}

pub(crate) fn repo_presence(state: Option<&str>) -> PresenceState {
    match state {
        Some("running") => PresenceState::Online,
        Some("starting") => PresenceState::Reconnecting,
        Some("stopping") => PresenceState::Grace,
        _ => PresenceState::Offline,
    }
}

pub(crate) fn lane_presence(lane: &LaneInfo, awaiting_input: bool) -> PresenceState {
    if awaiting_input {
        return PresenceState::Grace;
    }
    if let Some(phase) = lane_progress_phase(lane) {
        match phase {
            "requesting" => return PresenceState::Grace,
            "working" => return PresenceState::Reconnecting,
            "waiting" => return PresenceState::Online,
            "stopped" => return PresenceState::Offline,
            _ => {}
        }
    }
    if lane.pid.is_some() || lane.state == "running" {
        PresenceState::Online
    } else {
        PresenceState::Offline
    }
}

pub(crate) fn lane_progress_phase(lane: &LaneInfo) -> Option<&str> {
    let reg = lane.sessions.as_ref()?;
    let focused = reg
        .sessions
        .iter()
        .find(|s| s.key == reg.focused)
        .or_else(|| reg.sessions.first())?;
    focused.progress.as_ref().map(|p| p.phase.as_str())
}

pub(crate) fn lane_now_text(state: &SidebarState, lane: &LaneInfo) -> Option<String> {
    if let Some(reg) = lane.sessions.as_ref() {
        let focused = reg
            .sessions
            .iter()
            .find(|s| s.key == reg.focused)
            .or_else(|| reg.sessions.first());
        if let Some(now) = focused
            .and_then(|s| s.progress.as_ref())
            .and_then(|p| p.now.as_deref())
            .filter(|s| !s.trim().is_empty())
        {
            return Some(now.to_string());
        }
        if let Some(s) = focused {
            let key = format!("{}#{}", lane.address.key(), s.key);
            if let Some(title) = state.session_titles.get(&key) {
                return Some(title.clone());
            }
        }
    }
    lane.sub_status
        .as_ref()
        .map(|s| s.last_commit.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
}

fn open_add_sub_form(
    shell: &mut VpShell,
    repo_path: String,
    window: &mut Window,
    cx: &mut Context<VpShell>,
) {
    if shell.lanes_panel.add_sub_repo.as_deref() == Some(repo_path.as_str()) {
        shell.lanes_panel.add_sub_repo = None;
        shell.lanes_panel.add_sub_error = None;
        shell.lanes_panel.add_sub_pending = false;
        cx.notify();
        return;
    }
    shell.lanes_panel.add_sub_repo = Some(repo_path.clone());
    shell.lanes_panel.add_sub_error = None;
    shell.lanes_panel.add_sub_pending = false;
    shell.lanes_panel.add_sub_agent.clear();
    shell
        .lanes_panel
        .add_sub_slug
        .update(cx, |input, cx| input.set_text("", window, cx));
    shell
        .lanes_panel
        .add_sub_branch
        .update(cx, |input, cx| input.set_text("", window, cx));
    let fetch_agents = serde_json::json!({ "t": "agents:fetch", "path": repo_path }).to_string();
    shell.send_sidebar_ipc(&fetch_agents);
    cx.notify();
}

fn submit_add_sub(shell: &mut VpShell, _window: &mut Window, cx: &mut Context<VpShell>) {
    if shell.lanes_panel.add_sub_pending {
        return;
    }
    let Some(repo_path) = shell.lanes_panel.add_sub_repo.clone() else {
        return;
    };
    let slug = shell.lanes_panel.add_sub_slug.read(cx).text().to_string();
    let branch = shell.lanes_panel.add_sub_branch.read(cx).text().to_string();
    let agent = shell.lanes_panel.add_sub_agent.clone();
    let Some(payload) = build_add_sub_payload(&repo_path, &slug, &branch, &agent) else {
        shell.lanes_panel.add_sub_error = Some("sub-lane 名を入力してください".into());
        cx.notify();
        return;
    };
    shell.lanes_panel.add_sub_pending = true;
    shell.lanes_panel.add_sub_error = None;
    shell.send_sidebar_ipc(&payload);
    cx.notify();
}

fn toggle_wire_inbox(
    shell: &mut VpShell,
    repo_path: String,
    address: String,
    cx: &mut Context<VpShell>,
) {
    let key = (repo_path.clone(), address.clone());
    if shell.lanes_panel.open_wire_lane.as_ref() == Some(&key) {
        shell.lanes_panel.open_wire_lane = None;
        cx.notify();
        return;
    }
    shell.lanes_panel.open_wire_lane = Some(key);
    fetch_wire_inbox(shell, repo_path, address, cx);
}

fn fetch_wire_inbox(
    shell: &mut VpShell,
    repo_path: String,
    address: String,
    cx: &mut Context<VpShell>,
) {
    if shell.lanes_panel.wire_loading.contains(&address) {
        return;
    }
    shell.lanes_panel.wire_loading.insert(address.clone());
    let msg = serde_json::json!({
        "t": "wire:fetch",
        "path": repo_path,
        "address": address,
    })
    .to_string();
    shell.send_sidebar_ipc(&msg);
    cx.notify();
}

fn ack_wire_message(
    shell: &mut VpShell,
    repo_path: String,
    address: String,
    message_id: String,
    cx: &mut Context<VpShell>,
) {
    if message_id.trim().is_empty() || shell.lanes_panel.wire_loading.contains(&address) {
        return;
    }
    shell.lanes_panel.wire_loading.insert(address.clone());
    let msg = serde_json::json!({
        "t": "wire:ack",
        "path": repo_path,
        "address": address,
        "message_id": message_id,
    })
    .to_string();
    shell.send_sidebar_ipc(&msg);
    cx.notify();
}

fn toggle_local_urls(
    shell: &mut VpShell,
    repo_path: String,
    address: String,
    cx: &mut Context<VpShell>,
) {
    let key = (repo_path.clone(), address.clone());
    if shell.lanes_panel.open_links_lane.as_ref() == Some(&key) {
        shell.lanes_panel.open_links_lane = None;
        cx.notify();
        return;
    }
    shell.lanes_panel.open_links_lane = Some(key);
    load_local_urls(shell, repo_path, address, cx);
}

fn drain_sync_local_urls_result(shell: &mut VpShell) {
    if let Some(res) = shell.ui.last_local_urls.clone() {
        let follow_ups = shell.lanes_panel.on_local_urls_result(&res);
        for ipc in follow_ups {
            shell.send_sidebar_ipc(&ipc);
        }
    }
}

fn load_local_urls(
    shell: &mut VpShell,
    repo_path: String,
    address: String,
    cx: &mut Context<VpShell>,
) {
    let lane_key = (repo_path.clone(), address.clone());
    if shell.lanes_panel.local_url_loading.contains(&lane_key) {
        return;
    }
    let gen_entry = shell
        .lanes_panel
        .local_url_load_gen
        .entry(lane_key.clone())
        .or_insert(0);
    *gen_entry = gen_entry.wrapping_add(1);
    let load_gen = *gen_entry;
    let req = shell
        .lanes_panel
        .alloc_local_url_req(LocalUrlReqMeta::Load {
            repo_path: repo_path.clone(),
            address: address.clone(),
            load_gen,
        });
    shell.lanes_panel.local_url_loading.insert(lane_key);
    let msg = serde_json::json!({
        "t": "local_urls:request",
        "req": req,
        "path": repo_path,
        "address": address,
        "payload": { "action": "load" },
    })
    .to_string();
    shell.send_sidebar_ipc(&msg);
    drain_sync_local_urls_result(shell);
    cx.notify();
}

fn open_local_url_entry(
    shell: &mut VpShell,
    repo_path: String,
    address: String,
    entry_id: String,
    cx: &mut Context<VpShell>,
) {
    let req = shell
        .lanes_panel
        .alloc_local_url_req(LocalUrlReqMeta::Open {
            repo_path: repo_path.clone(),
            address: address.clone(),
        });
    let msg = serde_json::json!({
        "t": "local_urls:request",
        "req": req,
        "path": repo_path,
        "address": address,
        "payload": { "action": "open", "id": entry_id },
    })
    .to_string();
    shell.send_sidebar_ipc(&msg);
    drain_sync_local_urls_result(shell);
    cx.notify();
}

fn micro_icon_btn(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    icon: CreoIconName,
    danger: bool,
    disabled: bool,
    theme: &creo_ui_gpui::CreoTheme,
) -> gpui::Stateful<gpui::Div> {
    let fg = if danger {
        to_hsla(theme.semantic_error)
    } else {
        to_hsla(theme.text_secondary)
    };
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let mut el = div()
        .id(id.into())
        .role(Role::Button)
        .aria_label(label.into())
        .w(logical_px(22.0))
        .h(logical_px(22.0))
        .rounded(logical_px(tokens::RADIUS_XS))
        .flex()
        .items_center()
        .justify_center()
        .child(CreoIcon::new(icon).size(CreoIconSize::Xs).color(fg));
    if disabled {
        el = el.opacity(0.35);
    } else {
        el = el.cursor_pointer().hover(move |s| s.bg(hover_bg));
    }
    el
}

pub(crate) fn render_lanes_panel(
    shell: &VpShell,
    metrics: EditorMetrics,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let repos: Vec<RepoPaneState> = ordered_repos(&shell.ui.sidebar_state)
        .into_iter()
        .cloned()
        .collect();
    let repo_order_paths: Vec<String> = repos.iter().map(|r| r.path.clone()).collect();
    let repo_count = repos.len();
    let active_addr = shell.ui.sidebar_state.active_lane_address.as_deref();

    let mut list_items: Vec<AnyElement> = Vec::new();

    for (repo_idx, repo) in repos.into_iter().enumerate() {
        let repo_path = repo.path.clone();
        let next_expanded = !repo.expanded;
        let is_running = repo.state.as_deref() == Some("running");
        let is_stopped = repo.state.is_none() || repo.state.as_deref() == Some("stopped");
        let lanes = shell
            .ui
            .sidebar_state
            .lanes_by_repo
            .get(&repo.path)
            .cloned()
            .unwrap_or_default();
        let stalled = shell
            .ui
            .sidebar_state
            .lane_sub_state
            .get(&repo.path)
            .is_some_and(|s| s == "stalled");
        let confirming_delete =
            shell.lanes_panel.confirm_delete_repo.as_deref() == Some(repo.path.as_str());

        let chevron_icon = if repo.expanded {
            CreoIconName::ChevronDown
        } else {
            CreoIconName::ChevronRight
        };

        let toggle_path = repo.path.clone();
        let repo_title_btn = div()
            .id(SharedString::from(format!("repo-hdr-{}", repo.path)))
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS))
            .px(logical_px(tokens::SPACING_XS))
            .py(logical_px(tokens::SPACING_XS))
            .rounded(logical_px(tokens::RADIUS_S))
            .cursor_pointer()
            .hover(move |s| s.bg(to_rgba(theme.surface_bg_emphasis)))
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.toggle_repo(toggle_path.clone(), next_expanded, cx);
            }))
            .child(
                CreoIcon::new(chevron_icon)
                    .size(CreoIconSize::Xs)
                    .color(to_hsla(theme.text_tertiary)),
            )
            .child(
                PresenceDot::new(
                    SharedString::from(format!("repo-dot-{}", repo.path)),
                    repo_presence(repo.state.as_deref()),
                )
                .diameter(8.0),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(to_rgba(theme.text_primary))
                    .truncate()
                    .child(SharedString::from(repo.name.clone())),
            )
            .child(
                CreoPill::new(SharedString::from(if stalled {
                    "stalled".to_string()
                } else {
                    lanes.len().to_string()
                }))
                .variant(if stalled {
                    CreoPillVariant::Warning
                } else {
                    CreoPillVariant::Neutral
                })
                .size(CreoPillSize::S),
            );

        // Repo controls: ↑ / ↓ reorder, Start/Restart, Stop, + Sub, Remove
        let can_up = repo_idx > 0;
        let can_down = repo_idx + 1 < repo_count;
        let up_order = repo_order_paths.clone();
        let up_path = repo.path.clone();
        let down_order = repo_order_paths.clone();
        let down_path = repo.path.clone();
        let restart_path = repo.path.clone();
        let stop_path = repo.path.clone();
        let add_sub_path = repo.path.clone();
        let del_path = repo.path.clone();

        let mut up_btn = micro_icon_btn(
            format!("repo-up-{}", repo.path),
            "Move repo up",
            CreoIconName::ChevronUp,
            false,
            !can_up,
            &theme,
        );
        if can_up {
            up_btn = up_btn.on_click(cx.listener(move |shell, _ev, _win, cx| {
                if let Some(next_order) = reorder_repo_paths(&up_order, &up_path, -1) {
                    let msg = serde_json::json!({
                        "t": "process:reorder",
                        "order": next_order,
                    })
                    .to_string();
                    shell.send_sidebar_ipc(&msg);
                    cx.notify();
                }
            }));
        }

        let mut down_btn = micro_icon_btn(
            format!("repo-down-{}", repo.path),
            "Move repo down",
            CreoIconName::ChevronDown,
            false,
            !can_down,
            &theme,
        );
        if can_down {
            down_btn = down_btn.on_click(cx.listener(move |shell, _ev, _win, cx| {
                if let Some(next_order) = reorder_repo_paths(&down_order, &down_path, 1) {
                    let msg = serde_json::json!({
                        "t": "process:reorder",
                        "order": next_order,
                    })
                    .to_string();
                    shell.send_sidebar_ipc(&msg);
                    cx.notify();
                }
            }));
        }

        let restart_label = if is_stopped {
            "Start repo"
        } else {
            "Restart repo"
        };
        let restart_btn = micro_icon_btn(
            format!("repo-restart-{}", repo.path),
            restart_label,
            CreoIconName::Refresh,
            false,
            false,
            &theme,
        )
        .on_click(cx.listener(move |shell, _ev, _win, cx| {
            let msg = serde_json::json!({
                "t": "process:restart",
                "path": restart_path,
            })
            .to_string();
            shell.send_sidebar_ipc(&msg);
            cx.notify();
        }));

        let mut actions_row = div()
            .flex()
            .items_center()
            .gap(logical_px(2.0))
            .flex_shrink_0()
            .child(up_btn)
            .child(down_btn)
            .child(restart_btn);

        if is_running {
            let stop_btn = micro_icon_btn(
                format!("repo-stop-{}", repo.path),
                "Stop repo",
                CreoIconName::Close,
                false,
                false,
                &theme,
            )
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                let msg = serde_json::json!({
                    "t": "process:stop",
                    "path": stop_path,
                })
                .to_string();
                shell.send_sidebar_ipc(&msg);
                cx.notify();
            }));
            actions_row = actions_row.child(stop_btn);
        }

        let add_sub_btn = micro_icon_btn(
            format!("repo-add-sub-{}", repo.path),
            "Add sub-lane",
            CreoIconName::Plus,
            false,
            is_stopped,
            &theme,
        );
        let add_sub_btn = if is_stopped {
            add_sub_btn
        } else {
            add_sub_btn.on_click(cx.listener(move |shell, _ev, window, cx| {
                open_add_sub_form(shell, add_sub_path.clone(), window, cx);
            }))
        };
        actions_row = actions_row.child(add_sub_btn);

        if confirming_delete {
            let confirm_path = del_path.clone();
            actions_row = actions_row
                .child(
                    CreoButton::new(
                        SharedString::from(format!("repo-del-ok-{repo_idx}-{}", repo.path)),
                        "削除",
                    )
                    .variant(CreoButtonVariant::Danger)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        shell.lanes_panel.confirm_delete_repo = None;
                        let msg = serde_json::json!({
                            "t": "repo:delete",
                            "path": confirm_path,
                        })
                        .to_string();
                        shell.send_sidebar_ipc(&msg);
                        cx.notify();
                    })),
                )
                .child(
                    CreoButton::new(
                        SharedString::from(format!("repo-del-cancel-{repo_idx}-{}", repo.path)),
                        "戻す",
                    )
                    .variant(CreoButtonVariant::Ghost)
                    .size(CreoButtonSize::S)
                    .on_click(cx.listener(|shell, _ev, _win, cx| {
                        shell.lanes_panel.confirm_delete_repo = None;
                        cx.notify();
                    })),
                );
        } else {
            let del_btn = micro_icon_btn(
                format!("repo-del-{}", repo.path),
                "Remove repo",
                CreoIconName::Trash,
                true,
                false,
                &theme,
            )
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.lanes_panel.confirm_delete_repo = Some(del_path.clone());
                cx.notify();
            }));
            actions_row = actions_row.child(del_btn);
        }

        let header_row = div()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(logical_px(2.0))
            .child(repo_title_btn)
            .child(actions_row);

        let mut repo_block = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(logical_px(metrics.list_gap))
            .child(header_row);

        // Inline + Sub creation form (can appear even if lanes list is empty while running)
        if shell.lanes_panel.add_sub_repo.as_deref() == Some(repo.path.as_str()) {
            let agent_names: Vec<String> = shell
                .ui
                .last_agents_by_repo
                .get(&repo.path)
                .filter(|v| !v.is_empty())
                .map(|list| list.iter().map(|a| a.name.clone()).collect())
                .unwrap_or_else(|| FALLBACK_AGENTS.iter().map(|s| (*s).to_string()).collect());
            let mut agent_options = Vec::with_capacity(agent_names.len() + 1);
            agent_options.push("(既定)".to_string());
            agent_options.extend(agent_names.iter().cloned());
            let selected_agent_idx = if shell.lanes_panel.add_sub_agent.is_empty() {
                0
            } else {
                agent_names
                    .iter()
                    .position(|a| a == &shell.lanes_panel.add_sub_agent)
                    .map_or(0, |i| i + 1)
            };
            let options_for_cb = agent_names.clone();
            let pending = shell.lanes_panel.add_sub_pending;

            let mut form_card = CreoSurface::new()
                .elevation(SurfaceElevation::Card)
                .padding(SurfacePadding::S)
                .map_div(|d| {
                    d.w_full()
                        .ml(logical_px(tokens::SPACING_S))
                        .flex()
                        .flex_col()
                        .gap(logical_px(tokens::SPACING_XS))
                })
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(to_rgba(theme.text_secondary))
                        .child("Sub-lane を作成"),
                )
                .child(shell.lanes_panel.add_sub_slug.clone())
                .child(shell.lanes_panel.add_sub_branch.clone())
                .child(
                    CreoSelect::new(
                        SharedString::from(format!("add-sub-agent-{}", repo.path)),
                        agent_options,
                        selected_agent_idx,
                    )
                    .label("Agent")
                    .disabled(pending)
                    .on_select(cx.listener(
                        move |shell, idx: &usize, _win, cx| {
                            shell.lanes_panel.add_sub_agent = if *idx == 0 {
                                String::new()
                            } else {
                                options_for_cb
                                    .get(idx.saturating_sub(1))
                                    .cloned()
                                    .unwrap_or_default()
                            };
                            cx.notify();
                        },
                    )),
                );

            if let Some(err) = shell.lanes_panel.add_sub_error.as_deref() {
                form_card = form_card.child(
                    CreoPill::new(SharedString::from(err.to_string()))
                        .variant(CreoPillVariant::Error)
                        .size(CreoPillSize::S),
                );
            }

            form_card = form_card.child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(logical_px(tokens::SPACING_XS))
                    .child(
                        CreoButton::new(
                            SharedString::from(format!("add-sub-cancel-{}", repo.path)),
                            "キャンセル",
                        )
                        .variant(CreoButtonVariant::Ghost)
                        .size(CreoButtonSize::S)
                        .disabled(pending)
                        .on_click(cx.listener(|shell, _ev, _win, cx| {
                            shell.lanes_panel.add_sub_repo = None;
                            shell.lanes_panel.add_sub_error = None;
                            cx.notify();
                        })),
                    )
                    .child(
                        CreoButton::new(
                            SharedString::from(format!("add-sub-submit-{}", repo.path)),
                            if pending { "作成中…" } else { "作成" },
                        )
                        .variant(CreoButtonVariant::Primary)
                        .size(CreoButtonSize::S)
                        .disabled(pending)
                        .on_click(cx.listener(|shell, _ev, window, cx| {
                            submit_add_sub(shell, window, cx);
                        })),
                    ),
            );
            repo_block = repo_block.child(form_card);
        }

        if repo.expanded {
            if lanes.is_empty() {
                let empty_hint = if is_stopped {
                    "停止中 — 更新ボタンで起動"
                } else if stalled {
                    "lane 接続が停滞中"
                } else {
                    "Lane 待機中…"
                };
                repo_block = repo_block.child(
                    div()
                        .pl(logical_px(tokens::SPACING_L))
                        .py(logical_px(tokens::SPACING_XS))
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                        .text_color(to_rgba(theme.text_tertiary))
                        .child(empty_hint),
                );
            } else {
                let mut sorted_lanes = lanes;
                sorted_lanes.sort_by_key(|l| (is_sub_lane(l), l.address.name.clone()));

                for (lane_idx, lane) in sorted_lanes.into_iter().enumerate() {
                    let addr = lane.address.key();
                    let lane_uid = format!("{repo_idx}-{lane_idx}-{addr}");
                    let lane_scope_key = (repo_path.clone(), addr.clone());
                    let is_active = active_addr == Some(addr.as_str());
                    let is_sub = is_sub_lane(&lane);
                    let awaiting = shell
                        .ui
                        .sidebar_state
                        .awaiting_input
                        .get(&addr)
                        .copied()
                        .unwrap_or(false);
                    let canvas_unread = shell
                        .ui
                        .sidebar_state
                        .canvas_unread
                        .get(&addr)
                        .copied()
                        .unwrap_or(0);
                    let wire_unread = shell.ui.wire_unread_counts.get(&addr).copied().unwrap_or(0);
                    let is_origin = shell
                        .ui
                        .sidebar_state
                        .origin_by_repo
                        .get(&repo.path)
                        .is_some_and(|o| o == &lane.address.name);
                    let now_line = lane_now_text(&shell.ui.sidebar_state, &lane);
                    let wire_open =
                        shell.lanes_panel.open_wire_lane.as_ref() == Some(&lane_scope_key);
                    let links_open =
                        shell.lanes_panel.open_links_lane.as_ref() == Some(&lane_scope_key);
                    let confirming_lane_del =
                        shell.lanes_panel.confirm_delete_lane.as_ref() == Some(&lane_scope_key);

                    let row_bg = if is_active {
                        to_rgba(theme.brand_primary_subtle)
                    } else {
                        to_rgba(theme.surface_surface).alpha(0.0)
                    };
                    let row_border = if is_active {
                        to_rgba(theme.brand_primary)
                    } else {
                        to_rgba(theme.surface_border).alpha(0.0)
                    };
                    let name_color = if is_active {
                        readable_brand_text(&theme, theme.brand_primary_subtle)
                    } else {
                        to_rgba(theme.text_primary)
                    };

                    let title_label = if is_origin {
                        format!("★ {}", lane.address.name)
                    } else {
                        lane.address.name.clone()
                    };

                    let mut status_badges = div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::LAYOUT_GAP_TIGHT));
                    if let Some(flow) = lane.flow_state.as_deref().filter(|s| !s.is_empty()) {
                        let variant = match flow {
                            "awaiting_user" | "blocked" => CreoPillVariant::Warning,
                            "ready" | "complete" => CreoPillVariant::Success,
                            "working" | "in_progress" => CreoPillVariant::Info,
                            _ => CreoPillVariant::Neutral,
                        };
                        status_badges = status_badges.child(
                            CreoPill::new(SharedString::from(flow.to_string()))
                                .variant(variant)
                                .size(CreoPillSize::S),
                        );
                    }
                    if canvas_unread > 0 {
                        status_badges = status_badges.child(
                            CreoPill::new(SharedString::from(format!("B{canvas_unread}")))
                                .variant(CreoPillVariant::Info)
                                .size(CreoPillSize::S),
                        );
                    }

                    let click_repo = repo_path.clone();
                    let click_addr = addr.clone();

                    let mut left_select = div()
                        .id(SharedString::from(format!("lane-row-{lane_uid}")))
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(logical_px(2.0))
                        .cursor_pointer()
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            shell.select_lane(click_repo.clone(), click_addr.clone(), cx);
                        }))
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .gap(logical_px(tokens::SPACING_XS))
                                .child(
                                    PresenceDot::new(
                                        SharedString::from(format!("lane-dot-{lane_uid}")),
                                        lane_presence(&lane, awaiting),
                                    )
                                    .diameter(8.0),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                                        .font_weight(if is_active {
                                            gpui::FontWeight::SEMIBOLD
                                        } else {
                                            gpui::FontWeight::NORMAL
                                        })
                                        .text_color(name_color)
                                        .truncate()
                                        .child(SharedString::from(title_label)),
                                )
                                .child(status_badges),
                        );

                    if metrics.show_now_line
                        && let Some(now) = now_line
                    {
                        left_select = left_select.child(
                            div()
                                .pl(logical_px(tokens::SPACING_M))
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_secondary))
                                .truncate()
                                .child(SharedString::from(now)),
                        );
                    }

                    if metrics.show_branch_meta {
                        let branch_str = lane
                            .sub_status
                            .as_ref()
                            .and_then(|s| s.branch.as_deref())
                            .or(lane.branch.as_deref());
                        let mut git_parts: Vec<String> = Vec::new();
                        if let Some(b) = branch_str.filter(|b| !b.is_empty()) {
                            git_parts.push(b.to_string());
                        }
                        if let Some(sub) = lane.sub_status.as_ref() {
                            if sub.ahead > 0 {
                                git_parts.push(format!("↑{}", sub.ahead));
                            }
                            if sub.behind > 0 {
                                git_parts.push(format!("↓{}", sub.behind));
                            }
                            if sub.dirty_count > 0 {
                                git_parts.push(format!("dirty {}", sub.dirty_count));
                            }
                        }
                        if !git_parts.is_empty() {
                            left_select = left_select.child(
                                div()
                                    .pl(logical_px(tokens::SPACING_M))
                                    .flex()
                                    .items_center()
                                    .gap(logical_px(tokens::LAYOUT_GAP_TIGHT))
                                    .child(
                                        CreoIcon::new(CreoIconName::GitBranch)
                                            .size(CreoIconSize::Xs)
                                            .color(to_hsla(theme.text_tertiary)),
                                    )
                                    .child(
                                        div()
                                            .text_size(logical_px(10.0))
                                            .text_color(to_rgba(theme.text_tertiary))
                                            .truncate()
                                            .child(SharedString::from(git_parts.join(" · "))),
                                    ),
                            );
                        }
                    }

                    // Lane action buttons (Wire inbox, LocalUrls, Restart, Delete sub)
                    let wire_repo = repo_path.clone();
                    let wire_addr = addr.clone();
                    let wire_btn: AnyElement = if wire_unread > 0 {
                        div()
                            .id(SharedString::from(format!("lane-wire-btn-{lane_uid}")))
                            .role(Role::Button)
                            .aria_label(SharedString::from(format!(
                                "Open wire inbox ({wire_unread} unread)"
                            )))
                            .cursor_pointer()
                            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                                toggle_wire_inbox(shell, wire_repo.clone(), wire_addr.clone(), cx);
                            }))
                            .child(
                                CreoPill::new(SharedString::from(format!("W{wire_unread}")))
                                    .variant(CreoPillVariant::Brand)
                                    .size(CreoPillSize::S),
                            )
                            .into_any_element()
                    } else {
                        micro_icon_btn(
                            format!("lane-wire-btn-{lane_uid}"),
                            "Open wire inbox",
                            CreoIconName::Chat,
                            false,
                            false,
                            &theme,
                        )
                        .on_click(cx.listener(move |shell, _ev, _win, cx| {
                            toggle_wire_inbox(shell, wire_repo.clone(), wire_addr.clone(), cx);
                        }))
                        .into_any_element()
                    };

                    let links_repo = repo_path.clone();
                    let links_addr = addr.clone();
                    let links_btn = micro_icon_btn(
                        format!("lane-links-btn-{lane_uid}"),
                        "Toggle local URLs",
                        CreoIconName::ExternalLink,
                        false,
                        false,
                        &theme,
                    )
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        toggle_local_urls(shell, links_repo.clone(), links_addr.clone(), cx);
                    }));

                    let restart_lane_repo = repo_path.clone();
                    let restart_lane_addr = addr.clone();
                    let restart_lane_btn = micro_icon_btn(
                        format!("lane-restart-btn-{lane_uid}"),
                        "Restart lane",
                        CreoIconName::Refresh,
                        false,
                        false,
                        &theme,
                    )
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        let msg = serde_json::json!({
                            "t": "lane:restart",
                            "path": restart_lane_repo,
                            "address": restart_lane_addr,
                        })
                        .to_string();
                        shell.send_sidebar_ipc(&msg);
                        cx.notify();
                    }));

                    let mut lane_actions = div()
                        .flex()
                        .items_center()
                        .gap(logical_px(2.0))
                        .flex_shrink_0()
                        .child(wire_btn)
                        .child(links_btn)
                        .child(restart_lane_btn);

                    if is_sub {
                        if confirming_lane_del {
                            let del_repo = repo_path.clone();
                            let del_addr = addr.clone();
                            lane_actions = lane_actions
                                .child(
                                    CreoButton::new(
                                        SharedString::from(format!("lane-del-ok-{lane_uid}")),
                                        "削除",
                                    )
                                    .variant(CreoButtonVariant::Danger)
                                    .size(CreoButtonSize::S)
                                    .on_click(cx.listener(
                                        move |shell, _ev, _win, cx| {
                                            shell.lanes_panel.confirm_delete_lane = None;
                                            let msg = serde_json::json!({
                                                "t": "lane:delete",
                                                "path": del_repo,
                                                "address": del_addr,
                                            })
                                            .to_string();
                                            shell.send_sidebar_ipc(&msg);
                                            cx.notify();
                                        },
                                    )),
                                )
                                .child(
                                    CreoButton::new(
                                        SharedString::from(format!("lane-del-cancel-{lane_uid}")),
                                        "戻す",
                                    )
                                    .variant(CreoButtonVariant::Ghost)
                                    .size(CreoButtonSize::S)
                                    .on_click(cx.listener(
                                        |shell, _ev, _win, cx| {
                                            shell.lanes_panel.confirm_delete_lane = None;
                                            cx.notify();
                                        },
                                    )),
                                );
                        } else {
                            let del_key = lane_scope_key.clone();
                            lane_actions = lane_actions.child(
                                micro_icon_btn(
                                    format!("lane-del-btn-{lane_uid}"),
                                    "Delete sub-lane",
                                    CreoIconName::Trash,
                                    true,
                                    false,
                                    &theme,
                                )
                                .on_click(cx.listener(
                                    move |shell, _ev, _win, cx| {
                                        shell.lanes_panel.confirm_delete_lane =
                                            Some(del_key.clone());
                                        cx.notify();
                                    },
                                )),
                            );
                        }
                    }

                    let lane_row = div()
                        .w_full()
                        .pl(logical_px(tokens::SPACING_M))
                        .pr(logical_px(metrics.card_padding))
                        .py(logical_px((metrics.card_padding * 0.5).max(2.0)))
                        .rounded(logical_px(tokens::RADIUS_S))
                        .bg(row_bg)
                        .border_1()
                        .border_color(row_border)
                        .hover(move |s| {
                            if is_active {
                                s
                            } else {
                                s.bg(to_rgba(theme.surface_bg_emphasis))
                            }
                        })
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(left_select)
                        .child(lane_actions);

                    repo_block = repo_block.child(lane_row);

                    if wire_open {
                        repo_block = repo_block.child(render_inline_wire_inbox(
                            shell, &lane_uid, &repo_path, &addr, cx,
                        ));
                    }
                    if links_open {
                        repo_block = repo_block.child(render_inline_local_urls(
                            shell, &lane_uid, &repo_path, &addr, cx,
                        ));
                    }
                }
            }
        }

        list_items.push(repo_block.into_any_element());
    }

    let header = div()
        .w_full()
        .px(logical_px(tokens::SPACING_M))
        .py(logical_px(tokens::SPACING_S))
        .border_b_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .items_center()
        .justify_between()
        .gap(logical_px(tokens::SPACING_XS))
        .child(
            div()
                .flex()
                .items_center()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    div()
                        .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
                        .font_weight(gpui::FontWeight::BOLD)
                        .text_color(to_rgba(theme.text_primary))
                        .child("Lanes"),
                )
                .child(
                    CreoPill::new(SharedString::from(format!("{repo_count}")))
                        .variant(CreoPillVariant::Neutral)
                        .size(CreoPillSize::S),
                ),
        )
        .child(
            CreoButton::new("lanes-add-repo", "+ Repo")
                .variant(CreoButtonVariant::Secondary)
                .size(CreoButtonSize::S)
                .on_click(cx.listener(|shell, _ev, _win, cx| {
                    shell.send_sidebar_ipc(r#"{"t":"repo:add"}"#);
                    cx.notify();
                })),
        );

    let scroll_list = CreoScrollList::new("lanes-scroll-list")
        .gap(CreoListGap::S)
        .padding(SurfacePadding::S)
        .aria_label("Repositories and Lanes")
        .track_scroll(&shell.lanes_scroll)
        .empty_text("登録済み Repo がありません（+ Repo でフォルダを追加）")
        .children(list_items);

    div()
        .size_full()
        .flex()
        .flex_col()
        .child(header)
        .child(scroll_list)
        .into_any_element()
}

fn render_inline_wire_inbox(
    shell: &VpShell,
    lane_uid: &str,
    repo_path: &str,
    address: &str,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let loading = shell.lanes_panel.wire_loading.contains(address);
    let snap = shell.lanes_panel.wire_histories.get(address);

    let refresh_repo = repo_path.to_string();
    let refresh_addr = address.to_string();

    let wire_refresh_btn = micro_icon_btn(
        format!("wire-refresh-{lane_uid}"),
        "Refresh wire inbox",
        CreoIconName::Refresh,
        false,
        loading,
        &theme,
    );
    let wire_refresh_btn = if loading {
        wire_refresh_btn
    } else {
        wire_refresh_btn.on_click(cx.listener(move |shell, _ev, _win, cx| {
            fetch_wire_inbox(shell, refresh_repo.clone(), refresh_addr.clone(), cx);
        }))
    };

    let mut card = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::S)
        .map_div(|d| {
            d.w_full()
                .ml(logical_px(tokens::SPACING_M))
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
        })
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(logical_px(tokens::SPACING_XS))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .min_w_0()
                        .child(
                            CreoIcon::new(CreoIconName::Chat)
                                .size(CreoIconSize::Xs)
                                .color(to_hsla(theme.text_secondary)),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(to_rgba(theme.text_primary))
                                .truncate()
                                .child(SharedString::from(
                                    snap.map(|s| short_wire_addr(&s.agent))
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or(address)
                                        .to_string(),
                                )),
                        )
                        .children(snap.filter(|s| s.unread > 0).map(|s| {
                            CreoPill::new(SharedString::from(format!("{} 未読", s.unread)))
                                .variant(CreoPillVariant::Brand)
                                .size(CreoPillSize::S)
                        })),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(2.0))
                        .child(wire_refresh_btn)
                        .child(
                            micro_icon_btn(
                                format!("wire-close-{lane_uid}"),
                                "Close wire inbox",
                                CreoIconName::Close,
                                false,
                                false,
                                &theme,
                            )
                            .on_click(cx.listener(
                                |shell, _ev, _win, cx| {
                                    shell.lanes_panel.open_wire_lane = None;
                                    cx.notify();
                                },
                            )),
                        ),
                ),
        );

    if loading {
        card = card.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("Wire 履歴を取得中…"),
        );
    }

    if let Some(snap) = snap {
        if let Some(err) = snap.error.as_deref() {
            card = card.child(
                CreoPill::new(SharedString::from(err.to_string()))
                    .variant(CreoPillVariant::Warning)
                    .size(CreoPillSize::S),
            );
        } else if snap.messages.is_empty() && !loading {
            card = card.child(
                div()
                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                    .text_color(to_rgba(theme.text_tertiary))
                    .child("wire 履歴なし"),
            );
        } else {
            for (msg_idx, msg) in snap.messages.iter().rev().take(10).enumerate() {
                let is_expanded = shell.lanes_panel.wire_expanded_msgs.contains(&msg.id);
                let peer = if msg.inbound {
                    short_wire_addr(&msg.from).to_string()
                } else {
                    msg.to
                        .iter()
                        .map(|t| short_wire_addr(t))
                        .collect::<Vec<_>>()
                        .join(",")
                };
                let dir_glyph = if msg.inbound { "⬇" } else { "⬆" };
                let toggle_id = msg.id.clone();

                let mut meta_row = div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(tokens::LAYOUT_GAP_TIGHT))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(logical_px(tokens::LAYOUT_GAP_TIGHT))
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(logical_px(10.0))
                                    .text_color(to_rgba(theme.text_tertiary))
                                    .child(dir_glyph),
                            )
                            .child(
                                div()
                                    .text_size(logical_px(10.5))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(to_rgba(theme.text_primary))
                                    .truncate()
                                    .child(SharedString::from(peer)),
                            )
                            .children((!msg.kind.is_empty()).then(|| {
                                CreoPill::new(SharedString::from(msg.kind.clone()))
                                    .variant(CreoPillVariant::Info)
                                    .size(CreoPillSize::S)
                            })),
                    );

                if msg.needs_ack() {
                    let ack_repo = repo_path.to_string();
                    let ack_addr = address.to_string();
                    let ack_id = msg.id.clone();
                    meta_row = meta_row.child(
                        CreoButton::new(
                            SharedString::from(format!("wire-ack-{lane_uid}-{msg_idx}-{}", msg.id)),
                            "Ack",
                        )
                        .variant(CreoButtonVariant::Primary)
                        .size(CreoButtonSize::S)
                        .disabled(loading)
                        .on_click(cx.listener(
                            move |shell, _ev, _win, cx| {
                                ack_wire_message(
                                    shell,
                                    ack_repo.clone(),
                                    ack_addr.clone(),
                                    ack_id.clone(),
                                    cx,
                                );
                            },
                        )),
                    );
                } else if msg.inbound && msg.acked {
                    meta_row = meta_row.child(
                        CreoIcon::new(CreoIconName::Check)
                            .size(CreoIconSize::Xs)
                            .color(to_hsla(theme.semantic_success)),
                    );
                }

                let preview_text = if is_expanded || msg.preview.chars().count() <= 120 {
                    msg.preview.clone()
                } else {
                    let truncated: String = msg.preview.chars().take(120).collect();
                    format!("{truncated}…")
                };

                let border_color = if msg.needs_ack() {
                    to_rgba(theme.brand_primary)
                } else {
                    to_rgba(theme.surface_border_subtle)
                };

                card = card.child(
                    div()
                        .w_full()
                        .p(logical_px(tokens::SPACING_XS))
                        .rounded(logical_px(tokens::RADIUS_XS))
                        .bg(to_rgba(theme.surface_bg_base))
                        .border_1()
                        .border_color(border_color)
                        .flex()
                        .flex_col()
                        .gap(logical_px(3.0))
                        .child(meta_row)
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "wire-body-{lane_uid}-{msg_idx}-{}",
                                    msg.id
                                )))
                                .cursor_pointer()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .text_color(to_rgba(theme.text_secondary))
                                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                                    if !shell.lanes_panel.wire_expanded_msgs.remove(&toggle_id) {
                                        shell
                                            .lanes_panel
                                            .wire_expanded_msgs
                                            .insert(toggle_id.clone());
                                    }
                                    cx.notify();
                                }))
                                .child(SharedString::from(preview_text)),
                        ),
                );
            }
        }
    }

    card.into_any_element()
}

fn render_inline_local_urls(
    shell: &VpShell,
    lane_uid: &str,
    repo_path: &str,
    address: &str,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let theme = cx.creo_theme();
    let lane_key = (repo_path.to_string(), address.to_string());
    let loading = shell.lanes_panel.local_url_loading.contains(&lane_key);
    let entries = shell
        .lanes_panel
        .local_urls_by_lane
        .get(&lane_key)
        .cloned()
        .unwrap_or_default();
    let error = shell.lanes_panel.local_url_errors.get(&lane_key).cloned();

    let reload_repo = repo_path.to_string();
    let reload_addr = address.to_string();

    let lu_refresh_btn = micro_icon_btn(
        format!("lu-refresh-{lane_uid}"),
        "Reload local URLs",
        CreoIconName::Refresh,
        false,
        loading,
        &theme,
    );
    let lu_refresh_btn = if loading {
        lu_refresh_btn
    } else {
        lu_refresh_btn.on_click(cx.listener(move |shell, _ev, _win, cx| {
            load_local_urls(shell, reload_repo.clone(), reload_addr.clone(), cx);
        }))
    };

    let mut card = CreoSurface::new()
        .elevation(SurfaceElevation::Card)
        .padding(SurfacePadding::S)
        .map_div(|d| {
            d.w_full()
                .ml(logical_px(tokens::SPACING_M))
                .flex()
                .flex_col()
                .gap(logical_px(tokens::SPACING_XS))
        })
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(tokens::SPACING_XS))
                        .child(
                            CreoIcon::new(CreoIconName::ExternalLink)
                                .size(CreoIconSize::Xs)
                                .color(to_hsla(theme.text_secondary)),
                        )
                        .child(
                            div()
                                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(to_rgba(theme.text_primary))
                                .child("Local URLs"),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(logical_px(2.0))
                        .child(lu_refresh_btn)
                        .child(
                            micro_icon_btn(
                                format!("lu-close-{lane_uid}"),
                                "Close local URLs",
                                CreoIconName::Close,
                                false,
                                false,
                                &theme,
                            )
                            .on_click(cx.listener(
                                |shell, _ev, _win, cx| {
                                    shell.lanes_panel.open_links_lane = None;
                                    cx.notify();
                                },
                            )),
                        ),
                ),
        );

    if let Some(err) = error {
        card = card.child(
            CreoPill::new(SharedString::from(err))
                .variant(CreoPillVariant::Warning)
                .size(CreoPillSize::S),
        );
    }

    if loading && entries.is_empty() {
        card = card.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("URL を確認中…"),
        );
    } else if entries.is_empty() {
        card = card.child(
            div()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_tertiary))
                .child("登録済み Local URL はありません"),
        );
    } else {
        for (entry_idx, entry) in entries.into_iter().enumerate() {
            let probe = shell.lanes_panel.local_url_probes.get(&(
                repo_path.to_string(),
                address.to_string(),
                entry.id.clone(),
            ));
            let dot_state = probe_presence_state(probe);
            let open_repo = repo_path.to_string();
            let open_addr = address.to_string();
            let open_id = entry.id.clone();

            card = card.child(
                div()
                    .id(SharedString::from(format!(
                        "lu-open-{lane_uid}-{entry_idx}-{}",
                        entry.id
                    )))
                    .w_full()
                    .px(logical_px(tokens::SPACING_XS))
                    .py(logical_px(3.0))
                    .rounded(logical_px(tokens::RADIUS_XS))
                    .cursor_pointer()
                    .hover(move |s| s.bg(to_rgba(theme.surface_bg_emphasis)))
                    .on_click(cx.listener(move |shell, _ev, _win, cx| {
                        open_local_url_entry(
                            shell,
                            open_repo.clone(),
                            open_addr.clone(),
                            open_id.clone(),
                            cx,
                        );
                    }))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(logical_px(tokens::SPACING_XS))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(logical_px(tokens::SPACING_XS))
                            .min_w_0()
                            .child(
                                PresenceDot::new(
                                    SharedString::from(format!(
                                        "lu-dot-{lane_uid}-{entry_idx}-{}",
                                        entry.id
                                    )),
                                    dot_state,
                                )
                                .diameter(7.0),
                            )
                            .child(
                                div()
                                    .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(to_rgba(theme.text_primary))
                                    .truncate()
                                    .child(SharedString::from(entry.label)),
                            )
                            .child(
                                div()
                                    .text_size(logical_px(10.0))
                                    .text_color(to_rgba(theme.text_tertiary))
                                    .truncate()
                                    .child(SharedString::from(entry.url)),
                            ),
                    )
                    .child(
                        CreoIcon::new(CreoIconName::ExternalLink)
                            .size(CreoIconSize::Xs)
                            .color(to_hsla(theme.text_tertiary)),
                    ),
            );
        }
    }

    card.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pane::RepoPaneState;

    #[test]
    fn ordered_repos_follows_currents_order_and_appends_remaining() {
        let mut state = SidebarState::default();
        state.processes.push(RepoPaneState::new("/a", "a"));
        state.processes.push(RepoPaneState::new("/b", "b"));
        state.processes.push(RepoPaneState::new("/c", "c"));
        state.currents_order = Some(vec!["/c".into(), "/a".into()]);
        let names: Vec<&str> = ordered_repos(&state)
            .into_iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(names, vec!["c", "a", "b"]);
    }

    #[test]
    fn reorder_repo_paths_swaps_adjacent_and_rejects_out_of_bounds() {
        let paths = vec!["/a".into(), "/b".into(), "/c".into()];
        assert_eq!(reorder_repo_paths(&paths, "/a", -1), None);
        assert_eq!(reorder_repo_paths(&paths, "/c", 1), None);
        assert_eq!(
            reorder_repo_paths(&paths, "/b", -1),
            Some(vec!["/b".into(), "/a".into(), "/c".into()])
        );
        assert_eq!(
            reorder_repo_paths(&paths, "/b", 1),
            Some(vec!["/a".into(), "/c".into(), "/b".into()])
        );
    }

    #[test]
    fn build_add_sub_payload_omits_blank_optionals_and_rejects_empty_slug() {
        assert_eq!(build_add_sub_payload("/repo", "   ", "", ""), None);
        assert_eq!(build_add_sub_payload("", "feat", "", ""), None);
        let minimal = build_add_sub_payload("/repo", " fix-ui ", " ", "").unwrap();
        let v: serde_json::Value = serde_json::from_str(&minimal).unwrap();
        assert_eq!(v["t"], "lane:add_sub");
        assert_eq!(v["path"], "/repo");
        assert_eq!(v["name"], "fix-ui");
        assert!(v.get("branch").is_none());
        assert!(v.get("agent").is_none());

        let full = build_add_sub_payload("/repo", "feat", "wip/feat", "claude").unwrap();
        let v: serde_json::Value = serde_json::from_str(&full).unwrap();
        assert_eq!(v["branch"], "wip/feat");
        assert_eq!(v["agent"], "claude");
    }

    #[test]
    fn parse_wire_inbox_payload_extracts_messages_and_needs_ack() {
        let raw = serde_json::json!({
            "address": "vp/lane/sub",
            "agent": "agent@vp/sub",
            "unread": { "total": 1 },
            "history": {
                "messages": [
                    {
                        "id": "m1",
                        "from": "agent@vp",
                        "to": ["agent@vp/sub"],
                        "body": { "category": "command", "kind": "task", "task_spec": "Build panels" },
                        "inbound": true,
                        "acked": false
                    },
                    {
                        "id": "",
                        "from": "agent@vp",
                        "to": ["agent@vp/sub"],
                        "body": { "category": "command", "kind": "task", "task_spec": "Invalid empty id" },
                        "inbound": true,
                        "acked": false
                    },
                    {
                        "id": "m1",
                        "from": "agent@vp",
                        "to": ["agent@vp/sub"],
                        "body": { "category": "command", "kind": "task", "task_spec": "Duplicate id" },
                        "inbound": true,
                        "acked": false
                    },
                    {
                        "id": "m2",
                        "from": "agent@vp/sub",
                        "to": ["agent@vp"],
                        "body": { "category": "event", "kind": "progress", "message": "Working" },
                        "inbound": false,
                        "acked": false
                    }
                ]
            }
        });
        let snap = parse_wire_inbox_payload(&raw);
        assert_eq!(snap.agent, "agent@vp/sub");
        assert_eq!(snap.unread, 1);
        assert_eq!(snap.messages.len(), 2);
        assert!(snap.messages[0].needs_ack());
        assert_eq!(snap.messages[0].preview, "Build panels");
        assert!(!snap.messages[1].needs_ack());
        assert_eq!(snap.messages[1].preview, "Working");
    }

    #[test]
    fn parse_local_urls_and_probe_presence_map_expected_states() {
        let entries = parse_local_urls_entries(&serde_json::json!({
            "entries": [
                { "id": "web", "label": "Dev Web", "url": "http://127.0.0.1:5173" },
                { "id": "web", "label": "Duplicate Web", "url": "http://127.0.0.1:5174" },
                { "id": "api", "label": "", "url": "http://127.0.0.1:8080" }
            ]
        }));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].label, "Dev Web");
        assert_eq!(entries[1].label, "api");

        let ok = parse_local_url_probe(&serde_json::json!({ "probe": { "state": "responding" } }));
        let refu = parse_local_url_probe(&serde_json::json!({ "probe": { "state": "refused" } }));
        assert_eq!(probe_presence_state(Some(&ok)), PresenceState::Online);
        assert_eq!(probe_presence_state(Some(&refu)), PresenceState::Grace);
        assert_eq!(probe_presence_state(None), PresenceState::Offline);
    }

    #[test]
    fn repo_presence_maps_daemon_status_strings() {
        assert_eq!(repo_presence(Some("running")), PresenceState::Online);
        assert_eq!(repo_presence(Some("starting")), PresenceState::Reconnecting);
        assert_eq!(repo_presence(Some("stopping")), PresenceState::Grace);
        assert_eq!(repo_presence(Some("stopped")), PresenceState::Offline);
        assert_eq!(repo_presence(None), PresenceState::Offline);
    }

    #[test]
    fn lane_presence_prioritizes_awaiting_input_and_progress_phase() {
        let lane: LaneInfo = serde_json::from_value(serde_json::json!({
            "address": {"repo": "vp", "name": "lead", "key": "vp/lane/lead"},
            "state": "running",
            "sessions": {"root": 1, "focused": 1, "sessions": [
                {"key": 1, "agent": "claude", "mode": "gui", "progress": {"phase": "working", "now": "testing", "error": false}}
            ]}
        }))
        .unwrap();
        assert_eq!(lane_presence(&lane, false), PresenceState::Reconnecting);
        assert_eq!(lane_presence(&lane, true), PresenceState::Grace);
        assert!(!is_sub_lane(&lane));
    }
}
