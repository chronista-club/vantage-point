//! Shared UI primitives and pure text parsing for Chat interaction cards
//! (`ask_question`, Tool Permission, Plan Approval, Codex Interaction).
//!
//! All 4 cards share a uniform 3-layer layout inside `flat_figure`:
//! 1. Header band (`CreoPill` + title + optional subtitle / multi-select hint)
//! 2. Body / vertical choice list (`choice_list_col` + `choice_option_row`, or `card_detail_surface`)
//! 3. Top-bordered action bar (`card_action_bar` + `CreoButton`)

use creo_ui_gpui::{
    CreoIcon, CreoIconName, CreoIconSize, CreoPill, CreoPillSize, CreoPillVariant, CreoSurface,
    CreoTheme, SurfaceElevation, SurfacePadding, logical_px, on_solid_fill, to_rgba, tokens,
};
use gpui::{
    Div, ElementId, FontWeight, InteractiveElement, ParentElement, Role, SharedString, Stateful,
    StatefulInteractiveElement, Styled, div,
};

/// Left fixed-width gutter when a choice row shows a monospace index number.
pub(crate) const CHOICE_GUTTER_NUMBERED_PX: f32 = 40.0;
/// Left fixed-width gutter when a choice row shows only its indicator (no number).
pub(crate) const CHOICE_GUTTER_PLAIN_PX: f32 = 20.0;
/// Outer diameter / side length of the radio circle or checkbox square.
pub(crate) const CHOICE_INDICATOR_PX: f32 = 14.0;
/// Inner dot diameter for a selected radio indicator.
pub(crate) const CHOICE_RADIO_DOT_PX: f32 = 7.0;
/// Checkmark icon size inside a selected checkbox indicator.
pub(crate) const CHOICE_CHECK_ICON_PX: f32 = 10.0;
/// Vertical alignment height of the left slot matching the first line of text.
const CHOICE_SLOT_ROW_H_PX: f32 = 18.0;

const RECOMMENDED_PREFIXES: &[&str] = &[
    "(Recommended)",
    "(recommended)",
    "（推奨）",
    "[Recommended]",
];

const DASH_DELIMITERS: &[&str] = &[" — ", " – "];

/// Display projection of a choice option.
///
/// The raw `opt.label` sent back to the engine is NEVER modified; only the
/// rendered title, optional description, and recommended badge are derived here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChoiceDisplay {
    pub(crate) title: String,
    pub(crate) description: Option<String>,
    pub(crate) recommended: bool,
}

/// Indicator style for [`choice_option_row`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChoiceIndicator {
    Radio,
    Checkbox,
}

/// Parse an option label and explicit description into display parts.
///
/// Rules:
/// 1. Strip a leading `(Recommended)` / `(recommended)` / `（推奨）` / `[Recommended]`
///    marker (surrounding whitespace included) and set `recommended = true`.
///    If stripping the marker would leave an empty title, preserve the trimmed label.
/// 2. If `description.trim()` is non-empty, use it as `description = Some(...)` and keep
///    the remaining `label` as `title` without splitting it.
/// 3. Otherwise, split at the earliest `" — "` (em dash) or `" – "` (en dash) delimiter
///    if the head before the delimiter is non-empty.
#[must_use]
pub(crate) fn parse_choice_display(label: &str, description: &str) -> ChoiceDisplay {
    let lead_trimmed = label.trim_start();
    let mut recommended = false;
    let mut working = lead_trimmed;

    for prefix in RECOMMENDED_PREFIXES {
        if let Some(rest) = lead_trimmed.strip_prefix(prefix) {
            recommended = true;
            let rest_lead_trimmed = rest.trim_start();
            if !rest_lead_trimmed.trim().is_empty() {
                working = rest_lead_trimmed;
            }
            break;
        }
    }

    let trimmed_desc = description.trim();
    if !trimmed_desc.is_empty() {
        return ChoiceDisplay {
            title: working.trim().to_string(),
            description: Some(trimmed_desc.to_string()),
            recommended,
        };
    }

    let earliest_delim = DASH_DELIMITERS
        .iter()
        .filter_map(|delim| working.find(delim).map(|idx| (idx, *delim)))
        .min_by_key(|(idx, _)| *idx);

    if let Some((idx, delim)) = earliest_delim {
        let head = working[..idx].trim();
        let tail = working[idx + delim.len()..].trim();
        if !head.is_empty() {
            return ChoiceDisplay {
                title: head.to_string(),
                description: (!tail.is_empty()).then(|| tail.to_string()),
                recommended,
            };
        }
    }

    ChoiceDisplay {
        title: working.trim().to_string(),
        description: None,
        recommended,
    }
}

