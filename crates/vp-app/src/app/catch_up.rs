use super::boot::Boot;
use super::lane_view::{
    lane_is_chat, push_active_view, push_session_list, resolve_repo_path_for_lane,
    session_list_payload, term_sessions_of,
};
use super::state::UiState;
use crate::daemon::conn::daemon_repo_request;
use crate::webview::push_main;
use crate::webview::push_sidebar::push_sidebar_state;

/// bundle 評価前に撃った push は受け口 (window.vpDispatch) が居ないので届かない。ここで現在の状態を丸ごと撃ち直す（全部 idempotent）。
/// 新しい面を足したらここに replay を 1 行足す。
pub(super) fn webview_ready(ui: &mut UiState, boot: &Boot) {
    // 空の通知も復元完了の合図。到着前の JS が保存済み状態を上書きしないようにする。
    push_main::pane_stow(&boot.webview, &ui.persist.session.pane_stow);
    push_sidebar_state(&boot.webview, &ui.sidebar_state);
    for (_repo_path, lanes) in ui.sidebar_state.lanes_by_repo.clone().iter() {
        for lane in lanes {
            let addr_str = lane.address.key();
            for (session, is_root) in term_sessions_of(lane) {
                push_main::ensure_lane(&boot.webview, &addr_str, session, is_root);
            }
            // boot 窓の push は届かないのに指紋だけ残るので、ここでは指紋を無視して roster を撃ち直す。
            if let Some(sessions) = lane.sessions.as_ref() {
                push_session_list(
                    &boot.webview,
                    &addr_str,
                    &session_list_payload(&addr_str, sessions),
                );
            }
            // window.vpTerminal 未定義の間の evaluate_script は silent no-op で、terminal replay は一度きり。demand を撃ち直して replay を取り直す。
            if !term_sessions_of(lane).is_empty()
                && let Some(path) = resolve_repo_path_for_lane(&ui.sidebar_state, &addr_str)
            {
                let lane_for_req = addr_str.clone();
                let conn = boot.daemon_conn.clone();
                boot.rt_handle.spawn(async move {
                    if let Err(e) = daemon_repo_request(
                        &conn,
                        &path,
                        "terminal_demand_start",
                        // 準備前に届いた replay は捨てているので、server の変化なし判定を越えて流し直しを明示要求する。
                        serde_json::json!({ "lane": lane_for_req, "replay": true }),
                    )
                    .await
                    {
                        tracing::debug!(
                            "WebviewReady: terminal demand 再要求に失敗（次の契機で再試行）: {e}"
                        );
                    }
                });
            }
        }
    }
    if let Some(addr) = ui.sidebar_state.active_lane_address.clone() {
        let is_chat = lane_is_chat(&ui.sidebar_state, &addr);
        push_main::show_lane(&boot.webview, Some(&addr), is_chat);
    }
    // setActivePane も起動 race で落ちるが、JS 側の active lane を埋める唯一の経路。冪等なので毎回再発行する。
    // ⚠️ Devices 中（active lane = None）も撃つ — 撃たないと reload 後に sidebar は /devices に揃うのに Main Canvas は
    // 既定の lane-focus のまま残り、Rust も「既に Devices」で devices:select を捨てるので戻せない。
    // 何も選んでいない時は撃たない（既定の lane-focus の「Lane が選択されていません」を empty に替えない）。
    if replays_active_view(&ui.sidebar_state) {
        push_active_view(&boot.webview, &ui.sidebar_state);
    }
    push_main::render_devices(&boot.webview, &ui.sidebar_state.devices);
    match ui.persist.session.shell_layout().cloned() {
        Some(layout) => {
            tracing::info!("shell layout 復元: {layout:?}");
            push_main::shell_layout(&boot.webview, &layout);
        }
        None => tracing::info!("shell layout 復元: 保存なし（既定のまま）"),
    }
    // 全 repo 分を撃つ。webview は (repo, lane) で箱を持つので、active repo だけだと切替先の board が空のままになる。
    for boards in ui.board_snapshots.values() {
        for message in boards.values() {
            push_main::board_message(&boot.webview, message.clone());
        }
    }
}

/// WebviewReady で setActivePane を撃ち直すか。lane か Devices を選んでいる時だけ。
fn replays_active_view(state: &crate::pane::SidebarState) -> bool {
    state.active_lane_address.is_some() || state.devices_active
}

#[cfg(test)]
mod tests {
    use super::replays_active_view;
    use crate::pane::SidebarState;

    #[test]
    fn reload_replays_the_devices_pane_too() {
        assert!(!replays_active_view(&SidebarState::default()));
        assert!(replays_active_view(&SidebarState {
            active_lane_address: Some("vp/lane/lead".into()),
            ..Default::default()
        }));
        // Devices 中は active lane が None。撃たないと reload 後の Main Canvas が lane-focus に残る。
        assert!(replays_active_view(&SidebarState {
            devices_active: true,
            ..Default::default()
        }));
    }
}
