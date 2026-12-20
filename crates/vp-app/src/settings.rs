use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use club_kdl::{KdlDeserialize, KdlSerialize};
use gpui::SharedString;
use serde::{Deserialize, Serialize};

use crate::chat::user_icon::UserChatIcon;
use crate::ui::rrail::RrailTab;

/// 正本ファイル（KDL）。
const SETTINGS_FILE: &str = "vp-app.kdl";
/// 旧形式（TOML）。`vp-app.kdl` が無いときだけ読み、`vp-app.kdl` へ移行する。
const LEGACY_SETTINGS_FILE: &str = "vp-app.toml";

/// `vp-app.kdl` の文書形（data）。`Settings` の公開 field 形を変えないための写像先。
///
/// 手編集で値が欠けても全体が既定に倒れないよう、全 child を省略可能にしている。
#[derive(Debug, Default, KdlDeserialize, KdlSerialize)]
#[kdl(document)]
struct SettingsDoc {
    #[kdl(child, name = "developer-mode", unwrap_arg)]
    developer_mode: Option<bool>,
    #[kdl(child, name = "default-repo-root", unwrap_arg)]
    default_repo_root: Option<String>,
    #[kdl(child, name = "ui-font-family", unwrap_arg)]
    ui_font_family: Option<String>,
    #[kdl(child, name = "mono-font-family", unwrap_arg)]
    mono_font_family: Option<String>,
    #[kdl(child, name = "show-shortcut-hints", unwrap_arg)]
    show_shortcut_hints: Option<bool>,
    #[kdl(child, name = "user-chat-icon", unwrap_arg)]
    user_chat_icon: Option<String>,
    #[kdl(child, name = "theme", unwrap_arg)]
    theme: Option<String>,
    /// `rrail-tab-width tab=inspector px=520.0` を 1 タブ 1 行で並べる。
    #[kdl(children, name = "rrail-tab-width")]
    rrail_tab_widths: Vec<TabWidthNode>,
    /// `atlas-order "atl-creo" "atl-vp" "spec:plugins"` — Lanes `ATLASES` のグループの並び（1 行）。
    #[kdl(child, name = "atlas-order")]
    atlas_order: Option<AtlasOrderNode>,
    /// `dismissed-failed-before-ms 1797708267318` — Bottom Edge の `×` で閉じた時刻（epoch ms）。
    #[kdl(child, name = "dismissed-failed-before-ms", unwrap_arg)]
    dismissed_failed_before_ms: Option<u64>,
}

#[derive(Debug, Default, KdlDeserialize, KdlSerialize)]
#[kdl(name = "atlas-order")]
struct AtlasOrderNode {
    #[kdl(arguments)]
    keys: Vec<String>,
}

#[derive(Debug, Default, KdlDeserialize, KdlSerialize)]
#[kdl(name = "rrail-tab-width")]
struct TabWidthNode {
    /// `RrailTab::slug`。
    #[kdl(property)]
    tab: Option<String>,
    #[kdl(property)]
    px: Option<Px>,
}

/// タブ幅（px）。手編集の `px=400`（整数）も `px=400.0` も受ける。
///
/// club-kdl の `f64` は float しか受けず、整数 1 つで文書全体が既定に倒れるため。
/// 旧 TOML の f64 も整数を受けていたので、手編集の許容を保つ。
#[derive(Debug, Clone, Copy)]
struct Px(f64);

impl<'de> club_kdl::FromKdlValue<'de> for Px {
    fn from_kdl_value(value: &'de club_kdl::Value<'de>) -> club_kdl::Result<Self> {
        match value {
            club_kdl::Value::Float(f) => Ok(Self(*f)),
            club_kdl::Value::Integer(i) => Ok(Self(*i as f64)),
            other => Err(club_kdl::Error::type_mismatch("number", other)),
        }
    }
}

impl club_kdl::ser::ToKdlValue for Px {
    fn to_kdl_value(&self) -> club_kdl::Value<'_> {
        club_kdl::Value::Float(self.0)
    }
}

impl From<&Settings> for SettingsDoc {
    fn from(s: &Settings) -> Self {
        Self {
            developer_mode: s.developer_mode,
            default_repo_root: s.default_repo_root.clone(),
            ui_font_family: s.ui_font_family.clone(),
            mono_font_family: s.mono_font_family.clone(),
            show_shortcut_hints: s.show_shortcut_hints,
            user_chat_icon: s.user_chat_icon.clone(),
            theme: s.theme.clone(),
            rrail_tab_widths: s
                .rrail_tab_widths
                .iter()
                .map(|(tab, px)| TabWidthNode {
                    tab: Some(tab.clone()),
                    px: Some(Px(*px)),
                })
                .collect(),
            atlas_order: (!s.atlas_order.is_empty()).then(|| AtlasOrderNode {
                keys: s.atlas_order.clone(),
            }),
            dismissed_failed_before_ms: s.dismissed_failed_before_ms,
        }
    }
}

