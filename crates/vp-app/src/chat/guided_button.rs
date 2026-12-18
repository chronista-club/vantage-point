//! アウトライン着地タクタイルボタン（Chat composer の下段で使う）。
//!
//! 余計な二重ベゼル隙間やグレー受け皿を持たず、視覚 2 層（＋有効時のフォーカス枠・操作判定オーバーレイ）で組む:
//!
//! 1. **ハマる先のアウトライン（Landing Outline）** — 背景透明の中空アウトライン。
//!    有効時は `top = travel` で押下時の着地位置に待機し、外箱の高さは hover・押下でも 1px も変わらない
//!    （親の行の高さが揺れない）。無効時は外箱全体の中空スロットになる。
//! 2. **押せるボタン本体（Push Body）** — アウトラインと同じ横幅・同じ角丸（`RADIUS_S`、隙間 `0px`）の
//!    ソリッドボタン。有効時は `mt = travel × depth` / `mb = travel × (1 − depth)` で通常は真上に浮き、
//!    押下（`depth = 1.0`）でアウトラインへ 100% ピタッと重なって着地する。
//!    無効時は `mt = 0, mb = 0`・透明背景・透明枠のフラットなゴースト表示になる。
//! 3. **フォーカス枠兼操作オーバーレイ（有効時のみ・先頭子要素）** — `absolute` で外箱に重なり、
//!    `focus_visible` 時だけ `inset(-2px)` の中空 `border_2` を外側に描く（レイアウト揺れ・中空塗りつぶしゼロ）。
//!    `outline` / `cap` より先頭に置くことで、GPUI の Bubble 逆順ディスパッチで子要素の `group_active` が
//!    発火した後に `.focusable()` の `prevent_default()` が走るようにしている。
//!
//! 押下状態は GPUI の `group_hover` / `group_active` で宣言的に当てる。`active` は window 全体の
//! mouse up（Capture）で解除されるので、ボタンの外で指を離しても沈んだまま残らない。
//!
//! 色の計算は [`guided_button_style_with_travel`]（純関数）に集め、描画（[`GuidedButton`]）は
//! Inspector の `ui.button.thickness` を読んで当てるだけにする。

use creo_ui_gpui::{
    CreoControlReaderExt, CreoIconName, CreoIconSize, CreoInspectableExt, CreoTheme, logical_px,
    on_solid_fill, to_rgba, tokens,
};
use gpui::{
    App, ClickEvent, CursorStyle, ElementId, InteractiveElement, IntoElement, ParentElement,
    RenderOnce, Rgba, Role, SharedString, StatefulInteractiveElement, Styled, Window, div,
};

use crate::ui::editor_host::{
    DEFAULT_UI_BUTTON_THICKNESS, UI_BUTTON_THICKNESS_MAX, UI_BUTTON_THICKNESS_MIN,
    ui_button_thickness_spec, vp_ui_button_controls,
};

/// ガイド外箱の基準外寸（高さ）。押下・hover で変えない。
pub(crate) const GUIDED_OUTER_H_PX: f32 = 32.0;
/// 厚み 1 段あたりのキートップストローク量（`1..=16` → `0.5..=8.0px`）。
pub(crate) const GUIDED_THICKNESS_STEP_PX: f32 = 0.5;
/// 既定厚み（Inspector `ui.button.thickness` = 3）でのストローク量（1.5px）。
pub(crate) const GUIDED_TRAVEL_PX: f32 = DEFAULT_UI_BUTTON_THICKNESS * GUIDED_THICKNESS_STEP_PX;
/// 基準ボタン本体高（28.5px = 32.0 - 3.5）。
/// ストロークが 3.5px（level 7）を超える厚みでも文字が潰れないよう外箱高を伸ばす。
const GUIDED_BASE_CAP_H_PX: f32 = 28.5;

const TRANSPARENT: Rgba = Rgba {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 0.0,
};
const BLACK: Rgba = Rgba {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 1.0,
};

/// Inspector の厚み設定値（`1..=16`、非有限値は既定 `3.0`）をストローク px（`0.5..=8.0px`）に変換する。
#[must_use]
pub(crate) fn guided_travel_px_for_thickness(level: f32) -> f32 {
    let clamped = if level.is_finite() {
        level.clamp(
            UI_BUTTON_THICKNESS_MIN as f32,
            UI_BUTTON_THICKNESS_MAX as f32,
        )
    } else {
        DEFAULT_UI_BUTTON_THICKNESS
    };
    clamped * GUIDED_THICKNESS_STEP_PX
}

