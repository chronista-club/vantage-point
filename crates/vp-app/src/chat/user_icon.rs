//! Chat のユーザー発言ヘッダーに出す「自分」アイコン（`vp-app.toml` の `user_chat_icon`）と、
//! Agent 発言ヘッダーに出す Engine バッジ（session の agent に連動、設定なし）。
//!
//! - data: [`UserChatIcon`] プリセット 8 種と slug / ラベル、埋め込み SVG。
//! - calculations: [`UserChatIcon::from_setting`]（未知・未設定は `User` に倒す）。
//! - 描画: [`user_chat_icon`]（`CreoIcon` を組む）と [`render_user_chat_badge`]（ヘッダーのバッジ）、
//!   [`render_agent_chat_badge`]（Engine アイコンは `ui::lanes_panel` の lane 行と共有）。状態は持たない。
//!
//! creo-ui の組み込みに無い 5 種（User / UserCircle / Headphones / Cat / Coffee）は
//! Phosphor Icons Regular（256×256、`@iconify-json/ph` 1.2.2）のパスをそのまま埋め込む。
//! creo-ui の `CreoIcon` と同じく `fill="#000000"` のアルファマスクにして、テーマ色で tint する。
//! Phosphor は MIT（`assets/brand/PHOSPHOR-LICENSE.txt`）。

use std::sync::{Arc, LazyLock};

use creo_ui_gpui::{
    CreoIcon, CreoIconName, CreoIconSize, CreoTheme, logical_px, readable_brand_text, to_hsla,
    to_rgba,
};
use gpui::{
    AnyElement, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div,
};

/// ヘッダーのバッジの一辺（px）。横の `CreoPill`（S = 文字 11px・上下 2px。行高 φ での計算で約 22px）より小さく、
/// 縦位置はヘッダー行の `items_center` で中央に揃える。
pub const USER_CHAT_BADGE_PX: f32 = 20.0;
/// バッジ内のアイコンの一辺（px）。Agent バッジも同じ寸法を使う。
const USER_CHAT_BADGE_ICON_PX: f32 = 12.0;

