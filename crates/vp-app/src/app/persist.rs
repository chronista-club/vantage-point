use std::time::{Duration, Instant};

use crate::daemon_wire::LaneInfo;
use crate::session_state::{DisplayMode, SessionState, ShellLayout, WindowGeometry};

/// resize / move 中も throttle で save する。CloseRequested は SIGTERM / crash では来ないため。
pub(crate) const GEOMETRY_SAVE_THROTTLE: Duration = Duration::from_millis(500);

/// Pure logical window geometry snapshot captured from GPUI `Window`.
#[derive(Debug, Clone)]
pub(crate) struct WindowMetrics {
    pub(crate) width: f64,
    pub(crate) height: f64,
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) is_fullscreen: bool,
    pub(crate) monitor: Option<String>,
}

pub(crate) struct Persist {
    pub(crate) session: SessionState,
    pending_active_lane: Option<String>,
    last_geometry_save: Instant,
}

impl Persist {
    pub(crate) fn boot(instance_index: usize) -> Self {
        let mut session = SessionState::load(instance_index);
        session.set_open(true);
        session.save();
        Self::from_session(session)
    }

    pub(crate) fn from_session(session: SessionState) -> Self {
        Self {
            pending_active_lane: session.active_lane_address.clone(),
            session,
            // 起動直後の最初の Resized / Moved で throttle に引っかからないよう 1 秒前に置く
            last_geometry_save: Instant::now() - Duration::from_secs(1),
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_active_lane(&self) -> Option<&str> {
        self.pending_active_lane.as_deref()
    }

    pub(crate) fn restore_active_lane(&mut self, lanes: &[LaneInfo]) -> Option<String> {
        let matched = self
            .pending_active_lane
            .as_ref()
            .filter(|saved| lanes.iter().any(|l| &l.address.key() == *saved))
            .cloned()?;
        self.pending_active_lane = None;
        tracing::info!("session 復元: active_lane = {}", matched);
        Some(matched)
    }

    /// pending 未消費の間は session を書かない。書くと後続の throttle save や boot 窓の close が daemon 値を file に流し、user が最後に選んだ lane が消える。
    pub(crate) fn observe_daemon_active_lane(&mut self, addr: String) {
        if self.pending_active_lane.is_some() {
            tracing::debug!(
                "daemon の active lane ({addr}) は session に書かない（復元待ち {:?} を優先）",
                self.pending_active_lane
            );
            return;
        }
        self.session.active_lane_address = Some(addr);
    }

    pub(crate) fn activate(&mut self, address: &str) {
        self.session.active_lane_address = Some(address.to_string());
        self.session.save();
    }

    fn geometry_save_due(&mut self, now: Instant) -> bool {
        if now.duration_since(self.last_geometry_save) > GEOMETRY_SAVE_THROTTLE {
            self.last_geometry_save = now;
            true
        } else {
            false
        }
    }

    pub(crate) fn save_geometry_throttled(&mut self, metrics: WindowMetrics) {
        if self.geometry_save_due(Instant::now()) {
            self.record_window(metrics);
            self.session.save();
        }
    }

    pub(crate) fn save_on_close(&mut self, metrics: WindowMetrics) -> Option<&WindowGeometry> {
        self.record_window(metrics);
        self.finish_close();
        self.session.window_geometry()
    }

    /// Application quit preserves open=true, so all still-open windows restore next launch.
    pub(crate) fn save_on_quit(&mut self, metrics: WindowMetrics) {
        self.record_window(metrics);
        self.finish_quit();
    }

    fn finish_quit(&mut self) {
        self.session.save();
    }

    fn finish_close(&mut self) {
        self.session.set_open(false);
        self.session.save();
    }

    pub(crate) fn save_shell_layout(&mut self, layout: ShellLayout) {
        self.session.set_shell_layout(layout);
        self.session.save();
    }

    pub(crate) fn save_theme(&mut self, id: creo_ui_gpui::CreoThemeId) -> bool {
        if self.session.theme.as_deref() == Some(id.as_str()) {
            return false;
        }
        self.session.theme = Some(id.as_str().to_string());
        self.session.save();
        true
    }

    pub(crate) fn clear_theme(&mut self) -> bool {
        if self.session.theme.take().is_none() {
            return false;
        }
        self.session.save();
        true
    }

    pub(crate) fn save(&mut self) {
        self.session.save();
    }

    pub(crate) fn note_repo_order(&mut self, order: Vec<String>) -> bool {
        if self.session.currents_order.as_ref() == Some(&order) {
            return false;
        }
        self.session.currents_order = Some(order);
        self.session.save();
        true
    }

    pub(crate) fn note_repo_expanded(&mut self, path: &str, expanded: bool) -> bool {
        if self.session.repo_expanded(path) == Some(expanded) {
            return false;
        }
        self.session.set_repo_expanded(path.to_string(), expanded);
        self.session.save();
        true
    }

    /// 全画面中は fullscreen frame で windowed 座標を潰さず、mode + monitor だけ更新して直前の windowed 座標を保持する。
    fn record_window(&mut self, metrics: WindowMetrics) {
        if metrics.is_fullscreen {
            self.session
                .set_display_mode(DisplayMode::Fullscreen, metrics.monitor);
            return;
        }
        self.session.set_window_geometry(WindowGeometry {
            width: metrics.width,
            height: metrics.height,
            x: metrics.x,
            y: metrics.y,
            monitor: metrics.monitor,
            display_mode: DisplayMode::Windowed,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lane(repo: &str, name: &str) -> LaneInfo {
        serde_json::from_value(serde_json::json!({
            "address": {"repo": repo, "name": name, "key": format!("{repo}/lane/{name}")}
        }))
        .expect("LaneInfo deserialize")
    }

    fn saved(instance: usize) -> Option<SessionState> {
        let p = SessionState::path(instance).expect("state dir");
        let s = std::fs::read_to_string(p).ok()?;
        Some(serde_json::from_str(&s).expect("session json"))
    }

    fn with_active(addr: &str) -> SessionState {
        let mut s = SessionState::default();
        s.active_lane_address = Some(addr.to_string());
        s
    }

    #[test]
    fn boot_marks_open_and_saves_immediately() {
        let _env = crate::test_env::state_dir();
        let p = Persist::boot(0);
        assert!(p.session.open);
        assert!(saved(0).expect("saved at boot").open);
        assert_eq!(p.pending_active_lane(), None);
    }

    #[test]
    fn boot_parks_saved_lane_as_pending() {
        let _env = crate::test_env::state_dir();
        with_active("vp/lane/sub-a").save();
        let p = Persist::boot(0);
        assert_eq!(p.pending_active_lane(), Some("vp/lane/sub-a"));
        assert_eq!(
            p.session.active_lane_address.as_deref(),
            Some("vp/lane/sub-a")
        );
    }

    #[test]
    fn restore_consumes_pending_once_when_lanes_contain_it() {
        let mut p = Persist::from_session(with_active("vp/lane/sub-a"));
        let lanes = [lane("vp", "root"), lane("vp", "sub-a")];
        assert_eq!(
            p.restore_active_lane(&lanes).as_deref(),
            Some("vp/lane/sub-a")
        );
        assert_eq!(p.pending_active_lane(), None);
        assert_eq!(p.restore_active_lane(&lanes), None);
    }

    #[test]
    fn restore_keeps_pending_when_snapshot_is_another_repo() {
        let mut p = Persist::from_session(with_active("vp/lane/sub-a"));
        assert_eq!(p.restore_active_lane(&[lane("other", "root")]), None);
        assert_eq!(p.pending_active_lane(), Some("vp/lane/sub-a"));
        assert_eq!(p.restore_active_lane(&[]), None);
        assert_eq!(p.pending_active_lane(), Some("vp/lane/sub-a"));
    }

    #[test]
    fn observe_daemon_active_lane_keeps_saved_value_while_pending() {
        let _env = crate::test_env::state_dir();
        let mut p = Persist::from_session(with_active("vp/lane/sub-a"));
        p.observe_daemon_active_lane("vp/lane/root".to_string());
        assert_eq!(
            p.session.active_lane_address.as_deref(),
            Some("vp/lane/sub-a"),
            "復元待ちの間は daemon 値で上書きしない"
        );
        assert_eq!(p.pending_active_lane(), Some("vp/lane/sub-a"));
        assert!(saved(0).is_none(), "observe だけでは書かない");
        p.finish_close();
        assert_eq!(
            saved(0).expect("saved").active_lane_address.as_deref(),
            Some("vp/lane/sub-a")
        );
    }

    #[test]
    fn observe_daemon_active_lane_adopts_when_nothing_pending() {
        let _env = crate::test_env::state_dir();
        let mut p = Persist::from_session(SessionState::default());
        assert_eq!(p.pending_active_lane(), None);
        p.observe_daemon_active_lane("vp/lane/root".to_string());
        assert_eq!(
            p.session.active_lane_address.as_deref(),
            Some("vp/lane/root")
        );
        assert!(saved(0).is_none(), "observe だけでは書かない");
        p.finish_close();
        assert_eq!(
            saved(0).expect("saved").active_lane_address.as_deref(),
            Some("vp/lane/root")
        );
    }

    #[test]
    fn restore_then_activate_persists_saved_lane_not_daemon_lane() {
        let _env = crate::test_env::state_dir();
        let mut p = Persist::from_session(with_active("vp/lane/sub-a"));
        p.observe_daemon_active_lane("other/lane/root".to_string());
        assert_eq!(p.restore_active_lane(&[lane("other", "root")]), None);
        p.finish_close();
        assert_eq!(
            saved(0).expect("saved").active_lane_address.as_deref(),
            Some("vp/lane/sub-a")
        );
        let restored = p
            .restore_active_lane(&[lane("vp", "root"), lane("vp", "sub-a")])
            .expect("restored");
        p.activate(&restored);
        assert_eq!(
            saved(0).expect("saved").active_lane_address.as_deref(),
            Some("vp/lane/sub-a")
        );
        p.observe_daemon_active_lane("vp/lane/root".to_string());
        assert_eq!(
            p.session.active_lane_address.as_deref(),
            Some("vp/lane/root")
        );
    }

    #[test]
    fn activate_mirrors_and_saves() {
        let _env = crate::test_env::state_dir();
        let mut p = Persist::from_session(SessionState::default());
        p.activate("vp/lane/sub-b");
        assert_eq!(
            p.session.active_lane_address.as_deref(),
            Some("vp/lane/sub-b")
        );
        assert_eq!(
            saved(0).expect("saved").active_lane_address.as_deref(),
            Some("vp/lane/sub-b")
        );
    }

    #[test]
    fn geometry_save_throttle_window() {
        let mut p = Persist::from_session(SessionState::default());
        let t0 = Instant::now();
        assert!(p.geometry_save_due(t0));
        assert!(!p.geometry_save_due(t0 + Duration::from_millis(100)));
        assert!(!p.geometry_save_due(t0 + Duration::from_millis(500)));
        assert!(p.geometry_save_due(t0 + Duration::from_millis(501)));
        assert!(!p.geometry_save_due(t0 + Duration::from_millis(900)));
    }

    #[test]
    fn three_windows_keep_independent_state_and_only_open_windows_restore_after_quit() {
        let _env = crate::test_env::state_dir();
        let mut first = Persist::boot(0);
        let mut second = Persist::boot(1);
        let mut third = Persist::boot(2);
        first.activate("vp/lane/first");
        second.activate("vp/lane/second");
        third.activate("vp/lane/third");
        first.finish_close();
        second.finish_quit();
        third.finish_quit();
        assert!(!saved(0).unwrap().open);
        assert_eq!(SessionState::open_secondary_indices(), vec![1, 2]);
        assert_eq!(
            saved(1).unwrap().active_lane_address.as_deref(),
            Some("vp/lane/second")
        );
        assert_eq!(
            saved(2).unwrap().active_lane_address.as_deref(),
            Some("vp/lane/third")
        );
        assert_eq!(
            Persist::boot(1).pending_active_lane(),
            Some("vp/lane/second")
        );
        assert_eq!(
            Persist::boot(2).pending_active_lane(),
            Some("vp/lane/third")
        );
    }

    #[test]
    fn close_writes_open_false() {
        let _env = crate::test_env::state_dir();
        let mut p = Persist::boot(0);
        assert!(saved(0).expect("boot").open);
        p.finish_close();
        assert!(!saved(0).expect("closed").open);
    }

    #[test]
    fn shell_layout_saves() {
        let _env = crate::test_env::state_dir();
        let mut p = Persist::from_session(SessionState::default());
        p.save_shell_layout(ShellLayout {
            sidebar_width: 300.0,
            sidebar_form: crate::session_state::SidebarForm::Slim,
            right_sidebar_open: true,
            right_sidebar_pct: Some(30.0),
            rrail_drawer_width: Some(412.0),
        });
        let s = saved(0).expect("saved");
        let l = s.shell_layout().expect("layout");
        assert_eq!(l.sidebar_width, 300.0);
        assert!(l.right_sidebar_open);
        assert_eq!(l.right_sidebar_pct, Some(30.0));
        assert_eq!(l.rrail_drawer_width, Some(412.0));
    }

    #[test]
    fn note_repo_order_saves_only_on_change() {
        let _env = crate::test_env::state_dir();
        let mut p = Persist::from_session(SessionState::default());
        let order = vec!["/w/b".to_string(), "/w/a".to_string()];
        assert!(p.note_repo_order(order.clone()));
        assert_eq!(saved(0).expect("saved").currents_order, Some(order.clone()));
        std::fs::remove_file(SessionState::path(0).unwrap()).unwrap();
        assert!(!p.note_repo_order(order));
        assert!(saved(0).is_none());
        let order2 = vec!["/w/a".to_string(), "/w/b".to_string()];
        assert!(p.note_repo_order(order2.clone()));
        assert_eq!(saved(0).expect("saved").currents_order, Some(order2));
    }

    #[test]
    fn note_repo_expanded_saves_only_on_change() {
        let _env = crate::test_env::state_dir();
        let mut p = Persist::from_session(SessionState::default());
        assert!(p.note_repo_expanded("/w/vp", true));
        assert_eq!(saved(0).expect("saved").repo_expanded("/w/vp"), Some(true));
        std::fs::remove_file(SessionState::path(0).unwrap()).unwrap();
        assert!(!p.note_repo_expanded("/w/vp", true));
        assert!(saved(0).is_none());
        assert!(p.note_repo_expanded("/w/vp", false));
        assert_eq!(saved(0).expect("saved").repo_expanded("/w/vp"), Some(false));
    }

    #[test]
    fn save_flushes_sidebar_ipc_mutations() {
        let _env = crate::test_env::state_dir();
        let mut p = Persist::from_session(SessionState::default());
        p.session.set_repo_expanded("/w/vp", true);
        p.session.currents_order = Some(vec!["/w/b".into(), "/w/a".into()]);
        assert!(saved(0).is_none());
        p.save();
        let s = saved(0).expect("saved");
        assert_eq!(s.repo_expanded("/w/vp"), Some(true));
        assert_eq!(
            s.currents_order.as_deref(),
            Some(&["/w/b".to_string(), "/w/a".to_string()][..])
        );
    }

    // Memory: mem_1Ci5DPcraNqsGro5LcckCt
    #[test]
    fn save_theme_persists_per_window_only_when_changed() {
        use creo_ui_gpui::CreoThemeId;

        let _env = crate::test_env::state_dir();
        let mut win0 = Persist::boot(0);
        let mut win1 = Persist::boot(1);

        assert!(win0.save_theme(CreoThemeId::SoraDark));
        assert_eq!(saved(0).unwrap().theme_id(), Some(CreoThemeId::SoraDark));
        assert_eq!(saved(1).unwrap().theme_id(), None);

        // 同じテーマの再保存は disk I/O しない
        std::fs::remove_file(SessionState::path(0).unwrap()).unwrap();
        assert!(!win0.save_theme(CreoThemeId::SoraDark));
        assert!(saved(0).is_none());

        // 別ウィンドウは独立したテーマを持てる
        assert!(win1.save_theme(CreoThemeId::MintLight));
        assert_eq!(saved(1).unwrap().theme_id(), Some(CreoThemeId::MintLight));

        // 上書きクリアで None（Default 追随）に戻り、未上書きへの再クリアは保存しない
        assert!(win1.clear_theme());
        assert_eq!(saved(1).unwrap().theme_id(), None);
        std::fs::remove_file(SessionState::path(1).unwrap()).unwrap();
        assert!(!win1.clear_theme());
        assert!(saved(1).is_none());
    }
}
