use std::collections::BTreeMap;
use std::path::PathBuf;

use gpui::SharedString;
use serde::{Deserialize, Serialize};

use crate::chat::user_icon::UserChatIcon;
use crate::ui::rrail::RrailTab;

const SETTINGS_FILE: &str = "vp-app.toml";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Settings {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub developer_mode: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub default_repo_root: Option<String>,
    /// Custom main UI font family (`None` = OS standard UI font).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub ui_font_family: Option<String>,
    /// Custom monospace font family for code & console (`None` = OS standard monospace font).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub mono_font_family: Option<String>,
    /// Whether inline keyboard shortcut badges/hints (e.g. titlebar `⌘K`) are shown in the UI (`None` = true).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub show_shortcut_hints: Option<bool>,
    /// Chat のユーザー発言ヘッダーに出すアイコンの slug（`None` / 未知 = `user`）。
    /// 解決は [`Settings::user_chat_icon`] を通す。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub user_chat_icon: Option<String>,
    /// ユーザ既定の Creo テーマ id（`None` / 未知 = `mint-dark`）。新規・未設定 Window の初期テーマになる。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub theme: Option<String>,
    /// R-Peek（右ドロワー）のタブ別の専用幅（key = [`RrailTab::slug`]、値 = px）。
    /// 無いタブは共通のベース幅（`session.json` の `rrail_drawer_width`）に従う。
    /// 解決は [`Settings::rrail_tab_width`] を通す。
    #[serde(skip_serializing_if = "BTreeMap::is_empty", default)]
    pub rrail_tab_widths: BTreeMap<String, f64>,
}

/// Normalize an optional font family name.
///
/// Trims surrounding whitespace and maps empty strings or hidden internal OS font names starting
/// with `'.'` (e.g. `".SystemUIFont"`, `".SF NS"`) to `None` (= OS standard default).
#[must_use]
pub fn normalized_font_name(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.starts_with('.') {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Sanitize system-installed font family names from `window.text_system().all_font_names()`:
/// trims whitespace, excludes blank and `.`-prefixed hidden system fonts, sorts
/// case-insensitively, and deduplicates case-insensitively while keeping deterministic casing.
#[must_use]
pub fn sanitize_system_font_names(raw: Vec<String>) -> Vec<String> {
    let mut keyed: Vec<(String, String)> = raw
        .into_iter()
        .filter_map(|name| {
            let trimmed = name.trim();
            if trimmed.is_empty() || trimmed.starts_with('.') {
                return None;
            }
            let owned = if trimmed.len() == name.len() {
                name
            } else {
                trimmed.to_owned()
            };
            Some((owned.to_lowercase(), owned))
        })
        .collect();
    keyed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    keyed.dedup_by(|a, b| a.0 == b.0);
    keyed.into_iter().map(|(_, name)| name).collect()
}

/// Filter sanitized system font names by a case-insensitive substring query.
#[must_use]
pub fn filter_font_names<'a>(fonts: &'a [String], query: &str) -> Vec<&'a str> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return fonts.iter().map(String::as_str).collect();
    }
    let needle = trimmed.to_lowercase();
    fonts
        .iter()
        .filter(|name| name.to_lowercase().contains(&needle))
        .map(String::as_str)
        .collect()
}

/// Resolve a configured font family name against the machine's sanitized `installed` font list.
///
/// Returns `(effective_font, missing)`:
/// - `None` (or empty / `.`-prefixed) -> `(None, false)` (OS standard default, not missing)
/// - Installed match (exact match preferred, then case-insensitive) -> `(Some(exact_installed_name), false)`
/// - Configured but absent from `installed` -> `(None, true)` (safe fallback to OS standard + warning flag)
#[must_use]
pub fn resolve_effective_font(
    configured: Option<&str>,
    installed: &[String],
) -> (Option<SharedString>, bool) {
    let Some(name) = normalized_font_name(configured) else {
        return (None, false);
    };
    if let Some(exact) = installed.iter().find(|f| f.as_str() == name) {
        return (Some(SharedString::from(exact.clone())), false);
    }
    let needle = name.to_lowercase();
    if let Some(matched) = installed.iter().find(|f| f.to_lowercase() == needle) {
        return (Some(SharedString::from(matched.clone())), false);
    }
    (None, true)
}