impl From<SettingsDoc> for Settings {
    fn from(d: SettingsDoc) -> Self {
        Self {
            developer_mode: d.developer_mode,
            default_repo_root: d.default_repo_root,
            ui_font_family: d.ui_font_family,
            mono_font_family: d.mono_font_family,
            show_shortcut_hints: d.show_shortcut_hints,
            user_chat_icon: d.user_chat_icon,
            theme: d.theme,
            rrail_tab_widths: d
                .rrail_tab_widths
                .into_iter()
                .filter_map(|n| Some((n.tab?, n.px?.0)))
                .collect(),
            atlas_order: d.atlas_order.map(|n| n.keys).unwrap_or_default(),
            dismissed_failed_before_ms: d.dismissed_failed_before_ms,
        }
    }
}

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
    /// Lanes `ATLASES` のグループの並び（Atlas 鍵 = 解決できた Atlas は ID、できない指定は `spec:<小文字>`）。
    /// 書かれたグループがこの順で先に並び、残りは登録順で後ろ（[`crate::ui::lanes_atlases::promote_to_atlases`]）。
    /// 正規化は [`Settings::normalized`]（trim・空除去・重複除去）。
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub atlas_order: Vec<String>,
    /// Bottom Edge の Chain 失敗表示を `×` で閉じた時刻（epoch ms）。`finished_at_ms` がこれ以下の
    /// `Failed` run は、再起動しても Bottom Edge に出さない（`None` = 閉じたことが無い）。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub dismissed_failed_before_ms: Option<u64>,
}