/// ストローク量に応じた外箱の高さ（px）。
/// level 1〜7（`0.5..=3.5px`）は [`GUIDED_OUTER_H_PX`]（32px）を維持し、
/// それ以上の厚みではボタン本体が基準高 28.5px を割らないよう `28.5 + travel_px` へ伸ばす。
#[must_use]
pub(crate) fn guided_outer_height_px(travel_px: f32) -> f32 {
    if !travel_px.is_finite() {
        return GUIDED_OUTER_H_PX;
    }
    GUIDED_OUTER_H_PX.max(GUIDED_BASE_CAP_H_PX + travel_px.max(0.0))
}

/// ボタンの役割。テーマトークンの派生元を決める。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuidedVariant {
    /// 主操作（送信・今すぐ送信）。`brand_primary` 由来。
    Primary,
    /// 補助操作（画像・音声・応答後に送信）。濃いめスレートソリッド。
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
    /// ハマる先のアウトライン線色（中空・背景透明）。
    pub outline_border: Rgba,
    /// 押せるボタン本体の天面色（Disabled 時は透明）。
    pub cap_bg: Rgba,
    /// 押せるボタン本体の 1px 輪郭線色（Disabled 時は透明）。
    pub cap_border: Rgba,
    /// ボタン上の文字・アイコン色。
    pub cap_fg: Rgba,
    /// ボタン上側の余白（沈み量。Disabled 時は 0）。
    pub cap_top: f32,
    /// ボタン下側の余白（残りストローク。Disabled / Pressed 時は 0）。
    pub cap_bottom: f32,
}

