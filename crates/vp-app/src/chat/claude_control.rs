//! 稼働中の Claude への問い合わせ（`@` / `/` の候補、MCP。背景の shell は [`super::claude_tasks`]）と、composer の `@` 補完ポップアップ。

use std::time::Duration;

use creo_ui_gpui::{CreoTextarea, CreoTheme, logical_px, to_rgba, tokens};
use gpui::{
    AnyElement, Context, Entity, EntityInputHandler, Focusable, InteractiveElement, IntoElement,
    MouseButton, ParentElement, SharedString, Styled, Window, div,
};
use serde_json::{Value, json};

use super::at_mention::{AtMentionState, AtToken, at_token, completion_text};
use super::mcp_panel::{McpAction, McpServer};
use super::slash::parse_engine_commands;
use super::view::ChatPaneKey;
use crate::ui::VpShell;

pub(super) const QUERY_TIMEOUT: Duration = Duration::from_secs(10);
/// daemon は MCP の接続を 40 秒まで待つ。先に諦めて理由を失わない長さにする。
const MCP_ACTION_TIMEOUT: Duration = Duration::from_secs(45);

/// caret が単独で立っている時の `@` の語。範囲選択中は補完しない。
fn current_at_token(
    input: &Entity<CreoTextarea>,
    window: &mut Window,
    cx: &mut Context<VpShell>,
) -> Option<AtToken> {
    if !input.read(cx).text().contains('@') {
        return None;
    }
    let selection = input.update(cx, |ta, cx| ta.selected_text_range(true, window, cx))?;
    if !selection.range.is_empty() {
        return None;
    }
    let text = input.read(cx).text();
    at_token(text, utf16_to_byte(text, selection.range.start))
}

fn utf16_to_byte(text: &str, utf16: usize) -> usize {
    let mut seen = 0;
    text.char_indices()
        .find(|(_, c)| {
            let reached = seen >= utf16;
            seen += c.len_utf16();
            reached
        })
        .map_or(text.len(), |(i, _)| i)
}

fn byte_to_utf16(text: &str, byte: usize) -> usize {
    text[..byte].encode_utf16().count()
}