/// Subtle counter label shown for multi-select questions.
#[must_use]
pub(crate) fn multi_select_hint(selected_count: usize) -> String {
    format!("複数選択可（{selected_count} 件選択中）")
}

/// Left gutter width for [`choice_option_row`].
#[must_use]
pub(crate) const fn choice_gutter_width_px(has_number: bool) -> f32 {
    if has_number {
        CHOICE_GUTTER_NUMBERED_PX
    } else {
        CHOICE_GUTTER_PLAIN_PX
    }
}

/// Full-width vertical 1-column container for choice rows.
#[must_use]
pub(crate) fn choice_list_col() -> Div {
    div()
        .w_full()
        .min_w_0()
        .overflow_x_hidden()
        .flex()
        .flex_col()
        .gap(logical_px(tokens::SPACING_XS))
}

/// Top-divider action bar shared across all 4 interaction cards.
#[must_use]
pub(crate) fn card_action_bar(theme: &CreoTheme) -> Div {
    div()
        .w_full()
        .min_w_0()
        .pt(logical_px(tokens::SPACING_S))
        .border_t_1()
        .border_color(to_rgba(theme.surface_border_subtle))
        .flex()
        .flex_wrap()
        .items_center()
        .gap(logical_px(tokens::SPACING_S))
}

/// Recessed `CreoSurface` wrapper for code previews, permission details, and plan markdown.
#[must_use]
pub(crate) fn card_detail_surface(padding: SurfacePadding) -> CreoSurface {
    CreoSurface::new()
        .elevation(SurfaceElevation::Subtle)
        .padding(padding)
        .bordered(true)
        .map_div(|d| d.w_full().min_w_0().overflow_x_hidden())
}

fn choice_aria_label(display: &ChoiceDisplay) -> SharedString {
    let mut parts = Vec::with_capacity(3);
    parts.push(display.title.as_str());
    if display.recommended {
        parts.push("Recommended");
    }
    if let Some(desc) = display.description.as_deref() {
        parts.push(desc);
    }
    SharedString::from(parts.join(", "))
}

