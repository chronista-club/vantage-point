//! session 名のインライン編集（CURRENT の Lane タイトル / Workspace ヘッダの Lane タイトル）。
//!
//! タイトルのダブルクリックで `CreoInput` に切り替え、Enter で確定・Escape で破棄する。
//! Enter は `CreoInput` の `on_submit`（IME 変換中は発火しない）に任せ、Escape も変換中は無視する。
//! 確定は [`VpShell::set_session_title`]（chat の `/rename` と同じ入口）に流す。

use creo_ui_gpui::{CreoInput, logical_px};
use gpui::{
    AnyElement, AppContext, Context, Entity, Focusable, InteractiveElement, IntoElement,
    ParentElement, StatefulInteractiveElement, Styled, Window, div,
};

use super::VpShell;

/// どの面で編集しているか。同じ lane を 2 面に出しているので、編集欄は開いた面にだけ出す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TitleEditSurface {
    Current,
    Header,
}

pub(crate) struct SessionTitleEdit {
    pub(crate) lane: String,
    pub(crate) session: u32,
    pub(crate) surface: TitleEditSurface,
    pub(crate) input: Entity<CreoInput>,
}

impl VpShell {
    /// 編集を始める。初期値は今の custom title（未設定なら空で、placeholder に既定名）。
    pub(crate) fn begin_session_title_edit(
        &mut self,
        lane: String,
        surface: TitleEditSurface,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(info) = self
            .ui
            .sidebar_state
            .lanes_by_repo
            .values()
            .flatten()
            .find(|l| l.address.key() == lane)
        else {
            return;
        };
        let session = super::workspace::ui_focus_for_lane(&self.ui_focused_session, info);
        let initial = super::workspace::resolve_lane_custom_session_title(
            info,
            &self.ui_focused_session,
            &self.ui.sidebar_state.session_titles,
        )
        .unwrap_or_default();
        let placeholder = super::workspace::workspace_lane_label(&info.address.name);
        let weak = cx.weak_entity();
        let input = cx.new(|cx| {
            CreoInput::new(placeholder, cx)
                .with_text(initial)
                .on_submit(move |_text, window, cx| {
                    let weak = weak.clone();
                    // on_submit は CreoInput の lease 中に走るので、読み直しは defer の後で行う。
                    window.defer(cx, move |window, cx| {
                        let _ = weak.update(cx, |shell, cx| {
                            shell.commit_session_title_edit(window, cx);
                        });
                    });
                })
        });
        let focus = input.read(cx).focus_handle(cx);
        self.session_title_edit = Some(SessionTitleEdit {
            lane,
            session,
            surface,
            input,
        });
        window.focus(&focus, cx);
        cx.notify();
    }

    pub(crate) fn commit_session_title_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(edit) = self.session_title_edit.take() else {
            return;
        };
        let text = edit.input.read(cx).text().to_string();
        window.focus(&self.focus_handle, cx);
        // 空文字の確定は解除（既定名に戻す）。
        self.set_session_title(edit.lane, Some(edit.session), Some(text), cx);
        cx.notify();
    }

    pub(crate) fn cancel_session_title_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.session_title_edit.take().is_some() {
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
    }

    /// `lane` を `surface` で編集中なら編集欄を返す。それ以外は None（呼び手は通常のタイトルを描く）。
    pub(crate) fn render_session_title_editor(
        &self,
        lane: &str,
        surface: TitleEditSurface,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let edit = self
            .session_title_edit
            .as_ref()
            .filter(|e| e.lane == lane && e.surface == surface)?;
        let input = edit.input.clone();
        Some(
            div()
                .id("session-title-edit")
                .flex_1()
                .min_w(logical_px(80.0))
                // 編集欄のクリックで lane 選択（親の on_click）を起こさない。
                .on_mouse_down(gpui::MouseButton::Left, |_ev, _win, cx| {
                    cx.stop_propagation();
                })
                .on_click(|_ev, _win, cx| cx.stop_propagation())
                .on_key_down(cx.listener(|shell, ev: &gpui::KeyDownEvent, window, cx| {
                    if ev.keystroke.key != "escape" {
                        return;
                    }
                    let composing = shell
                        .session_title_edit
                        .as_ref()
                        .is_some_and(|e| e.input.read(cx).is_composing());
                    if !composing {
                        cx.stop_propagation();
                        shell.cancel_session_title_edit(window, cx);
                    }
                }))
                .child(input)
                .into_any_element(),
        )
    }
}

/// タイトル要素のクリックがダブルクリックか（シングルクリックは lane 選択のまま）。
#[must_use]
pub(crate) fn is_title_edit_click(click_count: usize) -> bool {
    click_count >= 2
}

#[cfg(test)]
mod tests {
    use super::is_title_edit_click;

    #[test]
    fn only_double_click_starts_title_edit() {
        assert!(!is_title_edit_click(0));
        assert!(!is_title_edit_click(1));
        assert!(is_title_edit_click(2));
        assert!(is_title_edit_click(3));
    }
}
