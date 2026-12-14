//! 2 要素ガイド枠タクタイルボタン（Chat composer の下段で使う）。
//!
//! ボタンを次の 2 要素で組む（CSS の shadow 模倣ではなく、純 GPUI の 2 層）:
//!
//! 1. **ガイド外枠（Well / Guide Frame）** — 外寸が固定の受け皿。外枠ラインの明るさと底面の陰影が
//!    押され具合で変わる。hover・押下でも外寸は 1px も変わらない（親の行の高さが揺れない）。
//! 2. **押される面（Cap Face）** — 受け皿の内側を上下にストロークするキートップ。
//!    `mt = travel × depth` / `mb = travel × (1 − depth)` で、合計は常に `travel`。
//!
//! 押下状態は GPUI の `hover` / `active`（外枠）と `group_hover` / `group_active`（キートップ）で
//! 宣言的に当てる。`active` は window 全体の mouse up（Capture）で解除されるので、
//! ボタンの外で指を離しても沈んだまま残らない。
//!
//! 色の計算は [`guided_button_style`]（純関数）に集め、描画（[`GuidedButton`]）はそれを当てるだけにする。

use creo_ui_gpui::{
    CreoIconName, CreoIconSize, CreoTheme, logical_px, on_solid_fill, to_rgba, tokens,
};
use gpui::{
    App, ClickEvent, CursorStyle, ElementId, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, Rgba, Role, SharedString, StatefulInteractiveElement, Styled, Window, div,
};

/// ガイド外枠の固定外寸（高さ）。押下・hover で変えない。
pub(crate) const GUIDED_OUTER_H_PX: f32 = 34.0;
/// キートップのストローク（約 5mm の厚み感）。
pub(crate) const GUIDED_TRAVEL_PX: f32 = 3.5;

/// ボタンの役割。テーマトークンの派生元を決める。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuidedVariant {
    /// 主操作（送信・今すぐ送信）。`brand_primary` 由来。
    Primary,
    /// 補助操作（画像・音声・応答後に送信）。`surface_surface` 由来。
    Secondary,
    /// 破壊・停止（停止・録音停止）。`semantic_error` 由来。
    Danger,
}

/// ボタンの見た目の状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuidedState {
    Rest,
    Hovered,
    Pressed,
    Disabled,
}

/// 1 状態ぶんの見た目（純データ）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct GuidedButtonStyle {
    /// ガイド外枠ライン（受け皿の縁）。
    pub guide_border: Rgba,
    /// 受け皿の底面（キートップが沈む先の陰）。
    pub well_bg: Rgba,
    /// キートップ天面の色。
    pub cap_bg: Rgba,
    /// キートップ上縁の微ハイライト（押下収納時は天面と同色 = ハイライト無し）。
    pub cap_highlight: Rgba,
    /// キートップ上の文字・アイコン色。
    pub cap_fg: Rgba,
    /// キートップ上側の余白（沈み量）。
    pub cap_top: f32,
    /// キートップ下側の余白（残りストローク）。
    pub cap_bottom: f32,
    /// 全体の不透明度（Disabled だけ下げる）。
    pub opacity: f32,
}

/// 状態ごとの沈み量（0 = 浮いている、1 = ガイドの内側にツライチで収まる）。
#[must_use]
pub(crate) const fn guided_depth(state: GuidedState) -> f32 {
    match state {
        GuidedState::Rest | GuidedState::Disabled => 0.0,
        GuidedState::Hovered => 0.13,
        GuidedState::Pressed => 1.0,
    }
}

/// 2 色の線形補間（alpha も補間する）。
#[must_use]
fn mix(a: Rgba, b: Rgba, t: f32) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    Rgba {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: a.a + (b.a - a.a) * t,
    }
}

const BLACK: Rgba = Rgba {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 1.0,
};
const WHITE: Rgba = Rgba {
    r: 1.0,
    g: 1.0,
    b: 1.0,
    a: 1.0,
};