/// 設定文字列から [`creo_ui_gpui::CreoThemeId`] を解決する（空白トリム、未知・空は `None`）。
#[must_use]
pub fn parse_theme_id(raw: Option<&str>) -> Option<creo_ui_gpui::CreoThemeId> {
    creo_ui_gpui::CreoThemeId::from_id(raw?.trim())
}

impl Settings {
    #[must_use]
    pub fn show_shortcut_hints_enabled(&self) -> bool {
        self.show_shortcut_hints.unwrap_or(true)
    }

    /// 設定からユーザーアイコンを解決する（未設定・未知の slug は `User`）。
    #[must_use]
    pub fn user_chat_icon(&self) -> UserChatIcon {
        UserChatIcon::from_setting(self.user_chat_icon.as_deref())
    }

    /// 設定からユーザ既定テーマを解決する（未設定・未知の id は `MintDark`）。
    #[must_use]
    pub fn default_theme_id(&self) -> creo_ui_gpui::CreoThemeId {
        parse_theme_id(self.theme.as_deref()).unwrap_or_default()
    }

    /// タブの専用幅。未設定・非有限値（NaN / Inf）は `None`。有限値は `[320, 560]`・4px step にスナップする。
    #[must_use]
    pub fn rrail_tab_width(&self, tab: RrailTab) -> Option<f32> {
        let raw = *self.rrail_tab_widths.get(tab.slug())?;
        if !raw.is_finite() {
            return None;
        }
        Some(crate::ui::editor_host::snap_rrail_drawer_width(raw as f32))
    }

    /// タブの専用幅を設定する（スナップ済みの値で保存）。非有限値は無視する。
    pub fn set_rrail_tab_width(&mut self, tab: RrailTab, px: f32) {
        if !px.is_finite() {
            return;
        }
        let snapped = crate::ui::editor_host::snap_rrail_drawer_width(px);
        self.rrail_tab_widths
            .insert(tab.slug().to_string(), f64::from(snapped));
    }

    /// タブの専用幅を外す（以後はベース幅に従う）。
    pub fn clear_rrail_tab_width(&mut self, tab: RrailTab) {
        self.rrail_tab_widths.remove(tab.slug());
    }

    pub fn path() -> Option<PathBuf> {
        Some(vp_paths::vp_config_dir().join(SETTINGS_FILE))
    }