/// Full-width vertical choice option row with fixed left indicator slot, optional
/// monospace index, wrapped title + optional `Recommended` pill, and aligned description.
#[allow(clippy::too_many_arguments)]
pub(crate) fn choice_option_row(
    id: impl Into<ElementId>,
    indicator: ChoiceIndicator,
    number: Option<usize>,
    display: &ChoiceDisplay,
    selected: bool,
    mono_font: &SharedString,
    theme: &CreoTheme,
) -> Stateful<Div> {
    let (bg, border) = if selected {
        (
            to_rgba(theme.brand_primary_subtle),
            to_rgba(theme.brand_primary),
        )
    } else {
        (
            to_rgba(theme.surface_surface),
            to_rgba(theme.surface_border),
        )
    };
    let hover_bg = to_rgba(theme.surface_bg_emphasis);
    let active_bg = to_rgba(theme.surface_bg_subtle);
    let focus_ring = to_rgba(theme.focus_ring_color);

    let indicator_el = match indicator {
        ChoiceIndicator::Radio => {
            let mut circle = div()
                .w(logical_px(CHOICE_INDICATOR_PX))
                .h(logical_px(CHOICE_INDICATOR_PX))
                .flex_shrink_0()
                .rounded_full()
                .border_1()
                .border_color(if selected {
                    to_rgba(theme.brand_primary)
                } else {
                    to_rgba(theme.surface_border)
                })
                .flex()
                .items_center()
                .justify_center();
            if selected {
                circle = circle.child(
                    div()
                        .w(logical_px(CHOICE_RADIO_DOT_PX))
                        .h(logical_px(CHOICE_RADIO_DOT_PX))
                        .rounded_full()
                        .bg(to_rgba(theme.brand_primary)),
                );
            }
            circle
        }
        ChoiceIndicator::Checkbox => {
            let mut box_el = div()
                .w(logical_px(CHOICE_INDICATOR_PX))
                .h(logical_px(CHOICE_INDICATOR_PX))
                .flex_shrink_0()
                .rounded(logical_px(tokens::RADIUS_XS))
                .border_1()
                .flex()
                .items_center()
                .justify_center();
            if selected {
                box_el = box_el
                    .bg(to_rgba(theme.brand_primary))
                    .border_color(to_rgba(theme.brand_primary))
                    .child(
                        CreoIcon::new(CreoIconName::Check)
                            .size(CreoIconSize::Custom(logical_px(CHOICE_CHECK_ICON_PX)))
                            .color(on_solid_fill(theme.brand_primary)),
                    );
            } else {
                box_el = box_el.border_color(to_rgba(theme.surface_border));
            }
            box_el
        }
    };

    let mut left_slot = div()
        .w(logical_px(choice_gutter_width_px(number.is_some())))
        .h(logical_px(CHOICE_SLOT_ROW_H_PX))
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(logical_px(6.0))
        .child(indicator_el);

    if let Some(n) = number {
        left_slot = left_slot.child(
            div()
                .flex_1()
                .min_w_0()
                .font_family(mono_font.clone())
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(if selected {
                    to_rgba(theme.brand_primary)
                } else {
                    to_rgba(theme.text_tertiary)
                })
                .child(SharedString::from(n.to_string())),
        );
    }

    let mut title_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_start()
        .justify_between()
        .gap(logical_px(tokens::SPACING_S))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .font_weight(FontWeight::MEDIUM)
                .text_color(to_rgba(theme.text_primary))
                .child(SharedString::from(display.title.clone())),
        );

    if display.recommended {
        title_row = title_row.child(
            div().flex_shrink_0().child(
                CreoPill::new("Recommended")
                    .variant(CreoPillVariant::Brand)
                    .size(CreoPillSize::S),
            ),
        );
    }

    let mut body = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(logical_px(2.0))
        .child(title_row);

    if let Some(desc) = display.description.as_deref() {
        body = body.child(
            div()
                .w_full()
                .min_w_0()
                .text_size(logical_px(tokens::TYPOGRAPHY_SIZE_XS))
                .text_color(to_rgba(theme.text_secondary))
                .child(SharedString::from(desc.to_string())),
        );
    }

    let role = match indicator {
        ChoiceIndicator::Radio => Role::RadioButton,
        ChoiceIndicator::Checkbox => Role::Button,
    };

    div()
        .w_full()
        .min_w_0()
        .flex()
        .items_start()
        .gap(logical_px(tokens::SPACING_S))
        .min_h(logical_px(tokens::LAYOUT_TARGET_FOCUS))
        .px(logical_px(10.0))
        .py(logical_px(6.0))
        .rounded(logical_px(tokens::RADIUS_S))
        .bg(bg)
        .border_1()
        .border_color(border)
        .child(left_slot)
        .child(body)
        .id(id)
        .role(role)
        .aria_label(choice_aria_label(display))
        .focusable()
        .tab_stop(true)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .active(move |s| s.bg(active_bg))
        .focus_visible(move |s| s.border_2().border_color(focus_ring))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_choice_display_strips_all_recommended_prefixes() {
        for (raw, expected_title) in [
            ("(Recommended) Fast path", "Fast path"),
            ("  (recommended)  Safe path  ", "Safe path"),
            ("（推奨） 標準構成", "標準構成"),
            ("[Recommended] Default", "Default"),
            ("[Recommended]Default", "Default"),
        ] {
            let parsed = parse_choice_display(raw, "");
            assert_eq!(
                parsed,
                ChoiceDisplay {
                    title: expected_title.to_string(),
                    description: None,
                    recommended: true,
                },
                "raw={raw:?}"
            );
        }
    }

    #[test]
    fn parse_choice_display_splits_em_and_en_dash_when_description_empty() {
        assert_eq!(
            parse_choice_display("Option A — Best balance", ""),
            ChoiceDisplay {
                title: "Option A".into(),
                description: Some("Best balance".into()),
                recommended: false,
            }
        );
        assert_eq!(
            parse_choice_display("Option B – Minimal diff", "   "),
            ChoiceDisplay {
                title: "Option B".into(),
                description: Some("Minimal diff".into()),
                recommended: false,
            }
        );
        assert_eq!(
            parse_choice_display("(Recommended) Plan A — Fast rollout", ""),
            ChoiceDisplay {
                title: "Plan A".into(),
                description: Some("Fast rollout".into()),
                recommended: true,
            }
        );
    }

    #[test]
    fn parse_choice_display_prefers_explicit_description_over_dash_splitting() {
        assert_eq!(
            parse_choice_display(
                "  （推奨）  案A — ラベル内の区切り  ",
                "  明示された説明文  "
            ),
            ChoiceDisplay {
                title: "案A — ラベル内の区切り".into(),
                description: Some("明示された説明文".into()),
                recommended: true,
            }
        );
    }

    #[test]
    fn parse_choice_display_splits_on_earliest_delimiter() {
        assert_eq!(
            parse_choice_display("A — B – C", ""),
            ChoiceDisplay {
                title: "A".into(),
                description: Some("B – C".into()),
                recommended: false,
            }
        );
        assert_eq!(
            parse_choice_display("A – B — C", ""),
            ChoiceDisplay {
                title: "A".into(),
                description: Some("B — C".into()),
                recommended: false,
            }
        );
    }

    #[test]
    fn parse_choice_display_guards_empty_head_empty_tail_and_unspaced_dashes() {
        assert_eq!(
            parse_choice_display(" — 説明のみ", ""),
            ChoiceDisplay {
                title: "— 説明のみ".into(),
                description: None,
                recommended: false,
            }
        );
        assert_eq!(
            parse_choice_display("見出し — ", ""),
            ChoiceDisplay {
                title: "見出し".into(),
                description: None,
                recommended: false,
            }
        );
        assert_eq!(
            parse_choice_display("a—b", ""),
            ChoiceDisplay {
                title: "a—b".into(),
                description: None,
                recommended: false,
            }
        );
        assert_eq!(
            parse_choice_display("(Recommended)  ", ""),
            ChoiceDisplay {
                title: "(Recommended)".into(),
                description: None,
                recommended: true,
            }
        );
    }

    #[test]
    fn parse_choice_display_handles_multibyte_japanese_safely() {
        assert_eq!(
            parse_choice_display("（推奨） 日本語の選択肢 — 全角・記号（①）を含む説明文", ""),
            ChoiceDisplay {
                title: "日本語の選択肢".into(),
                description: Some("全角・記号（①）を含む説明文".into()),
                recommended: true,
            }
        );
    }

    #[test]
    fn choice_list_and_action_bar_enforce_layout_contracts() {
        let theme = CreoTheme::MINT_DARK;
        let mut list = choice_list_col();
        let ls = list.style();
        assert_eq!(ls.size.width, Some(gpui::relative(1.0).into()));
        assert_eq!(ls.min_size.width, Some(gpui::px(0.0).into()));
        assert_eq!(ls.flex_direction, Some(gpui::FlexDirection::Column));
        assert_eq!(ls.gap.height, Some(gpui::px(tokens::SPACING_XS).into()));

        let mut bar = card_action_bar(&theme);
        let bs = bar.style();
        assert_eq!(bs.size.width, Some(gpui::relative(1.0).into()));
        assert_eq!(bs.border_widths.top, Some(gpui::px(1.0).into()));
        assert_eq!(
            bs.border_color,
            Some(to_rgba(theme.surface_border_subtle).into())
        );
        assert_eq!(bs.padding.top, Some(gpui::px(tokens::SPACING_S).into()));

        assert_eq!(choice_gutter_width_px(true), 40.0);
        assert_eq!(choice_gutter_width_px(false), 20.0);
        assert_eq!(multi_select_hint(0), "複数選択可（0 件選択中）");
        assert_eq!(multi_select_hint(3), "複数選択可（3 件選択中）");
    }

    #[test]
    fn choice_option_row_mirrors_selected_and_unselected_theme_tokens() {
        let theme = CreoTheme::MINT_DARK;
        let mono = SharedString::from("Menlo");
        let display = parse_choice_display("(Recommended) 案A — 説明", "");

        let mut off = choice_option_row(
            "opt-off",
            ChoiceIndicator::Radio,
            Some(1),
            &display,
            false,
            &mono,
            &theme,
        );
        let off_s = off.style();
        assert_eq!(off_s.size.width, Some(gpui::relative(1.0).into()));
        assert_eq!(off_s.min_size.width, Some(gpui::px(0.0).into()));
        assert_eq!(
            off_s.background,
            Some(gpui::Fill::from(to_rgba(theme.surface_surface)))
        );
        assert_eq!(
            off_s.border_color,
            Some(to_rgba(theme.surface_border).into())
        );

        let mut on = choice_option_row(
            "opt-on",
            ChoiceIndicator::Checkbox,
            None,
            &display,
            true,
            &mono,
            &theme,
        );
        let on_s = on.style();
        assert_eq!(on_s.size.width, Some(gpui::relative(1.0).into()));
        assert_eq!(
            on_s.background,
            Some(gpui::Fill::from(to_rgba(theme.brand_primary_subtle)))
        );
        assert_eq!(on_s.border_color, Some(to_rgba(theme.brand_primary).into()));
    }
}