/// `atlas_order` を正規化する（前後の空白・空要素・重複を落とす。鍵は大小文字を区別する —
/// Atlas ID と `spec:<小文字>` は既に正規形）。
#[must_use]
pub fn normalized_atlas_order(raw: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for key in raw {
        let key = key.trim();
        if !key.is_empty() && !out.iter().any(|k| k == key) {
            out.push(key.to_string());
        }
    }
    out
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

    /// KDL 文字列から復元する（空文書は既定）。font 名は正規化する。
    pub fn from_kdl(s: &str) -> anyhow::Result<Self> {
        let doc: SettingsDoc = if s.trim().is_empty() {
            SettingsDoc::default()
        } else {
            club_kdl::from_str(s)?
        };
        Ok(Self::from(doc).normalized())
    }

    /// KDL 文字列へ書き出す。未設定（`None` / 空 map）の項目は出さない。
    pub fn to_kdl(&self) -> anyhow::Result<String> {
        Ok(club_kdl::to_string_pretty(&SettingsDoc::from(self))?)
    }

    fn normalized(mut self) -> Self {
        self.ui_font_family = normalized_font_name(self.ui_font_family.as_deref());
        self.mono_font_family = normalized_font_name(self.mono_font_family.as_deref());
        self.atlas_order = normalized_atlas_order(std::mem::take(&mut self.atlas_order));
        self
    }

    pub fn load() -> Self {
        let Some(p) = Self::path() else {
            tracing::warn!("config dir 取得失敗、Settings::default() を使用");
            return Self::default();
        };
        Self::load_from(p.parent().unwrap_or_else(|| Path::new(".")))
    }

    /// `dir` の `vp-app.kdl` を優先して読む。無ければ旧 `vp-app.toml` を読み、`vp-app.kdl` へ移行する。
    /// 旧 `vp-app.toml` はダウングレード安全のため消さない。
    fn load_from(dir: &Path) -> Self {
        let kdl_path = dir.join(SETTINGS_FILE);
        if kdl_path.exists() {
            return match std::fs::read_to_string(&kdl_path) {
                Ok(s) => match Self::from_kdl(&s) {
                    Ok(settings) => {
                        tracing::info!("Settings 読込: {}", kdl_path.display());
                        settings
                    }
                    Err(e) => {
                        tracing::warn!(
                            "Settings KDL パース失敗 ({}): {} - default を使用",
                            kdl_path.display(),
                            e
                        );
                        Self::default()
                    }
                },
                Err(e) => {
                    tracing::warn!(
                        "Settings 読込失敗 ({}): {} - default を使用",
                        kdl_path.display(),
                        e
                    );
                    Self::default()
                }
            };
        }

        let legacy_path = dir.join(LEGACY_SETTINGS_FILE);
        if !legacy_path.exists() {
            return Self::default();
        }
        let legacy = std::fs::read_to_string(&legacy_path)
            .map_err(anyhow::Error::from)
            .and_then(|s| toml::from_str::<Settings>(&s).map_err(anyhow::Error::from));
        match legacy {
            Ok(settings) => {
                let settings = settings.normalized();
                match settings.save_to(dir) {
                    Ok(()) => tracing::info!(
                        "Settings を {} から {} へ移行",
                        legacy_path.display(),
                        kdl_path.display()
                    ),
                    Err(e) => tracing::warn!(
                        "Settings 移行の保存に失敗 ({}): {e} - 次回起動で再試行",
                        kdl_path.display()
                    ),
                }
                settings
            }
            Err(e) => {
                tracing::warn!(
                    "旧 Settings TOML 読込失敗 ({}): {} - default を使用",
                    legacy_path.display(),
                    e
                );
                Self::default()
            }
        }
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let p = Self::path().ok_or_else(|| anyhow::anyhow!("config_dir が解決できない"))?;
        self.save_to(p.parent().unwrap_or_else(|| Path::new(".")))
    }

    /// 一時ファイルへ書いて rename する（atomic write）。
    fn save_to(&self, dir: &Path) -> anyhow::Result<()> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};

        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

        std::fs::create_dir_all(dir)?;
        let path = dir.join(SETTINGS_FILE);
        let body = self.to_kdl()?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("kdl.tmp{}.{seq}", std::process::id()));
        let written = (|| -> std::io::Result<()> {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(body.as_bytes())?;
            f.sync_all()?;
            std::fs::rename(&tmp, &path)
        })();
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        tracing::info!("Settings 保存: {}", path.display());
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

        let serialized = s.to_kdl().unwrap();
        assert!(!serialized.contains("font-family"));
        assert!(!serialized.contains("show-shortcut-hints"));
        assert!(!serialized.contains("user-chat-icon"));
        assert!(!serialized.contains("theme"));
        assert!(!serialized.contains("rrail-tab-width"));
        assert!(!serialized.contains("atlas-order"));
        assert!(!serialized.contains("null"));
        assert_eq!(s.user_chat_icon(), UserChatIcon::User);
        assert_eq!(s.default_theme_id(), creo_ui_gpui::CreoThemeId::MintDark);
    }

    #[test]
    fn user_chat_icon_round_trips_through_kdl_and_falls_back_when_unknown() {
        let s = Settings {
            user_chat_icon: Some(UserChatIcon::Cat.slug().to_string()),
            ..Default::default()
        };
        let kdl = s.to_kdl().unwrap();
        assert!(kdl.contains("user-chat-icon"));
        let parsed = Settings::from_kdl(&kdl).unwrap();
        assert_eq!(parsed.user_chat_icon.as_deref(), Some("cat"));
        assert_eq!(parsed.user_chat_icon(), UserChatIcon::Cat);

        // 手編集などで未知の slug が入っていても読み込みは成功し、表示は User に倒れる
        let unknown = Settings::from_kdl("user-chat-icon \"dragon\"\n").unwrap();
        assert_eq!(unknown.user_chat_icon.as_deref(), Some("dragon"));
        assert_eq!(unknown.user_chat_icon(), UserChatIcon::User);

        // フィールド無しは User
        let legacy = Settings::from_kdl("developer-mode #true\n").unwrap();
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
    fn dismissed_failed_before_ms_round_trips_and_is_backward_compatible() {
        let s = Settings {
            dismissed_failed_before_ms: Some(1_797_708_267_318),
            ..Default::default()
        };
        let kdl = s.to_kdl().unwrap();
        assert!(kdl.contains("dismissed-failed-before-ms"));
        let parsed = Settings::from_kdl(&kdl).unwrap();
        assert_eq!(parsed.dismissed_failed_before_ms, Some(1_797_708_267_318));
        // 既存設定（項目なし）は None のまま読める
        let legacy = Settings::from_kdl("developer-mode #true\n").unwrap();
        assert_eq!(legacy.dismissed_failed_before_ms, None);
        assert!(!Settings::default().to_kdl().unwrap().contains("dismissed"));
    }

    #[test]
    fn rrail_tab_widths_round_trip_through_kdl() {
        let mut s = Settings::default();
        s.set_rrail_tab_width(RrailTab::Inspector, 520.0);
        s.set_rrail_tab_width(RrailTab::Prs, 340.0);
        let kdl = s.to_kdl().unwrap();
        assert!(kdl.contains("rrail-tab-width"));
        let parsed = Settings::from_kdl(&kdl).unwrap();
        assert_eq!(parsed.rrail_tab_width(RrailTab::Inspector), Some(520.0));
        assert_eq!(parsed.rrail_tab_width(RrailTab::Prs), Some(340.0));
        assert_eq!(parsed.rrail_tab_width(RrailTab::Code), None);

        // フィールド無しは空
        let legacy = Settings::from_kdl("developer-mode #true\n").unwrap();
        assert!(legacy.rrail_tab_widths.is_empty());

        // 手編集の欠けた行は捨てて、残りは読む。非有限値は解決時に None
        let hand = Settings::from_kdl(
            "rrail-tab-width tab=prs\nrrail-tab-width tab=code px=#inf\nrrail-tab-width tab=logs px=400.0\n",
        )
        .unwrap();
        assert_eq!(hand.rrail_tab_width(RrailTab::Prs), None);
        assert_eq!(hand.rrail_tab_width(RrailTab::Code), None);
        assert_eq!(hand.rrail_tab_width(RrailTab::Logs), Some(400.0));

        // 整数の px（`px=400`）でも文書全体は既定に倒れず、他の設定も読める
        let int =
            Settings::from_kdl("developer-mode #true\nrrail-tab-width tab=logs px=400\n").unwrap();
        assert_eq!(int.developer_mode, Some(true));
        assert_eq!(int.rrail_tab_width(RrailTab::Logs), Some(400.0));
    }

    #[test]
    fn round_trip_kdl() {
        let s = Settings {
            developer_mode: Some(true),
            default_repo_root: Some("/home/mito/repos".to_string()),
            ui_font_family: Some("Gen Interface JP".to_string()),
            mono_font_family: Some("UDEV Gothic NF".to_string()),
            show_shortcut_hints: Some(false),
            user_chat_icon: Some("headphones".to_string()),
            theme: Some("sora-dark".to_string()),
            rrail_tab_widths: BTreeMap::new(),
            atlas_order: Vec::new(),
            dismissed_failed_before_ms: Some(1_797_708_267_318),
        };
        let parsed = Settings::from_kdl(&s.to_kdl().unwrap()).unwrap();
        assert_eq!(parsed.dismissed_failed_before_ms, Some(1_797_708_267_318));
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
        assert_eq!(parsed.theme.as_deref(), Some("sora-dark"));

        let explicit_on = Settings {
            show_shortcut_hints: Some(true),
            ..Default::default()
        };
        let parsed_on = Settings::from_kdl(&explicit_on.to_kdl().unwrap()).unwrap();
        assert_eq!(parsed_on.show_shortcut_hints, Some(true));

        // font / shortcut hint が無い KDL は None 既定
        let legacy = Settings::from_kdl("developer-mode #false\n").unwrap();
        assert_eq!(legacy.developer_mode, Some(false));
        assert_eq!(legacy.ui_font_family, None);
        assert_eq!(legacy.show_shortcut_hints, None);
        assert!(legacy.show_shortcut_hints_enabled());

        // 読み込み時に font 名を正規化する
        let hidden =
            Settings::from_kdl("ui-font-family \".SF NS\"\nmono-font-family \"  Menlo \"\n")
                .unwrap();
        assert_eq!(hidden.ui_font_family, None);
        assert_eq!(hidden.mono_font_family.as_deref(), Some("Menlo"));

        // 空文書は既定
        assert!(Settings::from_kdl("  \n").unwrap().developer_mode.is_none());
    }

    // 旧 vp-app.toml → vp-app.kdl の自動移行
    #[test]
    fn load_migrates_legacy_toml_and_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("vp-app.toml"),
            "developer_mode = true\ndefault_repo_root = \"/r\"\nui_font_family = \"  Gen  \"\nmono_font_family = \".SF NS\"\nshow_shortcut_hints = false\nuser_chat_icon = \"cat\"\ntheme = \"sora-dark\"\n\n[rrail_tab_widths]\ninspector = 520.0\n",
        )
        .unwrap();

        let s = Settings::load_from(dir.path());
        assert_eq!(s.developer_mode, Some(true));
        assert_eq!(s.default_repo_root.as_deref(), Some("/r"));
        assert_eq!(s.ui_font_family.as_deref(), Some("Gen"));
        assert_eq!(s.mono_font_family, None);
        assert_eq!(s.show_shortcut_hints, Some(false));
        assert_eq!(s.user_chat_icon(), UserChatIcon::Cat);
        assert_eq!(s.default_theme_id(), creo_ui_gpui::CreoThemeId::SoraDark);
        assert_eq!(s.rrail_tab_width(RrailTab::Inspector), Some(520.0));

        // vp-app.kdl が生成され、旧 toml は残る
        assert!(dir.path().join("vp-app.kdl").exists());
        assert!(dir.path().join("vp-app.toml").exists());
        // 次回は KDL から同じ内容を読める
        let again = Settings::load_from(dir.path());
        assert_eq!(again.user_chat_icon.as_deref(), Some("cat"));
        assert_eq!(again.rrail_tab_width(RrailTab::Inspector), Some(520.0));
        assert_eq!(again.ui_font_family.as_deref(), Some("Gen"));
    }

    #[test]
    fn load_prefers_kdl_over_legacy_toml() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("vp-app.toml"), "developer_mode = true\n").unwrap();
        std::fs::write(dir.path().join("vp-app.kdl"), "developer-mode #false\n").unwrap();
        let s = Settings::load_from(dir.path());
        assert_eq!(s.developer_mode, Some(false));
    }

    #[test]
    fn load_falls_back_to_default_on_broken_kdl_without_rewriting_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("vp-app.toml"), "developer_mode = true\n").unwrap();
        std::fs::write(dir.path().join("vp-app.kdl"), "developer-mode {{{ \"\n").unwrap();
        let s = Settings::load_from(dir.path());
        assert_eq!(s.developer_mode, None);
        // 読み込みでは壊れた KDL を書き換えない（保存は別。次の保存で既定値の内容に置き換わる）
        assert_eq!(
            std::fs::read_to_string(dir.path().join("vp-app.kdl")).unwrap(),
            "developer-mode {{{ \"\n"
        );
    }

    #[test]
    fn load_without_any_file_is_default_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let s = Settings::load_from(dir.path());
        assert_eq!(s.developer_mode, None);
        assert!(!dir.path().join("vp-app.kdl").exists());
    }

    #[test]
    fn save_to_writes_kdl_atomically_without_leftover_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let s = Settings {
            theme: Some("sora-dark".into()),
            ..Default::default()
        };
        s.save_to(dir.path()).unwrap();
        s.save_to(dir.path()).unwrap();
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["vp-app.kdl".to_string()]);
        assert_eq!(
            Settings::load_from(dir.path()).theme.as_deref(),
            Some("sora-dark")
        );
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
    fn theme_round_trips_through_kdl_and_falls_back_when_unknown() {
        use creo_ui_gpui::CreoThemeId;

        let default_settings = Settings::default();
        assert_eq!(default_settings.theme, None);
        assert_eq!(default_settings.default_theme_id(), CreoThemeId::MintDark);
        assert!(!default_settings.to_kdl().unwrap().contains("theme"));

        let s = Settings {
            theme: Some("sora-dark".into()),
            ..Default::default()
        };
        let encoded = s.to_kdl().unwrap();
        // KDL v2 は識別子として有効な文字列を引用符なしで書く
        assert!(encoded.contains("theme sora-dark"));
        let decoded = Settings::from_kdl(&encoded).unwrap();
        assert_eq!(decoded.default_theme_id(), CreoThemeId::SoraDark);

        let padded = Settings::from_kdl("theme \"  oldschool-light \"\n").unwrap();
        assert_eq!(padded.default_theme_id(), CreoThemeId::OldschoolLight);

        let unknown = Settings::from_kdl("theme \"neon-cyber\"\n").unwrap();
        assert_eq!(unknown.theme.as_deref(), Some("neon-cyber"));
        assert_eq!(unknown.default_theme_id(), CreoThemeId::MintDark);
    }

    #[test]
    fn atlas_order_round_trips_as_one_line_and_normalizes() {
        let s = Settings {
            atlas_order: vec!["atl-creo".into(), "atl-vp".into(), "spec:plugins".into()],
            ..Default::default()
        };
        let kdl = s.to_kdl().unwrap();
        assert!(
            kdl.lines().any(|l| l.starts_with("atlas-order")
                && l.contains("atl-creo")
                && l.contains("spec:plugins")),
            "{kdl}"
        );
        let back = Settings::from_kdl(&kdl).unwrap();
        assert_eq!(back.atlas_order, s.atlas_order);

        let messy = Settings::from_kdl("atlas-order \" a \" \"\" \"b\" \"a\"\n").unwrap();
        assert_eq!(messy.atlas_order, vec!["a", "b"]);
        assert!(Settings::from_kdl("").unwrap().atlas_order.is_empty());
    }
}
