use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use super::on_sidebar::DaemonSettings;
use super::persist::Persist;
use crate::lane::conversation::LaneConversation;
use crate::lane::terminal::LaneTerminal;
use crate::pane::SidebarState;
use crate::settings::Settings;

pub(super) struct UiState {
    pub(super) settings: Settings,
    pub(super) persist: Persist,
    pub(super) sidebar_state: SidebarState,
    /// health poll が ActivitySnapshot を定期上書きするので、event loop 側で保持して毎回再適用する。
    pub(super) update_applying: bool,
    pub(super) auth_in_flight: Option<String>,
    pub(super) debuglog_watch_gen: Arc<AtomicU64>,
    pub(super) board_snapshots: HashMap<String, HashMap<String, serde_json::Value>>,
    pub(super) dev_mode: bool,
    pub(super) last_daemon_settings: Option<DaemonSettings>,
    pub(super) settings_seq: u64,
    pub(super) last_client_settings_seq: i64,
    pub(super) guards: Guards,
    pub(super) win: WindowState,
    pub(super) sessions: LaneSessions,
    pub(super) voice: Option<ActiveVoice>,
}

pub(super) struct ActiveVoice {
    pub(super) lane: String,
    pub(super) session: u32,
    pub(super) recording: crate::voice::recorder::Recording,
}

/// ⚠️ daemon 再起動では reset されない（共有 connection の再接続と次の Loaded に追随する）。
pub(super) struct Guards {
    pub(super) repo_spawn_triggered: HashSet<String>,
    pub(super) lane_respawn_triggered: HashSet<String>,
    pub(super) lanes_sub_active: HashSet<String>,
    pub(super) canvas_sub_active: HashSet<String>,
    pub(super) last_roster_push: HashMap<String, String>,
}

pub(super) struct WindowState {
    /// 起動時 size clamp の once-flag。macOS state restoration は初回 Resized で届くので、そこで min と照合する。
    /// 保存 geometry を復元した path では clamp を skip する（復元値を restoration race の小 size で上書きしないため）。
    pub(super) initial_size_clamp_done: bool,
    /// Native key-window state; false until the OS reports focus.
    pub(super) is_focused: bool,
    pub(super) last_focus_reported_lane: Option<String>,
}

pub(super) struct LaneSessions {
    pub(super) terminal_sessions: HashMap<String, LaneTerminal>,
    pub(super) conversation_sessions: HashMap<String, LaneConversation>,
}

impl UiState {
    pub(super) fn new(
        settings: Settings,
        persist: Persist,
        initial_dev_mode: bool,
        restored_geometry: Option<(f64, f64)>,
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
                initial_size_clamp_done: restored_geometry.is_some(),
                is_focused: false,
                last_focus_reported_lane: None,
            },
            sessions: LaneSessions {
                terminal_sessions: HashMap::new(),
                conversation_sessions: HashMap::new(),
            },
            voice: None,
        }
    }
}