/// Phosphor `user`（Regular）
const SVG_USER_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256"><path fill="#000000" d="M230.92 212c-15.23-26.33-38.7-45.21-66.09-54.16a72 72 0 1 0-73.66 0c-27.39 8.94-50.86 27.82-66.09 54.16a8 8 0 1 0 13.85 8c18.84-32.56 52.14-52 89.07-52s70.23 19.44 89.07 52a8 8 0 1 0 13.85-8M72 96a56 56 0 1 1 56 56a56.06 56.06 0 0 1-56-56"/></svg>"##;
/// Phosphor `user-circle`（Regular）
const SVG_USER_CIRCLE_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256"><path fill="#000000" d="M128 24a104 104 0 1 0 104 104A104.11 104.11 0 0 0 128 24M74.08 197.5a64 64 0 0 1 107.84 0a87.83 87.83 0 0 1-107.84 0M96 120a32 32 0 1 1 32 32a32 32 0 0 1-32-32m97.76 66.41a79.66 79.66 0 0 0-36.06-28.75a48 48 0 1 0-59.4 0a79.66 79.66 0 0 0-36.06 28.75a88 88 0 1 1 131.52 0"/></svg>"##;
/// Phosphor `headphones`（Regular）
const SVG_HEADPHONES_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256"><path fill="#000000" d="M201.89 54.66A103.43 103.43 0 0 0 128.79 24H128A104 104 0 0 0 24 128v56a24 24 0 0 0 24 24h16a24 24 0 0 0 24-24v-40a24 24 0 0 0-24-24H40.36A88 88 0 0 1 128 40h.67a87.71 87.71 0 0 1 87 80H192a24 24 0 0 0-24 24v40a24 24 0 0 0 24 24h16a24 24 0 0 0 24-24v-56a103.4 103.4 0 0 0-30.11-73.34M64 136a8 8 0 0 1 8 8v40a8 8 0 0 1-8 8H48a8 8 0 0 1-8-8v-48Zm152 48a8 8 0 0 1-8 8h-16a8 8 0 0 1-8-8v-40a8 8 0 0 1 8-8h24Z"/></svg>"##;
/// Phosphor `cat`（Regular）
const SVG_CAT_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256"><path fill="#000000" d="M96 140a12 12 0 1 1-12-12a12 12 0 0 1 12 12m76-12a12 12 0 1 0 12 12a12 12 0 0 0-12-12m60-80v88c0 52.93-46.65 96-104 96S24 188.93 24 136V48a16 16 0 0 1 27.31-11.31c.14.14.26.27.38.41L69 57a111.22 111.22 0 0 1 118.1 0l17.21-19.9c.12-.14.24-.27.38-.41A16 16 0 0 1 232 48m-16 0l-21.56 24.8a8 8 0 0 1-10.81 1.2A89 89 0 0 0 168 64.75V88a8 8 0 1 1-16 0V59.05a97.4 97.4 0 0 0-16-2.72V88a8 8 0 1 1-16 0V56.33a97.4 97.4 0 0 0-16 2.72V88a8 8 0 1 1-16 0V64.75A89 89 0 0 0 72.37 74a8 8 0 0 1-10.81-1.17L40 48v88c0 41.66 35.21 76 80 79.67v-20.36l-13.66-13.66a8 8 0 0 1 11.32-11.31L128 180.68l10.34-10.34a8 8 0 0 1 11.32 11.31L136 195.31v20.36c44.79-3.69 80-38 80-79.67Z"/></svg>"##;
/// Phosphor `coffee`（Regular）
const SVG_COFFEE_BYTES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 256 256"><path fill="#000000" d="M80 56V24a8 8 0 0 1 16 0v32a8 8 0 0 1-16 0m40 8a8 8 0 0 0 8-8V24a8 8 0 0 0-16 0v32a8 8 0 0 0 8 8m32 0a8 8 0 0 0 8-8V24a8 8 0 0 0-16 0v32a8 8 0 0 0 8 8m96 56v8a40 40 0 0 1-37.51 39.91a96.6 96.6 0 0 1-27 40.09H208a8 8 0 0 1 0 16H32a8 8 0 0 1 0-16h24.54A96.3 96.3 0 0 1 24 136V88a8 8 0 0 1 8-8h176a40 40 0 0 1 40 40m-48-24H40v40a80.27 80.27 0 0 0 45.12 72h69.76A80.27 80.27 0 0 0 200 136Zm32 24a24 24 0 0 0-16-22.62V136a96 96 0 0 1-1.2 15a24 24 0 0 0 17.2-23Z"/></svg>"##;
static SVG_USER: LazyLock<Arc<[u8]>> = LazyLock::new(|| Arc::from(SVG_USER_BYTES));
static SVG_USER_CIRCLE: LazyLock<Arc<[u8]>> = LazyLock::new(|| Arc::from(SVG_USER_CIRCLE_BYTES));
static SVG_HEADPHONES: LazyLock<Arc<[u8]>> = LazyLock::new(|| Arc::from(SVG_HEADPHONES_BYTES));
static SVG_CAT: LazyLock<Arc<[u8]>> = LazyLock::new(|| Arc::from(SVG_CAT_BYTES));
static SVG_COFFEE: LazyLock<Arc<[u8]>> = LazyLock::new(|| Arc::from(SVG_COFFEE_BYTES));

/// ユーザーアイコンのプリセット。並び順は Settings の選択肢の並びと同じ。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum UserChatIcon {
    #[default]
    User,
    UserCircle,
    Headphones,
    Terminal,
    Compass,
    Cat,
    Coffee,
    Sparkles,
}

impl UserChatIcon {
    pub const ALL: [Self; 8] = [
        Self::User,
        Self::UserCircle,
        Self::Headphones,
        Self::Terminal,
        Self::Compass,
        Self::Cat,
        Self::Coffee,
        Self::Sparkles,
    ];

    /// `vp-app.toml` に保存する slug。
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::UserCircle => "user-circle",
            Self::Headphones => "headphones",
            Self::Terminal => "terminal",
            Self::Compass => "compass",
            Self::Cat => "cat",
            Self::Coffee => "coffee",
            Self::Sparkles => "sparkles",
        }
    }

    /// Settings の選択肢に出す表示名（tooltip / aria label）。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::User => "User",
            Self::UserCircle => "User Circle",
            Self::Headphones => "Headphones",
            Self::Terminal => "Terminal",
            Self::Compass => "Compass",
            Self::Cat => "Cat",
            Self::Coffee => "Coffee",
            Self::Sparkles => "Sparkles",
        }
    }

    /// slug から解決する。未知の slug は `None`。
    #[must_use]
    pub fn from_slug(slug: &str) -> Option<Self> {
        let needle = slug.trim();
        Self::ALL
            .into_iter()
            .find(|icon| icon.slug().eq_ignore_ascii_case(needle))
    }

    /// 設定値から解決する。未設定・未知の slug は既定の `User` に倒す。
    #[must_use]
    pub fn from_setting(raw: Option<&str>) -> Self {
        raw.and_then(Self::from_slug).unwrap_or_default()
    }

    /// 埋め込み SVG を持つプリセットならその bytes（組み込みアイコンは `None`）。
    #[must_use]
    pub fn custom_svg(self) -> Option<Arc<[u8]>> {
        let bytes = match self {
            Self::User => &SVG_USER,
            Self::UserCircle => &SVG_USER_CIRCLE,
            Self::Headphones => &SVG_HEADPHONES,
            Self::Cat => &SVG_CAT,
            Self::Coffee => &SVG_COFFEE,
            Self::Terminal | Self::Compass | Self::Sparkles => return None,
        };
        Some(Arc::clone(bytes))
    }

    /// creo-ui 組み込みのアイコンで描けるならその名前。
    #[must_use]
    pub const fn builtin(self) -> Option<CreoIconName> {
        match self {
            Self::Terminal => Some(CreoIconName::Terminal),
            Self::Compass => Some(CreoIconName::Compass),
            Self::Sparkles => Some(CreoIconName::Sparkles),
            Self::User | Self::UserCircle | Self::Headphones | Self::Cat | Self::Coffee => None,
        }
    }
}