    pub fn load() -> Self {
        let Some(p) = Self::path() else {
            tracing::warn!("config dir 取得失敗、Settings::default() を使用");
            return Self::default();
        };
        if !p.exists() {
            return Self::default();
        }
        match std::fs::read_to_string(&p) {
            Ok(s) => match toml::from_str::<Settings>(&s) {
                Ok(mut settings) => {
                    settings.ui_font_family =
                        normalized_font_name(settings.ui_font_family.as_deref());
                    settings.mono_font_family =
                        normalized_font_name(settings.mono_font_family.as_deref());
                    tracing::info!("Settings 読込: {}", p.display());
                    settings
                }
                Err(e) => {
                    tracing::warn!(
                        "Settings TOML パース失敗 ({}): {} - default を使用",
                        p.display(),
                        e
                    );
                    Self::default()
                }
            },
            Err(e) => {
                tracing::warn!(
                    "Settings 読込失敗 ({}): {} - default を使用",
                    p.display(),
                    e
                );
                Self::default()
            }
        }
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let p = Self::path().ok_or_else(|| anyhow::anyhow!("config_dir が解決できない"))?;
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let s = toml::to_string_pretty(self)?;
        std::fs::write(&p, s)?;
        tracing::info!("Settings 保存: {}", p.display());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_all_none() {
        let s = Settings::default();
        assert_eq!(s.developer_mode, None);
        assert_eq!(s.default_repo_root, None);
        assert_eq!(s.ui_font_family, None);
        assert_eq!(s.mono_font_family, None);
        assert_eq!(s.show_shortcut_hints, None);
        assert!(s.show_shortcut_hints_enabled());

        let serialized = toml::to_string(&s).unwrap();
        assert!(!serialized.contains("ui_font_family"));
        assert!(!serialized.contains("mono_font_family"));
        assert!(!serialized.contains("show_shortcut_hints"));
        assert!(!serialized.contains("user_chat_icon"));
        assert!(!serialized.contains("theme"));
        assert!(!serialized.contains("rrail_tab_widths"));
        assert_eq!(s.user_chat_icon(), UserChatIcon::User);
        assert_eq!(s.default_theme_id(), creo_ui_gpui::CreoThemeId::MintDark);
    }

    #[test]
    fn user_chat_icon_round_trips_through_toml_and_falls_back_when_unknown() {
        let s = Settings {
            user_chat_icon: Some(UserChatIcon::Cat.slug().to_string()),
            ..Default::default()
        };
        let toml = toml::to_string(&s).unwrap();
        assert!(toml.contains("user_chat_icon = \"cat\""));
        let parsed: Settings = toml::from_str(&toml).unwrap();
        assert_eq!(parsed.user_chat_icon.as_deref(), Some("cat"));
        assert_eq!(parsed.user_chat_icon(), UserChatIcon::Cat);

        // 手編集などで未知の slug が入っていても読み込みは成功し、表示は User に倒れる
        let unknown: Settings = toml::from_str("user_chat_icon = \"dragon\"\n").unwrap();
        assert_eq!(unknown.user_chat_icon.as_deref(), Some("dragon"));
        assert_eq!(unknown.user_chat_icon(), UserChatIcon::User);

        // 古い vp-app.toml（フィールド無し）も User
        let legacy: Settings = toml::from_str("developer_mode = true\n").unwrap();
        assert_eq!(legacy.user_chat_icon, None);
        assert_eq!(legacy.user_chat_icon(), UserChatIcon::User);
    }

    #[test]
    fn rrail_tab_width_snaps_finite_values_and_ignores_missing_or_non_finite() {
        let mut s = Settings::default();
        assert_eq!(s.rrail_tab_width(RrailTab::Code), None);

        s.set_rrail_tab_width(RrailTab::Code, 521.0);
        assert_eq!(s.rrail_tab_width(RrailTab::Code), Some(520.0));
        // 他タブには波及しない
        assert_eq!(s.rrail_tab_width(RrailTab::Prs), None);

        // 範囲外はクランプ
        s.set_rrail_tab_width(RrailTab::Logs, 9999.0);
        assert_eq!(s.rrail_tab_width(RrailTab::Logs), Some(560.0));
        s.set_rrail_tab_width(RrailTab::Logs, 10.0);
        assert_eq!(s.rrail_tab_width(RrailTab::Logs), Some(320.0));

        // set は非有限値を無視する
        s.set_rrail_tab_width(RrailTab::Skills, f32::NAN);
        assert_eq!(s.rrail_tab_width(RrailTab::Skills), None);

        // 手編集で NaN / Inf が入っていても None
        s.rrail_tab_widths.insert("prs".into(), f64::NAN);
        s.rrail_tab_widths.insert("inspector".into(), f64::INFINITY);
        assert_eq!(s.rrail_tab_width(RrailTab::Prs), None);
        assert_eq!(s.rrail_tab_width(RrailTab::Inspector), None);

        s.clear_rrail_tab_width(RrailTab::Code);
        assert_eq!(s.rrail_tab_width(RrailTab::Code), None);
    }

    #[test]
    fn rrail_tab_widths_round_trip_through_toml() {
        let mut s = Settings::default();
        s.set_rrail_tab_width(RrailTab::Inspector, 520.0);
        s.set_rrail_tab_width(RrailTab::Prs, 340.0);
        let toml = toml::to_string_pretty(&s).unwrap();
        assert!(toml.contains("rrail_tab_widths"));
        let parsed: Settings = toml::from_str(&toml).unwrap();
        assert_eq!(parsed.rrail_tab_width(RrailTab::Inspector), Some(520.0));
        assert_eq!(parsed.rrail_tab_width(RrailTab::Prs), Some(340.0));
        assert_eq!(parsed.rrail_tab_width(RrailTab::Code), None);

        // 古い vp-app.toml（フィールド無し）は空
        let legacy: Settings = toml::from_str("developer_mode = true\n").unwrap();
        assert!(legacy.rrail_tab_widths.is_empty());
    }

    #[test]
    fn round_trip_toml() {
        let s = Settings {
            developer_mode: Some(true),
            default_repo_root: Some("/home/mito/repos".to_string()),
            ui_font_family: Some("Gen Interface JP".to_string()),
            mono_font_family: Some("UDEV Gothic NF".to_string()),
            show_shortcut_hints: Some(false),
            user_chat_icon: Some("headphones".to_string()),
            theme: Some("sora-dark".to_string()),
            rrail_tab_widths: BTreeMap::new(),
        };
        let toml = toml::to_string(&s).unwrap();
        let parsed: Settings = toml::from_str(&toml).unwrap();
        assert_eq!(parsed.developer_mode, Some(true));
        assert_eq!(
            parsed.default_repo_root.as_deref(),
            Some("/home/mito/repos")
        );
        assert_eq!(parsed.ui_font_family.as_deref(), Some("Gen Interface JP"));
        assert_eq!(parsed.mono_font_family.as_deref(), Some("UDEV Gothic NF"));
        assert_eq!(parsed.show_shortcut_hints, Some(false));
        assert!(!parsed.show_shortcut_hints_enabled());
        assert_eq!(parsed.user_chat_icon.as_deref(), Some("headphones"));

        let explicit_on = Settings {
            show_shortcut_hints: Some(true),
            ..Default::default()
        };
        let on_toml = toml::to_string(&explicit_on).unwrap();
        let parsed_on: Settings = toml::from_str(&on_toml).unwrap();
        assert_eq!(parsed_on.show_shortcut_hints, Some(true));
        assert!(parsed_on.show_shortcut_hints_enabled());

        // Older vp-app.toml without font / shortcut hint fields still parses with None defaults.
        let legacy: Settings = toml::from_str("developer_mode = false\n").unwrap();
        assert_eq!(legacy.developer_mode, Some(false));
        assert_eq!(legacy.ui_font_family, None);
        assert_eq!(legacy.mono_font_family, None);
        assert_eq!(legacy.show_shortcut_hints, None);
        assert!(legacy.show_shortcut_hints_enabled());
    }

    #[test]
    fn normalized_font_name_trims_and_maps_blank_or_dot_prefixed_to_none() {
        assert_eq!(normalized_font_name(None), None);
        assert_eq!(normalized_font_name(Some("")), None);
        assert_eq!(normalized_font_name(Some("   \t\n  ")), None);
        assert_eq!(normalized_font_name(Some(".SystemUIFont")), None);
        assert_eq!(normalized_font_name(Some("  .SF NS  ")), None);
        assert_eq!(
            normalized_font_name(Some("  UDEV Gothic 35NF  ")).as_deref(),
            Some("UDEV Gothic 35NF")
        );
    }

    #[test]
    fn sanitize_system_font_names_filters_hidden_sorts_and_deduplicates_case_insensitively() {
        let raw = vec![
            "".to_string(),
            "   ".to_string(),
            ".SF NS".to_string(),
            " .AppleSystemUIFont ".to_string(),
            "menlo".to_string(),
            "  Menlo  ".to_string(),
            "UDEV Gothic NF".to_string(),
            "arial".to_string(),
            "Arial".to_string(),
            "Hiragino Sans".to_string(),
        ];
        assert_eq!(
            sanitize_system_font_names(raw),
            vec![
                "Arial".to_string(),
                "Hiragino Sans".to_string(),
                "Menlo".to_string(),
                "UDEV Gothic NF".to_string(),
            ]
        );
    }

    #[test]
    fn filter_font_names_matches_substrings_case_insensitively() {
        let fonts = vec![
            "Arial".to_string(),
            "Gen Interface JP".to_string(),
            "Hiragino Sans".to_string(),
            "UDEV Gothic 35NF".to_string(),
        ];
        assert_eq!(
            filter_font_names(&fonts, ""),
            vec![
                "Arial",
                "Gen Interface JP",
                "Hiragino Sans",
                "UDEV Gothic 35NF"
            ]
        );
        assert_eq!(
            filter_font_names(&fonts, "   "),
            vec![
                "Arial",
                "Gen Interface JP",
                "Hiragino Sans",
                "UDEV Gothic 35NF"
            ]
        );
        assert_eq!(filter_font_names(&fonts, "udev"), vec!["UDEV Gothic 35NF"]);
        assert_eq!(
            filter_font_names(&fonts, "  GEN INTERFACE "),
            vec!["Gen Interface JP"]
        );
        assert!(filter_font_names(&fonts, "NonExistent").is_empty());
    }

    #[test]
    fn resolve_effective_font_matches_installed_and_falls_back_safely_when_missing() {
        let installed = vec![
            "Gen Interface JP".to_string(),
            "Menlo".to_string(),
            "UDEV Gothic NF".to_string(),
        ];

        // Default / blank / hidden -> OS default without missing flag.
        assert_eq!(resolve_effective_font(None, &installed), (None, false));
        assert_eq!(
            resolve_effective_font(Some("   "), &installed),
            (None, false)
        );
        assert_eq!(
            resolve_effective_font(Some(".SystemUIFont"), &installed),
            (None, false)
        );

        // Exact & case-insensitive match -> returns exact installed font name, missing = false.
        assert_eq!(
            resolve_effective_font(Some("UDEV Gothic NF"), &installed),
            (Some(SharedString::from("UDEV Gothic NF")), false)
        );
        assert_eq!(
            resolve_effective_font(Some("  udev gothic nf "), &installed),
            (Some(SharedString::from("UDEV Gothic NF")), false)
        );

        // Uninstalled font -> falls back to None (OS default) with missing = true.
        assert_eq!(
            resolve_effective_font(Some("Deleted Custom Font"), &installed),
            (None, true)
        );

        // Empty installed list with configured font -> safe fallback to None with missing = true.
        assert_eq!(resolve_effective_font(Some("Menlo"), &[]), (None, true));
    }

    // Memory: mem_1Ci5DPcraNqsGro5LcckCt
    #[test]
    fn theme_round_trips_through_toml_and_falls_back_when_unknown() {
        use creo_ui_gpui::CreoThemeId;

        let default_settings = Settings::default();
        assert_eq!(default_settings.theme, None);
        assert_eq!(default_settings.default_theme_id(), CreoThemeId::MintDark);
        assert!(
            !toml::to_string(&default_settings)
                .unwrap()
                .contains("theme")
        );

        let s = Settings {
            theme: Some("sora-dark".into()),
            ..Default::default()
        };
        let encoded = toml::to_string(&s).unwrap();
        assert!(encoded.contains("theme = \"sora-dark\""));
        let decoded: Settings = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.default_theme_id(), CreoThemeId::SoraDark);

        let padded: Settings = toml::from_str("theme = \"  oldschool-light \"\n").unwrap();
        assert_eq!(padded.default_theme_id(), CreoThemeId::OldschoolLight);

        let unknown: Settings = toml::from_str("theme = \"neon-cyber\"\n").unwrap();
        assert_eq!(unknown.theme.as_deref(), Some("neon-cyber"));
        assert_eq!(unknown.default_theme_id(), CreoThemeId::MintDark);
    }
}
