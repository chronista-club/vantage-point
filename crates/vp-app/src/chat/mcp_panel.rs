//! Engine Control Strip の MCP パネル（Claude の MCP server の状態・再接続・有効／無効）。

use creo_ui_gpui::{
    CreoButton, CreoButtonSize, CreoButtonVariant, CreoSurface, CreoTheme, SurfaceElevation,
    SurfacePadding, logical_px, to_rgba, tokens,
};
use gpui::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div,
};
use serde::Deserialize;

use crate::ui::VpShell;

const LIST_MAX_H_PX: f32 = 260.0;
const MAX_ERROR_CHARS: usize = 300;

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct McpServer {
    pub name: String,
    pub status: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub tools: usize,
}

/// server に対する操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpAction {
    Reconnect,
    Enable,
    Disable,
}

impl McpServer {
    /// 手当てが要るものほど先に並べる。
    fn rank(&self) -> u8 {
        match self.status.as_str() {
            "failed" => 0,
            "needs-auth" => 1,
            "pending" => 2,
            "connected" => 3,
            "disabled" => 5,
            _ => 4,
        }
    }

    fn status_label(&self) -> &str {
        match self.status.as_str() {
            "connected" => "接続中",
            "failed" => "接続失敗",
            "needs-auth" => "要ログイン",
            "pending" => "接続待ち",
            "disabled" => "無効",
            other => other,
        }
    }

    /// 出す操作。無効な server への再接続は CLI が拒否する。
    fn actions(&self) -> &'static [McpAction] {
        match self.status.as_str() {
            "disabled" => &[McpAction::Enable],
            _ => &[McpAction::Reconnect, McpAction::Disable],
        }
    }

    fn detail(&self) -> String {
        if let Some(error) = self.error.as_deref() {
            return error.to_string();
        }
        match self.status.as_str() {
            "needs-auth" => "ログインは Console の /mcp で行います".to_string(),
            "connected" => format!("ツール {}", self.tools),
            _ => String::new(),
        }
    }
}

/// Chat ペイン 1 枚ぶんの MCP パネルの状態。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpPaneState {
    /// `None` はまだ取得していない。
    servers: Option<Vec<McpServer>>,
    loading: bool,
    /// 取得中に操作が終わった。届く一覧は操作前の状態かもしれないので、もう 1 回取る。
    reload: bool,
    /// 操作中の server。終わるまで次の操作を受けない。
    busy: Option<String>,
    /// 直近の操作の失敗。取り直しでは消さない。
    action_error: Option<String>,
    load_error: Option<String>,
}

impl McpPaneState {
    /// 一覧の取得を始めてよければ `true`。取得中なら、終わった後にもう 1 回取らせる。
    pub fn begin_load(&mut self) -> bool {
        self.reload = self.loading;
        !std::mem::replace(&mut self.loading, true)
    }

    /// もう 1 回取るべきなら `true`。
    pub fn finish_load(&mut self, result: Result<Vec<McpServer>, String>) -> bool {
        self.loading = false;
        match result {
            Ok(mut servers) => {
                servers.sort_by(|a, b| (a.rank(), &a.name).cmp(&(b.rank(), &b.name)));
                self.servers = Some(servers);
                self.load_error = None;
            }
            Err(e) => {
                // 取れなかった一覧を今の状態として見せない。
                self.servers = None;
                self.load_error = Some(e);
            }
        }
        std::mem::take(&mut self.reload)
    }

    /// 操作を始めてよければ `true`。
    pub fn begin_action(&mut self, server: &str) -> bool {
        if self.busy.is_some() {
            return false;
        }
        self.busy = Some(server.to_string());
        self.action_error = None;
        true
    }

    pub fn finish_action(&mut self, result: Result<(), String>) {
        let server = self.busy.take().unwrap_or_default();
        if let Err(e) = result {
            self.action_error = Some(format!(
                "{server}: {}",
                e.chars().take(MAX_ERROR_CHARS).collect::<String>()
            ));
        }
    }

    pub fn clear_error(&mut self) {
        self.action_error = None;
    }

    /// チップに出す要約（接続中 / 有効な server の数）。
    #[must_use]
    pub fn summary(&self) -> String {
        let Some(servers) = &self.servers else {
            return "—".to_string();
        };
        let count = |status: &str| servers.iter().filter(|s| s.status == status).count();
        format!(
            "{}/{}",
            count("connected"),
            servers.len() - count("disabled")
        )
    }
}