/// 状態ごとの沈み量（0 = 浮いている、0.2 = ホバー微沈下、1 = アウトラインへ 100% ピタッと着地）。
#[must_use]
pub(crate) const fn guided_depth(state: GuidedState) -> f32 {
    match state {
        GuidedState::Rest | GuidedState::Disabled => 0.0,
        GuidedState::Hovered => 0.2,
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

/// sRGB の相対輝度（dark / light テーマ判定用）。
#[must_use]
fn relative_luminance(c: Rgba) -> f32 {
    fn channel(v: f32) -> f32 {
        let v = v.clamp(0.0, 1.0);
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(c.r) + 0.7152 * channel(c.g) + 0.0722 * channel(c.b)
}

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

/// テーマ・役割・状態から既定ストローク（[`GUIDED_TRAVEL_PX`]）の見た目を出す（純関数）。
#[must_use]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn guided_button_style(
    theme: &CreoTheme,
    variant: GuidedVariant,
    state: GuidedState,
) -> GuidedButtonStyle {
    guided_button_style_with_travel(theme, variant, state, GUIDED_TRAVEL_PX)
}

/// テーマ・役割・状態・ストローク量から 1 状態ぶんの見た目を出す（純関数）。
/// 非有限な `travel_px` は既定 [`GUIDED_TRAVEL_PX`] にフォールバックし、負値は 0 に丸める。
#[must_use]
pub(crate) fn guided_button_style_with_travel(
    theme: &CreoTheme,
    variant: GuidedVariant,
    state: GuidedState,
    travel_px: f32,
) -> GuidedButtonStyle {
    if matches!(state, GuidedState::Disabled) {
        return GuidedButtonStyle {
            outline_border: Rgba {
                a: 0.62,
                ..to_rgba(theme.surface_border_subtle)
            },
            cap_bg: TRANSPARENT,
            cap_border: TRANSPARENT,
            cap_fg: to_rgba(theme.text_disabled),
            cap_top: 0.0,
            cap_bottom: 0.0,
        };
    }

    let travel = if travel_px.is_finite() {
        travel_px.max(0.0)
    } else {
        GUIDED_TRAVEL_PX
    };
    let depth = guided_depth(state);
    let ink = to_rgba(theme.text_primary);
    let is_dark = relative_luminance(to_rgba(theme.surface_bg_base)) < 0.25;

    // 役割ごとのソリッド天面色: (Rest, Hovered, Pressed)
    let (cap_rest, cap_hover, cap_pressed) = match variant {
        GuidedVariant::Primary => (
            to_rgba(theme.brand_primary),
            to_rgba(theme.brand_primary_hover),
            to_rgba(theme.brand_primary_active),
        ),
        GuidedVariant::Secondary => {
            if is_dark {
                let emphasis = to_rgba(theme.surface_bg_emphasis);
                (
                    mix(emphasis, ink, 0.22),
                    mix(emphasis, ink, 0.30),
                    mix(emphasis, ink, 0.16),
                )
            } else {
                let surface = to_rgba(theme.surface_surface);
                (
                    mix(surface, ink, 0.68),
                    mix(surface, ink, 0.76),
                    mix(surface, ink, 0.84),
                )
            }
        }
        GuidedVariant::Danger => (
            to_rgba(theme.semantic_error),
            to_rgba(theme.semantic_error_hover),
            to_rgba(theme.semantic_error_active),
        ),
    };

    // ハマる先のアウトライン: 天面色と同系で締まった輪郭線。押すほど不透明度が上がって際立つ。
    let outline_base = mix(cap_rest, ink, 0.45);
    let (cap_bg, outline_alpha) = match state {
        GuidedState::Rest => (cap_rest, 0.68),
        GuidedState::Hovered => (cap_hover, 0.82),
        GuidedState::Pressed => (cap_pressed, 0.95),
        GuidedState::Disabled => unreachable!("handled above"),
    };
    let outline_border = Rgba {
        a: outline_alpha,
        ..outline_base
    };
    let cap_border = match state {
        // 押下着地時はアウトラインと同化して縁がキュッと締まる
        GuidedState::Pressed => outline_border,
        GuidedState::Rest | GuidedState::Hovered => mix(cap_bg, BLACK, 0.22),
        GuidedState::Disabled => unreachable!("handled above"),
    };
    // 全 Variant（Primary / Secondary / Danger）で実際に塗る天面色に対する WCAG AA 墨色を選ぶ
    let cap_fg = on_solid_fill(to_rgb8(cap_bg));

    GuidedButtonStyle {
        outline_border,
        cap_bg,
        cap_border,
        cap_fg,
        cap_top: travel * depth,
        cap_bottom: travel * (1.0 - depth),
    }
}

type GuidedClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// アウトライン着地タクタイルボタン。アイコンとラベルはボタン本体に載る。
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
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = &self.theme;
        let group = self.id.clone();
        let rest_state = if self.disabled {
            GuidedState::Disabled
        } else {
            GuidedState::Rest
        };
        let thickness_level = cx.control(&ui_button_thickness_spec());
        let travel_px = guided_travel_px_for_thickness(thickness_level);
        let outer_h = guided_outer_height_px(travel_px);
        let rest = guided_button_style_with_travel(theme, self.variant, rest_state, travel_px);
        let hover =
            guided_button_style_with_travel(theme, self.variant, GuidedState::Hovered, travel_px);
        let pressed =
            guided_button_style_with_travel(theme, self.variant, GuidedState::Pressed, travel_px);
        let focus_ring = to_rgba(theme.focus_ring_color);

        // ② 押せるボタン本体（Push Body）
        // 有効↔無効の切替で GPUI が InteractiveElementState（hover / active / pending_mouse_down /
        // focus_handle）を持ち越さないよう、有効時は `{id}-well` 配下に `{id}-focus`（focus_handle /
        // pending_mouse_down 保持）・`{id}-outline`・`{id}-cap`・`{id}-icon` を配置し、無効時は
        // `{id}-disabled` 単体（子に `.id(...)`・`focusable`・`on_click` を付けない）へ完全に切り替える。
        let mut cap = div()
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .items_center()
            .justify_center()
            .gap(logical_px(4.0))
            .px(logical_px(tokens::SPACING_S))
            .mt(logical_px(rest.cap_top))
            .mb(logical_px(rest.cap_bottom))
            .rounded(logical_px(tokens::RADIUS_S))
            .bg(rest.cap_bg)
            .border_1()
            .border_color(rest.cap_border)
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

        // 外箱（隙間 0px・背景透明・relative）
        // 既存の element id（`ws-chat-send` 等）は非対話の外箱に保ち、内側の group 器（`{id}-well`）と
        // 対話オーバーレイ（`{id}-focus`）、無効器（`{id}-disabled`）から分離する。
        let well_base = div()
            .relative()
            .flex_1()
            .min_h_0()
            .p(logical_px(0.0))
            .flex()
            .flex_col();

        let well_el = if self.disabled {
            // ① 無効時の中空アウトライン（フラットな空きスロット）
            let outline_el = div()
                .absolute()
                .inset_0()
                .rounded(logical_px(tokens::RADIUS_S))
                .border_1()
                .border_color(rest.outline_border);
            well_base
                .id(SharedString::from(format!("{}-disabled", self.id)))
                .role(Role::Button)
                .aria_label(self.aria_label)
                .cursor(CursorStyle::Arrow)
                .child(outline_el)
                .child(cap)
                .into_any_element()
        } else {
            // ① 有効時のハマる先アウトライン（押下時の着地位置 top = travel_px に待機、背景透明）
            let outline_el = div()
                .id(SharedString::from(format!("{}-outline", self.id)))
                .absolute()
                .top(logical_px(travel_px))
                .left_0()
                .right_0()
                .bottom_0()
                .rounded(logical_px(tokens::RADIUS_S))
                .border_1()
                .border_color(rest.outline_border)
                .group_hover(group.clone(), move |s| s.border_color(hover.outline_border))
                .group_active(group.clone(), move |s| {
                    s.border_color(pressed.outline_border)
                });
            let cap_el = cap
                .id(SharedString::from(format!("{}-cap", self.id)))
                .group_hover(group.clone(), move |s| {
                    s.mt(logical_px(hover.cap_top))
                        .mb(logical_px(hover.cap_bottom))
                        .bg(hover.cap_bg)
                        .border_color(hover.cap_border)
                        .text_color(hover.cap_fg)
                })
                .group_active(group.clone(), move |s| {
                    s.mt(logical_px(pressed.cap_top))
                        .mb(logical_px(pressed.cap_bottom))
                        .bg(pressed.cap_bg)
                        .border_color(pressed.cap_border)
                        .text_color(pressed.cap_fg)
                });
            // ③ キーボードフォーカス枠兼インタラクティブ判定オーバーレイ（先頭子要素・背景透明）
            // - GPUI の外側 BoxShadow は中抜きにならず透明な外箱の内側（中空アウトライン帯）まで塗りつぶすため、
            //   absolute 要素に focus_visible で外向き 2px の中空 border_2 を描く（レイアウト揺れゼロ、
            //   外箱の外側 2px に描かれるため後続の outline_el / cap_el に覆われない）。
            // - 先頭子要素に置く理由: GPUI の MouseDownEvent Bubble は登録の逆順（後続の子→先頭の子）で走る。
            //   outline_el / cap_el / glyph_el の group_active が先に発火した後に `.focusable()` の
            //   `window.prevent_default()` が走るようにするため、必ず先頭に配置する。
            let mut focus_hitbox = div()
                .id(SharedString::from(format!("{}-focus", self.id)))
                .absolute()
                .inset_0()
                .rounded(logical_px(tokens::RADIUS_S))
                .role(Role::Button)
                .aria_label(self.aria_label)
                .focusable()
                .tab_stop(true)
                .cursor_pointer()
                .focus_visible(move |s| {
                    s.inset(logical_px(-2.0))
                        .rounded(logical_px(tokens::RADIUS_S + 2.0))
                        .border_2()
                        .border_color(focus_ring)
                });
            if let Some(handler) = self.on_click {
                focus_hitbox = focus_hitbox.on_click(handler);
            }
            well_base
                .id(SharedString::from(format!("{}-well", self.id)))
                .group(group)
                .cursor_pointer()
                .child(focus_hitbox)
                .child(outline_el)
                .child(cap_el)
                .into_any_element()
        };

        div()
            .id(ElementId::Name(self.id))
            .flex_shrink_0()
            .h(logical_px(outer_h))
            .flex()
            .flex_col()
            .child(well_el)
            .controls(
                "vp-ui-button",
                "ボタン",
                &vp_ui_button_controls(),
                window,
                cx,
            )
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
    const LIVE_STATES: [GuidedState; 3] = [
        GuidedState::Rest,
        GuidedState::Hovered,
        GuidedState::Pressed,
    ];

    /// WCAG 2.x のコントラスト比（不透明色どうし、テスト専用）。
    #[must_use]
    fn contrast(a: Rgba, b: Rgba) -> f32 {
        let (la, lb) = (relative_luminance(a), relative_luminance(b));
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
    fn stroke_sum_is_constant_for_live_states_so_outer_height_never_moves() {
        for theme in CreoTheme::ALL {
            for v in VARIANTS {
                for s in LIVE_STATES {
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
    fn depth_sinks_monotonically_and_pressed_lands_flush_on_outline() {
        assert!(guided_depth(GuidedState::Rest) < guided_depth(GuidedState::Hovered));
        assert!(guided_depth(GuidedState::Hovered) < guided_depth(GuidedState::Pressed));
        // hover は depth 0.2 の微沈下
        assert!((guided_depth(GuidedState::Hovered) - 0.2).abs() < 1e-6);
        // 押下でアウトラインへ 100% ピタッと着地（下側の残りストローク 0、上側 = travel）
        let st = guided_button_style(
            &CreoTheme::MINT_DARK,
            GuidedVariant::Primary,
            GuidedState::Pressed,
        );
        assert!(st.cap_bottom.abs() < 1e-5);
        assert!((st.cap_top - GUIDED_TRAVEL_PX).abs() < 1e-5);
        assert_eq!(st.cap_border, st.outline_border);
    }

    #[test]
    fn outline_contrast_increases_monotonically_against_ground_in_all_themes() {
        // 中空アウトラインは下地（surface_bg_base）に対して Rest < Hovered < Pressed でコントラストが上がる
        for theme in CreoTheme::ALL {
            let ground = to_rgba(theme.surface_bg_base);
            for v in VARIANTS {
                let c = |s| {
                    contrast(
                        over(guided_button_style(&theme, v, s).outline_border, ground),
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
    fn secondary_is_solid_and_distinct_from_composer_surface_in_all_themes() {
        for theme in CreoTheme::ALL {
            let rest = guided_button_style(&theme, GuidedVariant::Secondary, GuidedState::Rest);
            assert_eq!(
                rest.cap_bg.a, 1.0,
                "{}: Secondary は不透明ソリッド",
                theme.id
            );
            let surface = to_rgba(theme.surface_surface);
            let base = to_rgba(theme.surface_bg_base);
            assert_ne!(rest.cap_bg, surface, "{}: surface と同化しない", theme.id);
            assert!(
                contrast(rest.cap_bg, base) >= 1.4,
                "{}: Secondary が下地から十分に立つこと (contrast={:.2})",
                theme.id,
                contrast(rest.cap_bg, base)
            );
        }
    }

    #[test]
    fn label_meets_wcag_aa_on_every_live_cap_in_all_themes() {
        for theme in CreoTheme::ALL {
            for v in VARIANTS {
                for s in LIVE_STATES {
                    let st = guided_button_style(&theme, v, s);
                    let ratio = contrast(st.cap_fg, st.cap_bg);
                    assert!(ratio >= 4.5, "{} {v:?} {s:?}: {ratio:.2}", theme.id);
                }
            }
        }
    }

    #[test]
    fn disabled_is_flat_hollow_ghost_slot() {
        for theme in CreoTheme::ALL {
            for v in VARIANTS {
                let st = guided_button_style(&theme, v, GuidedState::Disabled);
                assert!(st.cap_top.abs() < 1e-5, "Disabled は浮かない");
                assert!(st.cap_bottom.abs() < 1e-5, "Disabled はフラット");
                assert_eq!(st.cap_bg.a, 0.0, "Disabled 背景は透明");
                assert_eq!(st.cap_border.a, 0.0, "Disabled 本体枠は透明");
                assert_eq!(st.cap_fg, to_rgba(theme.text_disabled));
                assert!(
                    (0.55..=0.70).contains(&st.outline_border.a),
                    "{}: Disabled アウトラインは控えめな alpha ({})",
                    theme.id,
                    st.outline_border.a
                );
            }
        }
    }

    #[test]
    fn thickness_level_maps_to_travel_px_with_clamping_and_non_finite_fallback() {
        assert!((guided_travel_px_for_thickness(1.0) - 0.5).abs() < 1e-6);
        assert!((guided_travel_px_for_thickness(3.0) - 1.5).abs() < 1e-6);
        assert!((guided_travel_px_for_thickness(7.0) - 3.5).abs() < 1e-6);
        assert!((guided_travel_px_for_thickness(16.0) - 8.0).abs() < 1e-6);
        // 範囲外は [1, 16] に収める
        assert!((guided_travel_px_for_thickness(0.0) - 0.5).abs() < 1e-6);
        assert!((guided_travel_px_for_thickness(-5.0) - 0.5).abs() < 1e-6);
        assert!((guided_travel_px_for_thickness(24.0) - 8.0).abs() < 1e-6);
        // 非有限値は既定値 3.0 (= 1.5px) にフォールバック
        assert!((guided_travel_px_for_thickness(f32::NAN) - 1.5).abs() < 1e-6);
        assert!((guided_travel_px_for_thickness(f32::INFINITY) - 1.5).abs() < 1e-6);
        assert!((guided_travel_px_for_thickness(f32::NEG_INFINITY) - 1.5).abs() < 1e-6);
    }

    #[test]
    fn outer_height_preserves_cap_clearance_for_thick_buttons() {
        assert!((GUIDED_OUTER_H_PX - 32.0).abs() < 1e-6);
        assert!((guided_outer_height_px(0.5) - 32.0).abs() < 1e-6);
        assert!((guided_outer_height_px(1.5) - 32.0).abs() < 1e-6);
        assert!((guided_outer_height_px(3.5) - 32.0).abs() < 1e-6);
        assert!((guided_outer_height_px(4.0) - 32.5).abs() < 1e-6);
        assert!((guided_outer_height_px(8.0) - 36.5).abs() < 1e-6);
        assert!((guided_outer_height_px(f32::NAN) - GUIDED_OUTER_H_PX).abs() < 1e-6);
        assert!((guided_outer_height_px(f32::INFINITY) - GUIDED_OUTER_H_PX).abs() < 1e-6);
        assert!((guided_outer_height_px(f32::NEG_INFINITY) - GUIDED_OUTER_H_PX).abs() < 1e-6);
        assert!((guided_outer_height_px(-3.0) - GUIDED_OUTER_H_PX).abs() < 1e-6);

        // 全レベル 1..=16 でボタン本体の高さ（outer - travel）が基準 28.5px を割らない
        for level in 1..=16 {
            let travel = guided_travel_px_for_thickness(level as f32);
            let outer = guided_outer_height_px(travel);
            let cap_h = outer - travel;
            assert!(
                cap_h >= GUIDED_BASE_CAP_H_PX - 1e-5,
                "level={level} travel={travel} outer={outer} cap_h={cap_h}"
            );
        }
    }

    #[test]
    fn stroke_sum_and_wcag_aa_hold_across_thickness_levels_and_non_finite() {
        for level in [1.0_f32, 3.0, 7.0, 16.0, f32::NAN] {
            let travel = guided_travel_px_for_thickness(level);
            for theme in CreoTheme::ALL {
                for v in VARIANTS {
                    for s in LIVE_STATES {
                        let st = guided_button_style_with_travel(&theme, v, s, travel);
                        assert!(
                            (st.cap_top + st.cap_bottom - travel).abs() < 1e-5,
                            "level={level:?} {} {v:?} {s:?}: mt+mb={} expected={travel}",
                            theme.id,
                            st.cap_top + st.cap_bottom
                        );
                        let ratio = contrast(st.cap_fg, st.cap_bg);
                        assert!(
                            ratio >= 4.5,
                            "level={level:?} {} {v:?} {s:?}: contrast={ratio:.2}",
                            theme.id
                        );
                    }
                    let pressed =
                        guided_button_style_with_travel(&theme, v, GuidedState::Pressed, travel);
                    assert!(pressed.cap_bottom.abs() < 1e-5);
                    assert!((pressed.cap_top - travel).abs() < 1e-5);

                    let disabled =
                        guided_button_style_with_travel(&theme, v, GuidedState::Disabled, travel);
                    assert!(disabled.cap_top.abs() < 1e-5 && disabled.cap_bottom.abs() < 1e-5);
                }
            }
        }
        // 非有限・負の travel を直接渡しても安全に収まる
        let nan_style = guided_button_style_with_travel(
            &CreoTheme::MINT_DARK,
            GuidedVariant::Primary,
            GuidedState::Rest,
            f32::NAN,
        );
        assert!((nan_style.cap_top + nan_style.cap_bottom - 1.5).abs() < 1e-5);
        let neg_style = guided_button_style_with_travel(
            &CreoTheme::MINT_DARK,
            GuidedVariant::Primary,
            GuidedState::Rest,
            -4.0,
        );
        assert!(neg_style.cap_top >= 0.0 && neg_style.cap_bottom >= 0.0);
    }
}
