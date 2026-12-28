//! Composer 直上の「次の発話の候補」チップ（Claude の `--prompt-suggestions`）。
//!
//! 押すと入力欄に入るだけで、送信はしない。出してよい時の判定は [`ChatState::offered_suggestion`]。

use creo_ui_gpui::{
    CreoAppThemeExt, CreoButton, CreoButtonSize, CreoButtonVariant, CreoIcon, CreoIconName,
    CreoIconSize, logical_px, to_rgba, tokens,
};
use gpui::{
    AnyElement, AppContext, Context, Focusable, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div,
};

use super::model::ChatState;
use super::view::CHAT_CONTENT_PAD_X_PX;
use crate::ui::VpShell;

const TOOLTIP_MAX_W_PX: f32 = 420.0;

/// 改行を含む候補も 1 行で見せる（入力欄へは元の文を入れる）。
fn chip_label(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 省略された候補の全文。
struct FullText(SharedString);

impl gpui::Render for FullText {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.creo_theme_for_window(window);
        div()
            .max_w(logical_px(TOOLTIP_MAX_W_PX))
            .px(logical_px(tokens::SPACING_XS))
            .py(logical_px(4.0))
            .rounded(logical_px(tokens::RADIUS_XS))
            .bg(to_rgba(theme.surface_surface))
            .border_1()
            .border_color(to_rgba(theme.surface_border))
            .shadow_sm()
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .text_color(to_rgba(theme.text_primary))
            .child(self.0.clone())
    }
}

impl VpShell {
    /// 入力欄に何も無い（文字・変換中の文字・添付のいずれも）。空白だけなら空とみなす:
    /// 入力欄の再描画も同じ判定で起きるので、揃えないと表示が一打ぶん遅れる。
    pub(super) fn chat_draft_is_empty(&self, lane: &str, session: u32, cx: &gpui::App) -> bool {
        self.chat_input_text(lane, session, cx).trim().is_empty()
            && self.chat_ui.attached_images_for(lane, session).is_empty()
    }

    fn take_prompt_suggestion(&mut self, lane: &str, session: u32) -> Option<String> {
        self.ui
            .chat_models
            .get_mut(lane)?
            .get_mut(&session)?
            .take_prompt_suggestion()
    }

    /// 候補を入力欄へ入れて、続けて直せるようにする。
    fn accept_prompt_suggestion(
        &mut self,
        lane: &str,
        session: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 描画の後に書き始めた文を上書きしない。
        if !self.chat_draft_is_empty(lane, session, cx) {
            return;
        }
        let Some(text) = self.take_prompt_suggestion(lane, session) else {
            return;
        };
        let input = self.chat_input_for(lane, session, cx);
        input.update(cx, |input, cx| input.set_text(text, window, cx));
        let focus = input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }
}

pub(crate) fn render_prompt_suggestion(
    shell: &VpShell,
    lane: &str,
    session: u32,
    chat: &ChatState,
    cx: &mut Context<VpShell>,
) -> Option<AnyElement> {
    let text = chat.offered_suggestion(shell.chat_draft_is_empty(lane, session, cx))?;
    let theme = shell.creo_theme(cx);
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let label = SharedString::from(chip_label(text));
    let full = SharedString::from(text.to_string());
    let lane_accept = lane.to_string();
    let lane_dismiss = lane.to_string();
    let accept = div()
        .id(SharedString::from(format!("prompt-suggestion-{session}")))
        .role(gpui::Role::Button)
        .aria_label(SharedString::from(format!("候補を入力欄に入れる: {label}")))
        .cursor_pointer()
        .flex_1()
        .min_w_0()
        .py(logical_px(4.0))
        .flex()
        .items_center()
        .gap(logical_px(6.0))
        .hover(move |s| s.bg(hover_bg))
        .tooltip(move |_window, cx| cx.new(|_| FullText(full.clone())).into())
        .on_click(cx.listener(move |shell, _ev, window, cx| {
            shell.accept_prompt_suggestion(&lane_accept, session, window, cx);
        }))
        .child(
            CreoIcon::new(CreoIconName::Sparkles)
                .size(CreoIconSize::Xs)
                .rgb(theme.brand_primary),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child(label),
        );
    let dismiss = CreoButton::new(
        SharedString::from(format!("prompt-suggestion-dismiss-{session}")),
        "✕",
    )
    .variant(CreoButtonVariant::Ghost)
    .size(CreoButtonSize::S)
    .on_click(cx.listener(move |shell, _ev, _window, cx| {
        shell.take_prompt_suggestion(&lane_dismiss, session);
        cx.notify();
    }));
    Some(
        div()
            .w_full()
            .flex_shrink_0()
            .px(logical_px(CHAT_CONTENT_PAD_X_PX))
            .bg(to_rgba(theme.surface_bg_subtle))
            .border_t_1()
            .border_color(to_rgba(theme.surface_border_subtle))
            .flex()
            .items_center()
            .gap(logical_px(tokens::SPACING_XS))
            .child(accept)
            .child(div().flex_shrink_0().child(dismiss))
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiline_suggestion_fits_one_line() {
        assert_eq!(
            chip_label("run tests\n\n  and fix\tthem"),
            "run tests and fix them"
        );
    }
}