/// バッジの element id。発言ごとに一意にする。
///
/// `CreoIcon` は id 未指定だと `creo-icon:{aria label}` を id に使うため、全バッジが
/// `creo-icon:You` で重なり、gpui の a11y tree で重複 id になる（debug では assert で落ちる）。
#[must_use]
pub fn user_chat_badge_id(lane: &str, session_key: u32, item_id: u64) -> SharedString {
    SharedString::from(format!("user-chat-badge:{lane}:{session_key}:{item_id}"))
}

/// ユーザー発言ヘッダーの「自分」バッジ（ブランド色の小丸にアイコン 1 つ、文字なし）。
/// `id` は [`user_chat_badge_id`] で作る。
#[must_use]
pub fn render_user_chat_badge(
    icon: UserChatIcon,
    id: SharedString,
    theme: &CreoTheme,
) -> AnyElement {
    div()
        .flex_shrink_0()
        .size(logical_px(USER_CHAT_BADGE_PX))
        .rounded_full()
        .bg(to_rgba(theme.brand_primary_subtle))
        .flex()
        .items_center()
        .justify_center()
        .child(
            user_chat_icon(icon)
                .size(CreoIconSize::Custom(logical_px(USER_CHAT_BADGE_ICON_PX)))
                .color(readable_brand_text(theme, theme.brand_primary_subtle))
                .aria_label("You")
                .id(id),
        )
        .into_any_element()
}

/// Agent バッジの element id。発言ごとに一意にし、同じ発言位置の User バッジ・`creo-icon:` 既定 id とも重ねない。
#[must_use]
pub fn agent_chat_badge_id(lane: &str, session_key: u32, item_id: u64) -> SharedString {
    SharedString::from(format!("agent-chat-badge:{lane}:{session_key}:{item_id}"))
}

/// Agent 発言ヘッダーの Engine バッジ（User バッジと同寸の小丸にアイコン 1 つ、文字なし）。
///
/// アイコンはモデル名優先のブランド色（`model` のベンダが分かればそれ、分からなければ `agent`）。
/// User のブランド色と取り違えないよう、ニュートラルな面（`surface_bg_emphasis`）に 1px の枠線を引き、
/// `SurfaceElevation::Card` の上でも輪郭が沈まないようにする。agent 未設定・未知は `Robot`。
#[must_use]
pub(crate) fn render_agent_chat_badge(
    agent: &str,
    model: Option<&str>,
    id: SharedString,
    theme: &CreoTheme,
) -> AnyElement {
    use crate::ui::lanes_panel::{
        agent_display_label, render_brand_agent_icon, resolve_brand_agent_icon_or_robot,
    };

    div()
        .id(id)
        .role(gpui::Role::Image)
        .aria_label(agent_display_label(agent))
        .flex_shrink_0()
        .size(logical_px(USER_CHAT_BADGE_PX))
        .rounded_full()
        .bg(to_rgba(theme.surface_bg_emphasis))
        .border_1()
        .border_color(to_rgba(theme.surface_border))
        .flex()
        .items_center()
        .justify_center()
        .child(render_brand_agent_icon(
            resolve_brand_agent_icon_or_robot(agent, model),
            USER_CHAT_BADGE_ICON_PX,
            to_hsla(theme.text_secondary),
            1.0,
        ))
        .into_any_element()
}

