use super::boot::WindowRuntime;
use super::lane_view::resolve_repo_path_for_lane;
use super::persist::WindowMetrics;
use super::state::UiState;

pub(crate) fn close_requested(ui: &mut UiState, boot: &WindowRuntime, metrics: WindowMetrics) {
    tracing::info!("Window close requested");
    if let Some(g) = ui.persist.save_on_close(metrics) {
        tracing::info!(
            "session save [instance={}]: window geometry ({}x{} @ {},{}, monitor={:?}, mode={:?}), open=false",
            boot.instance_index,
            g.width,
            g.height,
            g.x,
            g.y,
            g.monitor.as_deref(),
            g.display_mode
        );
    }
}

pub(crate) fn bounds_changed(ui: &mut UiState, metrics: WindowMetrics) {
    ui.persist.save_geometry_throttled(metrics);
}

pub(crate) fn focused(ui: &mut UiState, boot: &WindowRuntime, focused: bool) {
    ui.win.is_focused = focused;
    tracing::debug!("window focus changed: is_focused={}", focused);
    if focused
        && let Some(address) = ui.sidebar_state.active_lane_address.clone()
        && ui.win.last_focus_reported_lane.as_deref() != Some(address.as_str())
        && let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &address)
    {
        ui.win.last_focus_reported_lane = Some(address.clone());
        let conn = boot.daemon_conn.clone();
        boot.rt_handle.spawn(async move {
            let result = match conn.control().await {
                Ok(control) => control.set_active_lane(path, address).await,
                Err(e) => Err(e),
            };
            if let Err(e) = result {
                tracing::warn!("focus→set_active_lane failed: {}", e);
            }
        });
    }
}

pub(super) fn shell_layout(
    ui: &mut UiState,
    sidebar_width: f64,
    sidebar_form: String,
    right_sidebar_open: bool,
    right_sidebar_pct: Option<f64>,
    rrail_drawer_width: Option<f64>,
) {
    use crate::session_state::{ShellLayout, SidebarForm};
    ui.persist.save_shell_layout(ShellLayout {
        sidebar_width,
        sidebar_form: if sidebar_form == "slim" {
            SidebarForm::Slim
        } else {
            SidebarForm::Full
        },
        right_sidebar_open,
        right_sidebar_pct,
        rrail_drawer_width,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::persist::Persist;
    use crate::session_state::{SessionState, SidebarForm};
    use crate::settings::Settings;

    #[test]
    fn shell_layout_persists_slim_and_falls_back_unknown_to_full() {
        let _env = crate::test_env::state_dir();
        let mut ui = UiState::new(
            Settings::default(),
            Persist::from_session(SessionState::default()),
            false,
            None,
        );
        shell_layout(&mut ui, 280.0, "slim".into(), false, None, Some(420.0));
        assert_eq!(
            ui.persist.session.shell_layout().unwrap().sidebar_form,
            SidebarForm::Slim
        );
        assert_eq!(
            ui.persist
                .session
                .shell_layout()
                .unwrap()
                .rrail_drawer_width,
            Some(420.0)
        );
        shell_layout(
            &mut ui,
            320.0,
            "unknown-future-form".into(),
            true,
            Some(30.0),
            None,
        );
        assert_eq!(
            ui.persist.session.shell_layout().unwrap().sidebar_form,
            SidebarForm::Full
        );
    }
}
