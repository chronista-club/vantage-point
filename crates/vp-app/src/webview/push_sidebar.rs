//! main とは bundle が別で module state を共有できないため、sidebar は自分の受け口 `window.vpSidebarDispatch` を持つ。

use wry::WebView;

use crate::generated::sidebar_ipc::IpcEventEnvelope;
use crate::pane::SidebarState;

/// guard は消さない: bundle 評価前に撃つ窓があり JS が居ない。sidebar は変化のたびに撃ち直すので次の push で埋まる。
fn push(sidebar: &WebView, msg: &IpcEventEnvelope) {
    let json = match serde_json::to_string(msg) {
        Ok(j) => j,
        Err(e) => {
            tracing::error!("sidebar push envelope の serialize に失敗: {e}");
            return;
        }
    };
    let script = format!("window.vpSidebarDispatch && window.vpSidebarDispatch({json})");
    if let Err(e) = sidebar.evaluate_script(&script) {
        tracing::warn!("vpSidebarDispatch script failed: {e}");
    }
}

pub(crate) fn state(sidebar: &WebView, state: &crate::pane::SidebarState) {
    let value = match serde_json::to_value(state) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("SidebarState serialize 失敗: {e}");
            return;
        }
    };
    push(
        sidebar,
        &IpcEventEnvelope::SidebarState(crate::generated::sidebar_ipc::SidebarState {
            state: value,
        }),
    );
}

pub(crate) fn error(sidebar: &WebView, message: &str) {
    push(
        sidebar,
        &IpcEventEnvelope::SidebarError(crate::generated::sidebar_ipc::SidebarError {
            message: message.to_string(),
        }),
    );
}

pub(crate) fn sub_create_result(
    sidebar: &WebView,
    repo_path: String,
    name: String,
    error: Option<String>,
) {
    push(
        sidebar,
        &IpcEventEnvelope::SubCreateResult(crate::generated::sidebar_ipc::SubCreateResult {
            repo_path,
            name,
            error,
        }),
    );
}

pub(crate) fn stands_result(
    sidebar: &WebView,
    repo_path: String,
    agents: &[crate::daemon_wire::AgentInfo],
    error: Option<String>,
) {
    let agents = agents
        .iter()
        .filter_map(|s| match serde_json::to_value(s) {
            Ok(v) => Some(v),
            Err(e) => {
                tracing::warn!("AgentInfo の serialize に失敗（この 1 件を省く）: {e}");
                None
            }
        })
        .collect();
    push(
        sidebar,
        &IpcEventEnvelope::AgentsResult(crate::generated::sidebar_ipc::AgentsResult {
            repo_path,
            agents,
            error,
        }),
    );
}

pub(crate) fn wire_result(sidebar: &WebView, payload: serde_json::Value) {
    push(
        sidebar,
        &IpcEventEnvelope::WireResult(crate::generated::sidebar_ipc::WireResult { payload }),
    );
}

pub(crate) fn settings_result(
    sidebar: &WebView,
    result: crate::generated::sidebar_ipc::SettingsResult,
) {
    push(sidebar, &IpcEventEnvelope::SettingsResult(result));
}

pub(crate) fn update_check_result(
    sidebar: &WebView,
    result: crate::generated::sidebar_ipc::UpdateCheckResult,
) {
    push(sidebar, &IpcEventEnvelope::UpdateCheckResult(result));
}

pub(crate) fn push_sidebar_state(sidebar: &WebView, state: &SidebarState) {
    self::state(sidebar, state);
}

pub(crate) fn local_urls_result(
    sidebar: &WebView,
    result: crate::generated::sidebar_ipc::LocalUrlsResult,
) {
    push(sidebar, &IpcEventEnvelope::LocalUrlsResult(result));
}

pub(crate) fn actions_refresh_result(
    sidebar: &WebView,
    result: crate::generated::sidebar_ipc::ActionsRefreshResult,
) {
    push(sidebar, &IpcEventEnvelope::ActionsRefreshResult(result));
}