pub(crate) fn render_mcp_panel(
    state: &McpPaneState,
    lane: &str,
    session: u32,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> AnyElement {
    let small = |text: String, color| {
        div()
            .min_w_0()
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .text_color(to_rgba(color))
            .child(SharedString::from(text))
    };
    let lane_refresh = lane.to_string();
    let header = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .child(small(
            "MCP サーバー（有効／無効はこの project の Claude 全体に保存されます）".into(),
            theme.text_tertiary,
        ))
        .child(
            CreoButton::new(
                SharedString::from(format!("mcp-refresh-{session}")),
                if state.loading {
                    "確認中…"
                } else {
                    "更新"
                },
            )
            .variant(CreoButtonVariant::Ghost)
            .size(CreoButtonSize::S)
            .disabled(state.loading)
            .on_click(cx.listener(move |shell, _ev, _win, cx| {
                shell.load_mcp_status(&lane_refresh, session, cx);
            })),
        );
    let mut panel = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(logical_px(4.0))
        .child(header);
    for error in [&state.action_error, &state.load_error]
        .into_iter()
        .flatten()
    {
        panel = panel.child(small(error.clone(), theme.semantic_error));
    }
    let servers = state.servers.as_deref().unwrap_or_default();
    if state.servers.is_some() && servers.is_empty() {
        panel = panel.child(small(
            "MCP サーバーはありません".into(),
            theme.text_tertiary,
        ));
    }
    let mut list = div()
        .id(SharedString::from(format!("mcp-list-{session}")))
        .w_full()
        .max_h(logical_px(LIST_MAX_H_PX))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(logical_px(2.0));
    for server in servers {
        let status_color = match server.status.as_str() {
            "connected" => theme.semantic_success,
            "failed" => theme.semantic_error,
            "needs-auth" | "pending" => theme.semantic_warning,
            _ => theme.text_tertiary,
        };
        let mut row = div()
            .w_full()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS))
            .child(small(server.status_label().to_string(), status_color).flex_shrink_0())
            .child(small(server.name.clone(), theme.text_primary).flex_shrink_0())
            .child(
                small(server.detail(), theme.text_tertiary)
                    .flex_1()
                    .truncate(),
            );
        let running = state.busy.as_deref() == Some(server.name.as_str());
        if running {
            row = row.child(small("処理中…".into(), theme.text_tertiary).flex_shrink_0());
        }
        for &action in server.actions() {
            let label = match action {
                McpAction::Reconnect => "再接続",
                McpAction::Enable => "有効にする",
                McpAction::Disable => "無効にする",
            };
            let lane = lane.to_string();
            let name = server.name.clone();
            row = row.child(
                CreoButton::new(
                    SharedString::from(format!("mcp-{action:?}-{session}-{}", server.name)),
                    label,
                )
                .variant(CreoButtonVariant::Secondary)
                .size(CreoButtonSize::S)
                .disabled(state.busy.is_some())
                .on_click(cx.listener(move |shell, _ev, _win, cx| {
                    shell.run_mcp_action(&lane, session, &name, action, cx);
                })),
            );
        }
        list = list.child(row);
    }
    CreoSurface::new()
        .elevation(SurfaceElevation::Emphasis)
        .padding(SurfacePadding::Xs)
        .map_div(|d| d.w_full())
        .child(panel.child(list))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(name: &str, status: &str) -> McpServer {
        McpServer {
            name: name.into(),
            status: status.into(),
            ..Default::default()
        }
    }

    #[test]
    fn servers_that_need_attention_come_first() {
        let mut st = McpPaneState::default();
        assert_eq!(st.summary(), "—");
        assert!(st.begin_load());
        assert!(!st.begin_load(), "二重に取りに行かない");
        assert!(st.finish_load(Ok(Vec::new())), "終わったら取り直す");
        assert!(st.begin_load());
        let again = st.finish_load(Ok(vec![
            server("off", "disabled"),
            server("ok", "connected"),
            server("login", "needs-auth"),
            server("b", "failed"),
            server("a", "failed"),
        ]));
        assert!(!again);
        let names: Vec<&str> = st
            .servers
            .as_ref()
            .unwrap()
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert_eq!(names, ["a", "b", "login", "ok", "off"]);
        assert_eq!(st.summary(), "1/4", "無効な server は分母に入れない");
    }

    #[test]
    fn action_error_survives_the_refresh_that_follows_it() {
        let mut st = McpPaneState::default();
        assert!(st.begin_action("db"));
        assert!(!st.begin_action("other"), "同時に 1 つだけ");
        st.finish_action(Err("ENOENT".into()));
        st.begin_load();
        st.finish_load(Ok(vec![server("db", "failed")]));
        assert_eq!(st.action_error.as_deref(), Some("db: ENOENT"));
        assert!(st.begin_action("db"));
        assert_eq!(st.action_error, None);
    }

    #[test]
    fn failed_refresh_does_not_leave_the_old_list_as_current() {
        let mut st = McpPaneState::default();
        st.finish_load(Ok(vec![server("db", "connected")]));
        st.finish_load(Err("眠っています".into()));
        assert_eq!(st.summary(), "—");
        assert_eq!(st.load_error.as_deref(), Some("眠っています"));
        st.finish_load(Ok(Vec::new()));
        assert_eq!(st.load_error, None);
    }

    #[test]
    fn disabled_server_offers_enable_only() {
        assert_eq!(server("x", "disabled").actions(), [McpAction::Enable]);
        assert_eq!(
            server("x", "failed").actions(),
            [McpAction::Reconnect, McpAction::Disable]
        );
    }
}