/// `Rgba` を `creo_ui` の `Rgb`（8bit）に丸める。`on_solid_fill` に混色の結果を渡すため。
#[must_use]
fn to_rgb8(c: Rgba) -> creo_ui::tokens::Rgb {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    creo_ui::tokens::Rgb {
        r: q(c.r),
        g: q(c.g),
        b: q(c.b),
        a: q(c.a),
    }
}

/// テーマ・役割・状態から 1 状態ぶんの見た目を出す（純関数）。
#[must_use]
pub(crate) fn guided_button_style(
    theme: &CreoTheme,
    variant: GuidedVariant,
    state: GuidedState,
) -> GuidedButtonStyle {
    let depth = guided_depth(state);
    let base = to_rgba(theme.surface_bg_base);
    let border = to_rgba(theme.surface_border);

    // 役割の色: (天面 rest, 天面 hover, 天面 pressed, ガイドが明転する先のアクセント)
    let (cap_rest, cap_hover, cap_pressed, accent) = match variant {
        GuidedVariant::Primary => (
            to_rgba(theme.brand_primary),
            to_rgba(theme.brand_primary_hover),
            to_rgba(theme.brand_primary_active),
            to_rgba(theme.brand_primary),
        ),
        GuidedVariant::Secondary => {
            let surface = to_rgba(theme.surface_surface);
            let emphasis = to_rgba(theme.surface_bg_emphasis);
            (
                surface,
                mix(surface, emphasis, 0.5),
                emphasis,
                to_rgba(theme.text_secondary),
            )
        }
        GuidedVariant::Danger => (
            to_rgba(theme.semantic_error),
            to_rgba(theme.semantic_error_hover),
            to_rgba(theme.semantic_error_active),
            to_rgba(theme.semantic_error),
        ),
    };

    // 押下の天面はトークンの active 色のまま。陰は上縁ハイライトの消失で表す（天面をさらに暗くすると
    // contrast-dark の Primary で墨のコントラストが AA を割る）。

    let (guide_border, well_shade, cap_bg, highlight_amt, opacity) = match state {
        // 控えめなガイド線 + 深い受け皿の影で「押し込める厚み」を予告する
        GuidedState::Rest => (Rgba { a: 0.6, ..border }, 0.28, cap_rest, 0.16, 1.0),
        // depth 0.13 に合わせ、ガイド線がわずかに明るく反応して影が少しだけ浅くなる
        GuidedState::Hovered => (mix(border, accent, 0.22), 0.26, cap_hover, 0.14, 1.0),
        // ツライチで収まった瞬間、ガイド線がキュッと明転し、天面は受け皿の陰に落ちる
        GuidedState::Pressed => (mix(border, accent, 0.85), 0.12, cap_pressed, 0.0, 1.0),
        GuidedState::Disabled => (
            Rgba {
                a: 0.45,
                ..to_rgba(theme.surface_border_subtle)
            },
            0.18,
            to_rgba(theme.surface_surface),
            0.0,
            0.55,
        ),
    };

    let cap_fg = match (variant, state) {
        (_, GuidedState::Disabled) => to_rgba(theme.text_disabled),
        (GuidedVariant::Secondary, _) => to_rgba(theme.text_primary),
        // 実際に塗る天面色ごとに WCAG AA の墨（白 / 黒）を選ぶ。テーマによっては押下（active）で白黒が
        // 反転する（例: contrast-dark の Primary）ので、アイコンも状態ごとに追従させる（render 側）。
        (GuidedVariant::Primary | GuidedVariant::Danger, _) => on_solid_fill(to_rgb8(cap_bg)),
    };

    GuidedButtonStyle {
        guide_border,
        well_bg: mix(base, BLACK, well_shade),
        cap_bg,
        cap_highlight: mix(cap_bg, WHITE, highlight_amt),
        cap_fg,
        cap_top: GUIDED_TRAVEL_PX * depth,
        cap_bottom: GUIDED_TRAVEL_PX * (1.0 - depth),
        opacity,
    }
}

type GuidedClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// 2 要素ガイド枠タクタイルボタン。アイコンとラベルはキートップ面に載る。
#[derive(IntoElement)]
pub(crate) struct GuidedButton {
    id: SharedString,
    aria_label: SharedString,
    variant: GuidedVariant,
    disabled: bool,
    theme: CreoTheme,
    icon: Option<CreoIconName>,
    label: Option<SharedString>,
    on_click: Option<GuidedClickHandler>,
}

impl GuidedButton {
    /// `id` は既存の element id（例: `ws-chat-send`）をそのまま渡す。
    #[must_use]
    pub(crate) fn new(
        id: &'static str,
        aria_label: impl Into<SharedString>,
        variant: GuidedVariant,
        theme: &CreoTheme,
    ) -> Self {
        Self {
            id: SharedString::new_static(id),
            aria_label: aria_label.into(),
            variant,
            disabled: false,
            theme: *theme,
            icon: None,
            label: None,
            on_click: None,
        }
    }

    #[must_use]
    pub(crate) const fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    #[must_use]
    pub(crate) const fn icon(mut self, icon: CreoIconName) -> Self {
        self.icon = Some(icon);
        self
    }

    #[must_use]
    pub(crate) fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }

    #[must_use]
    pub(crate) fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for GuidedButton {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let theme = &self.theme;
        let group = self.id.clone();
        let rest_state = if self.disabled {
            GuidedState::Disabled
        } else {
            GuidedState::Rest
        };
        let rest = guided_button_style(theme, self.variant, rest_state);
        let hover = guided_button_style(theme, self.variant, GuidedState::Hovered);
        let pressed = guided_button_style(theme, self.variant, GuidedState::Pressed);
        let focus_ring = to_rgba(theme.focus_ring_color);

        // ② 押される面（キートップ）
        // 有効↔無効の切替で GPUI が InteractiveElementState（hover / active / pending_mouse_down /
        // focus_handle）を持ち越さないよう、無効時は cap / icon に `.id(...)` を付けず、受け皿の id も
        // 有効（`{id}-well`）と無効（`{id}-disabled`）で分離する。これにより無効化で状態が即時破棄され、
        // 再有効化時の沈み残り・誤クリック・ゾンビフォーカスを防ぐ。
        let mut cap = div()
            .flex_1()
            .min_h_0()
            .flex()
            .items_center()
            .justify_center()
            .gap(logical_px(4.0))
            .px(logical_px(tokens::SPACING_S))
            .mt(logical_px(rest.cap_top))
            .mb(logical_px(rest.cap_bottom))
            .rounded(logical_px(tokens::RADIUS_XS))
            .bg(rest.cap_bg)
            .border_t_1()
            .border_color(rest.cap_highlight)
            .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(rest.cap_fg);
        if let Some(icon) = self.icon {
            // `CreoIcon` は色を自前で固定する（親の text_color を継承しない）ので、素の svg に
            // ラベルと同じ状態ごとの墨を group_hover / group_active で当てる。
            let glyph = gpui::svg()
                .data(icon.svg_bytes())
                .size(CreoIconSize::S.to_pixels())
                .flex_shrink_0()
                .text_color(rest.cap_fg);
            let glyph_el = if self.disabled {
                glyph.into_any_element()
            } else {
                glyph
                    .id(SharedString::from(format!("{}-icon", self.id)))
                    .group_hover(group.clone(), move |s| s.text_color(hover.cap_fg))
                    .group_active(group.clone(), move |s| s.text_color(pressed.cap_fg))
                    .into_any_element()
            };
            cap = cap.child(glyph_el);
        }
        if let Some(label) = self.label {
            cap = cap.child(label);
        }

        // ① ガイド外枠（受け皿）。外寸は固定で、状態で変えるのは色だけ。
        // 既存の element id（`ws-chat-send` 等）は非対話の外箱に保ち、対話状態を持つ受け皿の
        // id（`{id}-well` / `{id}-disabled`）と分離する。
        let well_base = div()
            .flex_1()
            .min_h_0()
            .p(logical_px(1.0))
            .flex()
            .flex_col()
            .rounded(logical_px(tokens::RADIUS_S))
            .bg(rest.well_bg)
            .border_1()
            .border_color(rest.guide_border)
            .opacity(rest.opacity);

        let well_el = if self.disabled {
            well_base
                .id(SharedString::from(format!("{}-disabled", self.id)))
                .role(Role::Button)
                .aria_label(self.aria_label)
                .cursor(CursorStyle::Arrow)
                .child(cap)
                .into_any_element()
        } else {
            let cap_el = cap
                .id(SharedString::from(format!("{}-cap", self.id)))
                .group_hover(group.clone(), move |s| {
                    s.mt(logical_px(hover.cap_top))
                        .mb(logical_px(hover.cap_bottom))
                        .bg(hover.cap_bg)
                        .border_color(hover.cap_highlight)
                        .text_color(hover.cap_fg)
                })
                .group_active(group.clone(), move |s| {
                    s.mt(logical_px(pressed.cap_top))
                        .mb(logical_px(pressed.cap_bottom))
                        .bg(pressed.cap_bg)
                        .border_color(pressed.cap_highlight)
                        .text_color(pressed.cap_fg)
                });
            let mut well = well_base
                .id(SharedString::from(format!("{}-well", self.id)))
                .group(group)
                .role(Role::Button)
                .aria_label(self.aria_label)
                .focusable()
                .tab_stop(true)
                .cursor_pointer()
                .hover(move |s| s.bg(hover.well_bg).border_color(hover.guide_border))
                .active(move |s| s.bg(pressed.well_bg).border_color(pressed.guide_border))
                // focus ring は線の色だけ変える（border_2 にすると内寸が縮んでキートップが揺れる）
                .focus_visible(move |s| s.border_color(focus_ring));
            if let Some(handler) = self.on_click {
                well = well.on_click(handler);
            }
            well.child(cap_el).into_any_element()
        };

        div()
            .id(ElementId::Name(self.id))
            .flex_shrink_0()
            .h(logical_px(GUIDED_OUTER_H_PX))
            .flex()
            .flex_col()
            .child(well_el)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VARIANTS: [GuidedVariant; 3] = [
        GuidedVariant::Primary,
        GuidedVariant::Secondary,
        GuidedVariant::Danger,
    ];
    const STATES: [GuidedState; 4] = [
        GuidedState::Rest,
        GuidedState::Hovered,
        GuidedState::Pressed,
        GuidedState::Disabled,
    ];

    /// WCAG 2.x のコントラスト比（不透明色どうし、テスト専用）。
    #[must_use]
    fn contrast(a: Rgba, b: Rgba) -> f32 {
        fn channel(c: f32) -> f32 {
            let c = c.clamp(0.0, 1.0);
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        let lum = |c: Rgba| 0.2126 * channel(c.r) + 0.7152 * channel(c.g) + 0.0722 * channel(c.b);
        let (la, lb) = (lum(a), lum(b));
        let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    /// alpha 付きの線を不透明な下地へ合成した見かけの色。
    fn over(fg: Rgba, bg: Rgba) -> Rgba {
        Rgba {
            r: fg.r * fg.a + bg.r * (1.0 - fg.a),
            g: fg.g * fg.a + bg.g * (1.0 - fg.a),
            b: fg.b * fg.a + bg.b * (1.0 - fg.a),
            a: 1.0,
        }
    }

    #[test]
    fn stroke_sum_is_constant_so_outer_height_never_moves() {
        for theme in CreoTheme::ALL {
            for v in VARIANTS {
                for s in STATES {
                    let st = guided_button_style(&theme, v, s);
                    assert!(
                        (st.cap_top + st.cap_bottom - GUIDED_TRAVEL_PX).abs() < 1e-5,
                        "{} {v:?} {s:?}: mt+mb={}",
                        theme.id,
                        st.cap_top + st.cap_bottom
                    );
                }
            }
        }
    }

    #[test]
    fn depth_sinks_monotonically_and_pressed_seats_flush() {
        assert!(guided_depth(GuidedState::Rest) < guided_depth(GuidedState::Hovered));
        assert!(guided_depth(GuidedState::Hovered) < guided_depth(GuidedState::Pressed));
        // hover は depth 0.13 の微沈下（約 0.455px）
        assert!((guided_depth(GuidedState::Hovered) - 0.13).abs() < 1e-6);
        let hover_px = GUIDED_TRAVEL_PX * guided_depth(GuidedState::Hovered);
        assert!((0.4..=0.5).contains(&hover_px), "hover sink {hover_px}px");
        // 押下でガイドの内側にツライチ（下側の残りストローク 0）
        let st = guided_button_style(
            &CreoTheme::MINT_DARK,
            GuidedVariant::Primary,
            GuidedState::Pressed,
        );
        assert!(st.cap_bottom.abs() < 1e-5);
        assert!((st.cap_top - GUIDED_TRAVEL_PX).abs() < 1e-5);
    }

    #[test]
    fn guide_line_brightens_as_the_cap_seats() {
        // ガイド線の下地（受け皿の外 = composer の地）に対するコントラストが、押すほど上がる
        for theme in CreoTheme::ALL {
            let ground = to_rgba(theme.surface_bg_base);
            for v in VARIANTS {
                let c = |s| {
                    contrast(
                        over(guided_button_style(&theme, v, s).guide_border, ground),
                        ground,
                    )
                };
                let (rest, hover, pressed) = (
                    c(GuidedState::Rest),
                    c(GuidedState::Hovered),
                    c(GuidedState::Pressed),
                );
                assert!(
                    rest < hover && hover < pressed,
                    "{} {v:?}: rest={rest} hover={hover} pressed={pressed}",
                    theme.id
                );
            }
        }
    }

    #[test]
    fn well_shadow_lifts_as_the_cap_fills_it() {
        // 受け皿底面の陰は Rest が一番深く、押下で浅くなる（キートップが受け皿を埋める）
        for theme in CreoTheme::ALL {
            let base = to_rgba(theme.surface_bg_base);
            let gap = |s| {
                let w = guided_button_style(&theme, GuidedVariant::Secondary, s).well_bg;
                (base.r - w.r) + (base.g - w.g) + (base.b - w.b)
            };
            assert!(
                gap(GuidedState::Rest) > gap(GuidedState::Hovered),
                "{}",
                theme.id
            );
            assert!(
                gap(GuidedState::Hovered) > gap(GuidedState::Pressed),
                "{}",
                theme.id
            );
        }
    }

    #[test]
    fn label_meets_wcag_aa_on_every_live_cap_in_all_themes() {
        for theme in CreoTheme::ALL {
            for v in VARIANTS {
                for s in [
                    GuidedState::Rest,
                    GuidedState::Hovered,
                    GuidedState::Pressed,
                ] {
                    let st = guided_button_style(&theme, v, s);
                    let ratio = contrast(st.cap_fg, st.cap_bg);
                    assert!(ratio >= 4.5, "{} {v:?} {s:?}: {ratio:.2}", theme.id);
                }
            }
        }
    }

    #[test]
    fn disabled_is_suppressed_and_does_not_sink() {
        for theme in CreoTheme::ALL {
            for v in VARIANTS {
                let st = guided_button_style(&theme, v, GuidedState::Disabled);
                assert!(st.opacity < 1.0);
                assert!(st.cap_top.abs() < 1e-5, "Disabled は沈まない");
                assert_eq!(st.cap_fg, to_rgba(theme.text_disabled));
                // 役割色（brand / error）を塗らない
                assert_eq!(st.cap_bg, to_rgba(theme.surface_surface));
            }
        }
    }

    #[test]
    fn highlight_only_while_the_cap_stands_proud() {
        let theme = CreoTheme::SORA_LIGHT;
        let rest = guided_button_style(&theme, GuidedVariant::Primary, GuidedState::Rest);
        let pressed = guided_button_style(&theme, GuidedVariant::Primary, GuidedState::Pressed);
        assert_ne!(rest.cap_highlight, rest.cap_bg, "浮いている間は上縁が光る");
        assert_eq!(pressed.cap_highlight, pressed.cap_bg, "収納時は陰に落ちる");
    }
}