/// プリセットを `CreoIcon` にする（大きさ・色は呼び出し側で付ける）。
#[must_use]
pub fn user_chat_icon(icon: UserChatIcon) -> CreoIcon {
    match (icon.builtin(), icon.custom_svg()) {
        (Some(name), _) => CreoIcon::new(name),
        (None, Some(bytes)) => CreoIcon::from_svg_bytes(bytes),
        // 全プリセットがどちらかを持つことはテストで保証している
        (None, None) => CreoIcon::new(CreoIconName::Robot),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_presets_round_trip_through_slug() {
        let mut seen = std::collections::HashSet::new();
        for icon in UserChatIcon::ALL {
            assert!(seen.insert(icon.slug()), "slug が重複: {}", icon.slug());
            assert_eq!(UserChatIcon::from_slug(icon.slug()), Some(icon));
            assert_eq!(UserChatIcon::from_setting(Some(icon.slug())), icon);
            assert!(!icon.label().is_empty());
        }
        assert_eq!(seen.len(), 8);
    }

    #[test]
    fn slugs_match_the_spec() {
        let slugs: Vec<&str> = UserChatIcon::ALL.iter().map(|i| i.slug()).collect();
        assert_eq!(
            slugs,
            vec![
                "user",
                "user-circle",
                "headphones",
                "terminal",
                "compass",
                "cat",
                "coffee",
                "sparkles"
            ]
        );
    }

    #[test]
    fn missing_or_unknown_setting_falls_back_to_user() {
        assert_eq!(UserChatIcon::default(), UserChatIcon::User);
        assert_eq!(UserChatIcon::from_setting(None), UserChatIcon::User);
        assert_eq!(UserChatIcon::from_setting(Some("")), UserChatIcon::User);
        assert_eq!(
            UserChatIcon::from_setting(Some("dragon")),
            UserChatIcon::User
        );
        assert_eq!(UserChatIcon::from_slug("dragon"), None);
        // 前後の空白と大文字は寛容に読む（手編集の TOML 向け）
        assert_eq!(
            UserChatIcon::from_setting(Some("  Headphones ")),
            UserChatIcon::Headphones
        );
    }

    #[test]
    fn every_preset_has_exactly_one_glyph_source() {
        for icon in UserChatIcon::ALL {
            assert!(
                icon.custom_svg().is_some() != icon.builtin().is_some(),
                "{icon:?} は組み込みか埋め込み SVG のどちらか一方だけを持つ"
            );
        }
        assert_eq!(
            UserChatIcon::Terminal.builtin(),
            Some(CreoIconName::Terminal)
        );
        assert_eq!(UserChatIcon::Compass.builtin(), Some(CreoIconName::Compass));
        assert_eq!(
            UserChatIcon::Sparkles.builtin(),
            Some(CreoIconName::Sparkles)
        );
    }

    #[test]
    fn badge_ids_are_unique_per_message() {
        let a = user_chat_badge_id("lead", 0, 1);
        assert_ne!(a, user_chat_badge_id("lead", 0, 2));
        assert_ne!(a, user_chat_badge_id("lead", 1, 1));
        assert_ne!(a, user_chat_badge_id("other", 0, 1));
        // CreoIcon の既定 id（creo-icon:{label}）とは重ならない
        assert!(!a.starts_with("creo-icon:"));
    }

    #[test]
    fn agent_badge_ids_are_unique_per_message_and_do_not_collide() {
        let a = agent_chat_badge_id("lead", 0, 1);
        assert_eq!(a.as_ref(), "agent-chat-badge:lead:0:1");
        assert_ne!(a, agent_chat_badge_id("lead", 0, 2));
        assert_ne!(a, agent_chat_badge_id("lead", 1, 1));
        assert_ne!(a, agent_chat_badge_id("other", 0, 1));
        // 同じ発言位置の User バッジとも、CreoIcon の既定 id とも重ならない
        assert_ne!(a, user_chat_badge_id("lead", 0, 1));
        assert!(!a.starts_with("user-chat-badge:"));
        assert!(!a.starts_with("creo-icon:"));
    }

    #[test]
    fn custom_svgs_are_opaque_256_grid_masks() {
        let custom = [
            UserChatIcon::User,
            UserChatIcon::UserCircle,
            UserChatIcon::Headphones,
            UserChatIcon::Cat,
            UserChatIcon::Coffee,
        ];
        for icon in custom {
            let bytes = icon.custom_svg().expect("埋め込み SVG がある");
            let svg = std::str::from_utf8(&bytes).expect("UTF-8");
            assert!(
                svg.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\""),
                "{icon:?}"
            );
            assert!(svg.contains("viewBox=\"0 0 256 256\""), "{icon:?}");
            assert!(svg.contains("fill=\"#000000\""), "{icon:?}");
            assert!(!svg.contains("currentColor"), "{icon:?}");
            assert!(svg.contains("<path"), "{icon:?}");
            assert!(svg.trim_end().ends_with("</svg>"), "{icon:?}");
        }
    }
}