impl VpShell {
    pub(super) fn claude_request(
        &self,
        key: &ChatPaneKey,
        method: &'static str,
        payload: Value,
        timeout: Duration,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, Result<Value, String>, &mut Context<Self>) + 'static,
    ) {
        let request = self.claude_rpc(key, method, payload, timeout);
        cx.spawn(async move |this, cx| {
            let result = request.await;
            let _ = this.update(cx, |shell, cx| {
                done(shell, result, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 稼働中の Claude への問い合わせ 1 回。失敗は利用者に見せる理由にして返す。
    pub(super) fn claude_rpc(
        &self,
        (lane, session): &ChatPaneKey,
        method: &'static str,
        mut payload: Value,
        timeout: Duration,
    ) -> impl Future<Output = Result<Value, String>> + use<> {
        payload["lane"] = json!(lane);
        payload["session"] = json!(session);
        let path = crate::app::lane_view::resolve_repo_path_for_lane(&self.ui.sidebar_state, lane);
        let conn = self.runtime.daemon_conn.clone();
        let rt = self.runtime.rt_handle.clone();
        async move {
            let result = match path {
                None => Err("対象の作業場所が見つかりません".to_string()),
                Some(path) => rt
                    .spawn(async move {
                        crate::daemon::conn::daemon_repo_request_with_timeout(
                            &conn, &path, method, payload, timeout,
                        )
                        .await
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string())),
            };
            result.map_err(|e| crate::ui::board_pane::dispatch_reason(&e).to_string())
        }
    }

    // --- `@` ファイル補完 ---

    /// caret の `@` の語を状態へ写し、必要なら候補を取りに行く。描画のたびに呼ぶ
    /// （caret だけの移動は入力欄の文字列に現れないため）。
    pub(crate) fn sync_at_mention(
        &mut self,
        lane: &str,
        session: u32,
        input: &Entity<CreoTextarea>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if input.read(cx).is_composing() {
            return;
        }
        let key = (lane.to_string(), session);
        let token = if self.session_display_agent(lane, session) == "claude" {
            current_at_token(input, window, cx)
        } else {
            None
        };
        let state = self.chat_ui.at_mentions.entry(key.clone()).or_default();
        let Some(query) = state.sync(token) else {
            return;
        };
        let start = state.token_start().unwrap_or_default();
        let payload = json!({ "query": query });
        self.claude_request(
            &key.clone(),
            "conversation_file_suggestions",
            payload,
            QUERY_TIMEOUT,
            cx,
            move |shell, result, _cx| {
                let paths = result.and_then(|v| {
                    serde_json::from_value(v["paths"].clone()).map_err(|e| e.to_string())
                });
                if let Some(state) = shell.chat_ui.at_mentions.get_mut(&key) {
                    state.finish(start, query, paths);
                }
            },
        );
    }

    /// 開いている `@` 補完（候補が画面に出ている時だけ）。
    fn open_at_mention(&mut self, lane: &str, session: u32) -> Option<&mut AtMentionState> {
        self.chat_ui
            .at_mentions
            .get_mut(&(lane.to_string(), session))
            .filter(|st| st.is_open())
    }

    pub(crate) fn at_mention_move(&mut self, lane: &str, session: u32, dir: isize) -> bool {
        self.open_at_mention(lane, session)
            .map(|st| st.move_by(dir))
            .is_some()
    }

    pub(crate) fn at_mention_dismiss(&mut self, lane: &str, session: u32) -> bool {
        self.chat_ui
            .at_mentions
            .get_mut(&(lane.to_string(), session))
            .is_some_and(AtMentionState::dismiss)
    }

    /// 候補を確定して `@` の語を置き換える（`index` 省略時は選択行）。キーを消費したら `true`。
    pub(crate) fn at_mention_accept(
        &mut self,
        lane: &str,
        session: u32,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(input) = self.chat_inputs.get(&(lane.to_string(), session)).cloned() else {
            return false;
        };
        let token = current_at_token(&input, window, cx);
        let Some(state) = self.open_at_mention(lane, session) else {
            return false;
        };
        let Some(token) = token.filter(|t| Some(t.range.start) == state.token_start()) else {
            return false;
        };
        let Some(path) = state.confirm(&token, index).map(str::to_string) else {
            // 候補が追いつくまでは、古い行を確定させず、書きかけの送信もさせない。
            return true;
        };
        let closes = input.update(cx, |ta, cx| {
            let text = ta.text();
            let (next, closes) = completion_text(text, &token, &path);
            let range =
                byte_to_utf16(text, token.range.start)..byte_to_utf16(text, token.range.end);
            ta.replace_text_in_range(Some(range), &next, window, cx);
            closes
        });
        if closes {
            self.at_mention_dismiss(lane, session);
        }
        let focus_handle = input.focus_handle(cx);
        window.focus(&focus_handle, cx);
        cx.notify();
        true
    }

    // --- `/` command の一覧 ---

    /// Claude の command 一覧を取り直す。候補が無ければ Skills のスキャンに倒す。
    pub(crate) fn refresh_engine_commands(
        &mut self,
        lane: &str,
        session: u32,
        cx: &mut Context<Self>,
    ) {
        let key = (lane.to_string(), session);
        self.claude_request(
            &key.clone(),
            "conversation_commands",
            json!({}),
            QUERY_TIMEOUT,
            cx,
            move |shell, result, cx| {
                let commands = result
                    .map(|v| parse_engine_commands(&v["commands"]))
                    .unwrap_or_default();
                if commands.is_empty() {
                    shell.ensure_slash_fallback_scan(&key.0, session, cx);
                }
                // 空も覚え、開いている間の打鍵ごとに聞き直さない。
                shell.chat_ui.engine_commands.insert(key, commands);
            },
        );
    }

    // --- MCP ---

    pub(crate) fn load_mcp_status(&mut self, lane: &str, session: u32, cx: &mut Context<Self>) {
        let key = (lane.to_string(), session);
        let state = self.chat_ui.mcp_panes.entry(key.clone()).or_default();
        state.clear_error();
        self.fetch_mcp_status(key, cx);
    }

    fn fetch_mcp_status(&mut self, key: ChatPaneKey, cx: &mut Context<Self>) {
        let state = self.chat_ui.mcp_panes.entry(key.clone()).or_default();
        if !state.begin_load() {
            return;
        }
        self.claude_request(
            &key.clone(),
            "conversation_mcp_status",
            json!({}),
            QUERY_TIMEOUT,
            cx,
            move |shell, result, cx| {
                let servers = result.and_then(|v| {
                    serde_json::from_value::<Vec<McpServer>>(v["servers"].clone())
                        .map_err(|e| e.to_string())
                });
                if let Some(state) = shell.chat_ui.mcp_panes.get_mut(&key)
                    && state.finish_load(servers)
                {
                    shell.fetch_mcp_status(key, cx);
                }
            },
        );
        cx.notify();
    }

    /// 操作の後、成否によらず一覧を取り直す（失敗の理由は残す）。
    pub(crate) fn run_mcp_action(
        &mut self,
        lane: &str,
        session: u32,
        server: &str,
        action: McpAction,
        cx: &mut Context<Self>,
    ) {
        let key = (lane.to_string(), session);
        let state = self.chat_ui.mcp_panes.entry(key.clone()).or_default();
        if !state.begin_action(server) {
            return;
        }
        let (method, payload) = match action {
            McpAction::Reconnect => ("conversation_mcp_reconnect", json!({ "server": server })),
            McpAction::Enable | McpAction::Disable => (
                "conversation_mcp_toggle",
                json!({ "server": server, "enabled": action == McpAction::Enable }),
            ),
        };
        self.claude_request(
            &key.clone(),
            method,
            payload,
            MCP_ACTION_TIMEOUT,
            cx,
            move |shell, result, cx| {
                if let Some(state) = shell.chat_ui.mcp_panes.get_mut(&key) {
                    state.finish_action(result.map(|_| ()));
                    shell.fetch_mcp_status(key, cx);
                }
            },
        );
        cx.notify();
    }
}

/// `@` 補完のカード。候補を出せない時は理由だけを 1 行で出す。
pub(crate) fn render_at_mention_popup(
    state: &AtMentionState,
    lane: &str,
    session: u32,
    theme: &CreoTheme,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let footnote = |text: String| {
        div()
            .px(logical_px(tokens::SPACING_S))
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .text_color(to_rgba(theme.text_tertiary))
            .child(SharedString::from(text))
    };
    let mut card = div()
        .id("chat-at-popup")
        .w_full()
        .flex()
        .flex_col()
        // 全幅の行の地が角丸の外へ出ないだけ、上下を空ける
        .py(logical_px(tokens::SPACING_XS + 2.0))
        .rounded(logical_px(tokens::RADIUS_M))
        .bg(to_rgba(theme.surface_surface))
        .border_1()
        .border_color(to_rgba(theme.surface_border));
    if !state.is_open() {
        let note = state.note()?;
        return Some(
            card.child(footnote(format!("ファイル候補を出せません: {note}")))
                .into_any_element(),
        );
    }
    let hover_bg = to_rgba(theme.surface_bg_subtle);
    for (i, path) in state.visible().iter().enumerate() {
        let lane = lane.to_string();
        let mut row = div()
            .id(("chat-at-item", i))
            .w_full()
            .px(logical_px(tokens::SPACING_S))
            .py(logical_px(3.0))
            .cursor_pointer()
            .truncate()
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_S))
            .text_color(to_rgba(theme.text_primary))
            .hover(move |s| s.bg(hover_bg))
            // click だと先に入力欄の blur が走る。
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |shell, _ev, window, cx| {
                    cx.stop_propagation();
                    shell.at_mention_accept(&lane, session, Some(i), window, cx);
                }),
            )
            .child(SharedString::from(path.clone()));
        if i == state.selected() {
            row = row.bg(to_rgba(theme.surface_bg_emphasis));
        }
        card = card.child(row);
    }
    if state.hidden_count() > 0 {
        card = card.child(footnote(format!("ほか {} 件", state.hidden_count())));
    }
    Some(card.into_any_element())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_offsets_round_trip_through_multibyte_text() {
        let text = "a日😀b";
        for (byte, _) in text.char_indices().chain([(text.len(), ' ')]) {
            assert_eq!(utf16_to_byte(text, byte_to_utf16(text, byte)), byte);
        }
        assert_eq!(utf16_to_byte(text, 99), text.len());
    }
}
