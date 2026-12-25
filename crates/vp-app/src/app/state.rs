use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};

use super::on_sidebar::DaemonSettings;
use super::persist::Persist;
use crate::chat::model::ChatState;
use crate::lane::conversation::LaneConversation;
use crate::lane::terminal::LaneTerminal;
use crate::pane::SidebarState;
use crate::settings::Settings;
use crate::terminal::emulator::{DEFAULT_COLS, DEFAULT_ROWS, TerminalEmulator, TerminalPalette};

pub(crate) struct UiState {
    pub(crate) settings: Settings,
    pub(crate) persist: Persist,
    pub(crate) sidebar_state: SidebarState,
    /// health poll が ActivitySnapshot を定期上書きするので、event loop 側で保持して毎回再適用する。
    pub(crate) update_applying: bool,
    pub(crate) auth_in_flight: Option<String>,
    pub(crate) debuglog_watch_gen: Arc<AtomicU64>,
    pub(crate) board_snapshots: HashMap<String, HashMap<String, serde_json::Value>>,
    pub(crate) board_open: bool,
    pub(crate) viewing_lanes_section: bool,
    pub(crate) boot_epoch_ms: i64,
    pub(crate) dev_mode: bool,
    pub(crate) last_daemon_settings: Option<DaemonSettings>,
    pub(crate) settings_seq: u64,
    pub(crate) last_client_settings_seq: i64,
    pub(crate) guards: Guards,
    pub(crate) win: WindowState,
    pub(crate) sessions: LaneSessions,
    pub(crate) voice: Option<ActiveVoice>,
    // Wave 2-A native GPUI full conversation state per (lane, session)
    pub(crate) chat_models: HashMap<String, HashMap<u32, ChatState>>,
    pub(crate) wire_unread_counts: HashMap<String, usize>,
    pub(crate) last_error: Option<String>,
    pub(crate) last_local_urls: Option<crate::generated::sidebar_ipc::LocalUrlsResult>,
    pub(crate) last_update_check: Option<crate::generated::sidebar_ipc::UpdateCheckResult>,
    pub(crate) last_actions_refresh: Option<crate::generated::sidebar_ipc::ActionsRefreshResult>,
    pub(crate) last_agents_by_repo: HashMap<String, Vec<crate::daemon_wire::AgentInfo>>,
    pub(crate) last_prs_by_lane: HashMap<String, serde_json::Value>,
    pub(crate) last_code_entries_by_lane: HashMap<String, (Vec<crate::file_explorer::Entry>, bool)>,
    pub(crate) last_code_file: Option<(String, String, serde_json::Value)>,
    pub(crate) last_debug_log: HashMap<String, Vec<String>>,
    pub(crate) last_voice_result: Option<(String, u32, Result<String, String>)>,
    pub(crate) last_midi_use_result: Option<serde_json::Value>,
    pub(crate) connected_midi_ports: std::collections::BTreeMap<String, ConnectedMidiPort>,
    pub(crate) last_device_activity: Option<DeviceActivity>,
    pub(crate) last_terminal_bytes: HashMap<String, usize>,
    // Wave 4: native GPUI PTY terminal emulators keyed by (lane, session)
    pub(crate) terminal_emulators: HashMap<(String, u32), Arc<Mutex<TerminalEmulator>>>,
    pub(crate) pending_clipboard_writes: Vec<String>,
    pub(crate) terminal_palette: TerminalPalette,
    /// Lanes with an in-flight `lane_slot_new` RPC so concurrent `LanesLoaded` won't drop the
    /// newly spawned `terminal_sessions` subscription before the first TUI slot appears in roster.
    pub(crate) pending_new_tui_lanes: HashSet<String>,
    /// lane ごとの「`+` から作って、まだ session 一覧に届いていない数」。届いた新しい session を
    /// Workspace が solo にするのに使う（外部 CLI で増えた session は solo にしない）。失敗したら減らす。
    pub(crate) pending_new_sessions: HashMap<String, usize>,
    /// 会話の分岐の結果を待っている session（lane・session）。
    pub(crate) forks_in_flight: std::collections::HashSet<(String, u32)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConnectedMidiPort {
    pub(crate) port_name: String,
    pub(crate) has_input: bool,
    pub(crate) has_output: bool,
    pub(crate) held: bool,
    pub(crate) hold_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeviceActivity {
    pub(crate) kind: String,
    pub(crate) source: String,
    pub(crate) summary: String,
    pub(crate) seq: u64,
}

pub(crate) struct ActiveVoice {
    pub(crate) lane: String,
    pub(crate) session: u32,
    pub(crate) recording: crate::voice::recorder::Recording,
}

/// ⚠️ daemon 再起動では reset されない（共有 connection の再接続と次の Loaded に追随する）。
pub(crate) struct Guards {
    pub(crate) repo_spawn_triggered: HashSet<String>,
    pub(crate) lane_respawn_triggered: HashSet<String>,
    pub(crate) lanes_sub_active: HashSet<String>,
    pub(crate) canvas_sub_active: HashSet<String>,
    pub(crate) last_roster_push: HashMap<String, String>,
}

pub(crate) struct WindowState {
    /// Native key-window state; false until the OS reports focus.
    pub(crate) is_focused: bool,
    pub(crate) last_focus_reported_lane: Option<String>,
}

pub(crate) struct LaneSessions {
    pub(crate) terminal_sessions: HashMap<String, LaneTerminal>,
    pub(crate) conversation_sessions: HashMap<String, LaneConversation>,
}

impl UiState {
    pub(crate) fn new(
        settings: Settings,
        persist: Persist,
        initial_dev_mode: bool,
        _restored_geometry: Option<(f64, f64)>,
    ) -> Self {
        let sidebar_state = SidebarState {
            currents_order: persist.session.currents_order.clone(),
            ..SidebarState::default()
        };
        Self {
            settings,
            persist,
            sidebar_state,
            update_applying: false,
            auth_in_flight: None,
            debuglog_watch_gen: Arc::new(AtomicU64::new(0)),
            board_snapshots: HashMap::new(),
            board_open: false,
            viewing_lanes_section: true,
            boot_epoch_ms: chrono::Utc::now().timestamp_millis(),
            dev_mode: initial_dev_mode,
            last_daemon_settings: None,
            settings_seq: 0,
            last_client_settings_seq: 0,
            guards: Guards {
                repo_spawn_triggered: HashSet::new(),
                lane_respawn_triggered: HashSet::new(),
                lanes_sub_active: HashSet::new(),
                canvas_sub_active: HashSet::new(),
                last_roster_push: HashMap::new(),
            },
            win: WindowState {
                is_focused: true,
                last_focus_reported_lane: None,
            },
            sessions: LaneSessions {
                terminal_sessions: HashMap::new(),
                conversation_sessions: HashMap::new(),
            },
            voice: None,
            chat_models: HashMap::new(),
            wire_unread_counts: HashMap::new(),
            last_error: None,
            last_local_urls: None,
            last_update_check: None,
            last_actions_refresh: None,
            last_agents_by_repo: HashMap::new(),
            last_prs_by_lane: HashMap::new(),
            last_code_entries_by_lane: HashMap::new(),
            last_code_file: None,
            last_debug_log: HashMap::new(),
            last_voice_result: None,
            last_midi_use_result: None,
            connected_midi_ports: std::collections::BTreeMap::new(),
            last_device_activity: None,
            last_terminal_bytes: HashMap::new(),
            terminal_emulators: HashMap::new(),
            pending_clipboard_writes: Vec::new(),
            terminal_palette: TerminalPalette::default(),
            pending_new_tui_lanes: HashSet::new(),
            pending_new_sessions: HashMap::new(),
            forks_in_flight: std::collections::HashSet::new(),
        }
    }

    pub(crate) fn ensure_terminal_emulator(
        &mut self,
        lane: &str,
        session: u32,
    ) -> Arc<Mutex<TerminalEmulator>> {
        self.terminal_emulators
            .entry((lane.to_string(), session))
            .or_insert_with(|| {
                Arc::new(Mutex::new(TerminalEmulator::new(
                    DEFAULT_COLS,
                    DEFAULT_ROWS,
                )))
            })
            .clone()
    }

    /// Returns `true` if `TerminalOutput` for `lane` should be accepted.
    ///
    /// Rejects delayed output arriving for a lane that has already been removed from
    /// `lanes_by_repo`, while accepting all session output on live lanes (including GUI→TUI
    /// transitions and brand-new UI/CLI slots whose initial daemon replay races ahead of
    /// `LanesLoaded`).
    pub(crate) fn accepts_terminal_output(&self, lane: &str) -> bool {
        if self.sidebar_state.lanes_by_repo.is_empty() {
            return true;
        }
        self.sidebar_state
            .lanes_by_repo
            .values()
            .flatten()
            .any(|l| l.address.key() == lane)
    }

    pub(crate) fn remove_terminal_emulator(&mut self, lane: &str, session: u32) {
        self.terminal_emulators.remove(&(lane.to_string(), session));
    }

    pub(crate) fn remove_terminal_emulators_for_lane(&mut self, lane: &str) {
        self.terminal_emulators.retain(|(l, _), _| l != lane);
    }
}
