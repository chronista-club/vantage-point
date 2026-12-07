use tao::dpi::LogicalSize;

use super::boot::Boot;
use super::lane_view::resolve_repo_path_for_lane;
use super::state::UiState;
use super::update_pane_bounds;
use super::{DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH};
use crate::webview::push_main;

pub(super) fn close_requested(ui: &mut UiState, boot: &Boot) {
    tracing::info!("Window close requested");
    // 明示的に閉じた window は open=false を記録する。強制 kill / crash では CloseRequested が来ないので open=true のまま復元される。
    if let Some(g) = ui.persist.save_on_close(&boot.window) {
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

pub(super) fn resized(ui: &mut UiState, boot: &Boot, size: tao::dpi::PhysicalSize<u32>) {
    let scale = boot.window.scale_factor();
    // 初回 Resized = macOS state restoration 適用後の frame。min 未満なら default に force-resize する。
    if !ui.win.initial_size_clamp_done {
        ui.win.initial_size_clamp_done = true;
        let logical = size.to_logical::<f64>(scale);
        if logical.width < MIN_WINDOW_WIDTH || logical.height < MIN_WINDOW_HEIGHT {
            tracing::info!(
                "vp-app: 起動時 window size ({}x{}) が min 未満 → {}x{} に矯正",
                logical.width,
                logical.height,
                DEFAULT_WINDOW_WIDTH,
                DEFAULT_WINDOW_HEIGHT
            );
            boot.window.set_inner_size(LogicalSize::new(
                DEFAULT_WINDOW_WIDTH,
                DEFAULT_WINDOW_HEIGHT,
            ));
            return;
        }
    }
    update_pane_bounds(&boot.webview, size, scale);
    ui.persist.save_geometry_throttled(&boot.window);
}

pub(super) fn moved(ui: &mut UiState, boot: &Boot) {
    ui.persist.save_geometry_throttled(&boot.window);
}

pub(super) fn focused(ui: &mut UiState, boot: &Boot, focused: bool) {
    ui.win.is_focused = focused;
    tracing::debug!("window focus changed: is_focused={}", focused);
    // focus-loss は無視する（次に focus を得た window が上書きするため）。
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
    _boot: &Boot,
    sidebar_width: f64,
    sidebar_form: String,
    right_sidebar_open: bool,
    right_sidebar_pct: Option<f64>,
) {
    use crate::session_state::{ShellLayout, SidebarForm};
    ui.persist.save_shell_layout(ShellLayout {
        sidebar_width,
        // 未知の形は full に倒す（版ズレで「開けない sidebar」を作らない）
        sidebar_form: if sidebar_form == "slim" {
            SidebarForm::Slim
        } else {
            SidebarForm::Full
        },
        right_sidebar_open,
        right_sidebar_pct,
    });
}

pub(super) fn menu_clicked(ui: &mut UiState, boot: &Boot, id: muda::MenuId) {
    if id == boot.menu_ids.open_file {
        tracing::info!("File menu: code pane toggle 要求");
        push_main::code_toggle(&boot.webview);
    } else if id == boot.menu_ids.open_devtools {
        if ui.dev_mode {
            boot.webview.open_devtools();
            tracing::info!("DevTools open");
        } else {
            tracing::warn!("Open DevTools clicked but dev_mode=false (gated)");
        }
    } else if id == boot.menu_ids.reload_webview {
        if ui.dev_mode {
            if let Err(e) = boot.webview.evaluate_script("location.reload()") {
                tracing::warn!("Reload WebView 失敗: {}", e);
            } else {
                tracing::info!("Reload WebView (location.reload)");
            }
        } else {
            tracing::warn!("Reload WebView clicked but dev_mode=false (gated)");
        }
    } else {
        tracing::debug!("MenuClicked: 未処理の id = {:?}", id);
    }
}
