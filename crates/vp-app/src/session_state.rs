//! vp-app の session UI state の永続化（instance ごとに `session.json` / `session.<N>.json`）。
//! 共有 1 file だと複数 process が互いの値を上書きするので、instance ごとに file を分ける。

use std::collections::{BTreeMap, HashMap};

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

const SESSION_FILE_PRIMARY: &str = "session.json";

fn session_file_name(instance_index: usize) -> String {
    if instance_index == 0 {
        SESSION_FILE_PRIMARY.to_string()
    } else {
        format!("session.{instance_index}.json")
    }
}

fn session_file_index(name: &str) -> Option<usize> {
    if name == SESSION_FILE_PRIMARY {
        return Some(0);
    }
    name.strip_prefix("session.")?
        .strip_suffix(".json")?
        .parse()
        .ok()
}

fn default_open() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepoUiState {
    #[serde(default)]
    pub expanded: bool,
}

pub const GEOMETRY_MIN_WIDTH: f64 = 720.0;
pub const GEOMETRY_MIN_HEIGHT: f64 = 480.0;

pub const SIDEBAR_MIN_WIDTH: f64 = 180.0;
pub const SIDEBAR_MAX_WIDTH: f64 = 640.0;
pub const RIGHT_SIDEBAR_MIN_PCT: f64 = 15.0;
pub const RIGHT_SIDEBAR_MAX_PCT: f64 = 60.0;
pub const RRAIL_DRAWER_MIN_WIDTH: f64 = 320.0;
pub const RRAIL_DRAWER_MAX_WIDTH: f64 = 560.0;

/// ⚠️ slim の幅（rail 列 48px）は [`ShellLayout::sidebar_width`] に含めない。含めると slim で終了 → full に戻した時に
/// peek が下限に潰れる。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarForm {
    #[default]
    Full,
    Slim,
}

/// ⚠️ ダウングレード互換: 保存時は `right_sidebar_width` を固定値で書き出す（[`ShellLayoutOnDisk`]）。
/// 旧版はこの key が無いと session.json 全体を `.corrupt-*` に退避して既定で起動する。読む側はどこも使わない。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(into = "ShellLayoutOnDisk")]
pub struct ShellLayout {
    pub sidebar_width: f64,
    #[serde(default)]
    pub sidebar_form: SidebarForm,
    #[serde(default)]
    pub right_sidebar_open: bool,
    #[serde(default)]
    pub right_sidebar_pct: Option<f64>,
    #[serde(default)]
    pub rrail_drawer_width: Option<f64>,
}

#[derive(Serialize)]
struct ShellLayoutOnDisk {
    sidebar_width: f64,
    /// 旧版の `is_valid`（240〜900）を通る値なら何でもよい（旧版もこの値は読まない）。
    right_sidebar_width: f64,
    sidebar_form: SidebarForm,
    right_sidebar_open: bool,
    right_sidebar_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rrail_drawer_width: Option<f64>,
}

const LEGACY_RIGHT_SIDEBAR_WIDTH: f64 = 420.0;

impl From<ShellLayout> for ShellLayoutOnDisk {
    fn from(l: ShellLayout) -> Self {
        Self {
            sidebar_width: l.sidebar_width,
            right_sidebar_width: LEGACY_RIGHT_SIDEBAR_WIDTH,
            sidebar_form: l.sidebar_form,
            right_sidebar_open: l.right_sidebar_open,
            right_sidebar_pct: l.right_sidebar_pct,
            rrail_drawer_width: l.rrail_drawer_width,
        }
    }
}

impl ShellLayout {
    pub fn is_valid(&self) -> bool {
        self.sidebar_width.is_finite()
            && (SIDEBAR_MIN_WIDTH..=SIDEBAR_MAX_WIDTH).contains(&self.sidebar_width)
            && self
                .right_sidebar_pct
                .is_none_or(|p| (RIGHT_SIDEBAR_MIN_PCT..=RIGHT_SIDEBAR_MAX_PCT).contains(&p))
            && self.rrail_drawer_width.is_none_or(|w| {
                w.is_finite() && (RRAIL_DRAWER_MIN_WIDTH..=RRAIL_DRAWER_MAX_WIDTH).contains(&w)
            })
    }

    pub fn clamped(mut self) -> Self {
        if !self.sidebar_width.is_finite() {
            self.sidebar_width = SIDEBAR_MIN_WIDTH;
        }
        self.sidebar_width = self
            .sidebar_width
            .clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH);
        // 比率は壊れていたら未 drag に戻す — f64 の clamp は NaN を素通しする
        self.right_sidebar_pct = self
            .right_sidebar_pct
            .filter(|p| p.is_finite())
            .map(|p| p.clamp(RIGHT_SIDEBAR_MIN_PCT, RIGHT_SIDEBAR_MAX_PCT));
        self.rrail_drawer_width = self
            .rrail_drawer_width
            .filter(|w| w.is_finite())
            .map(|w| w.clamp(RRAIL_DRAWER_MIN_WIDTH, RRAIL_DRAWER_MAX_WIDTH));
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayMode {
    #[default]
    Windowed,
    Fullscreen,
}

/// 単位は LogicalPixel（raw physical pixel だと HiDPI 切替で破綻する）。保存 monitor が消えていれば primary 内に clamp する。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowGeometry {
    pub width: f64,
    pub height: f64,
    pub x: f64,
    pub y: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor: Option<String>,
    /// 全画面時は x/y/width/height に直前の windowed 値を保持し（fullscreen frame で上書きしない）、復元は windowed で build → `set_fullscreen`。
    #[serde(default)]
    pub display_mode: DisplayMode,
}

impl WindowGeometry {
    pub fn is_valid(&self) -> bool {
        self.width >= GEOMETRY_MIN_WIDTH
            && self.height >= GEOMETRY_MIN_HEIGHT
            && self.width.is_finite()
            && self.height.is_finite()
            && self.x.is_finite()
            && self.y.is_finite()
    }
}

/// 1 Repo ぶんの熱量（data）。`heat_score` は `last_heat_ms` 時点の値で、読むときに
/// 半減期 4 時間で減衰させる（[`crate::ui::lanes_layers::decayed_heat`]）。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct RepoWarmthEntry {
    #[serde(default)]
    pub heat_score: f64,
    #[serde(default)]
    pub last_heat_ms: u64,
}

impl RepoWarmthEntry {
    /// `now_ms` 時点の熱量。
    #[must_use]
    pub fn warmth_at(&self, now_ms: u64) -> f64 {
        crate::ui::lanes_layers::decayed_heat(self.heat_score, self.last_heat_ms, now_ms)
    }
}

/// ⚠️ 撤去した旧 field を持つ file も読めるよう `deny_unknown_fields` は付けない（読めないと file ごと `.corrupt-*` に退避される）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionState {
    #[serde(default)]
    pub repos: HashMap<String, RepoUiState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_lane_address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currents_order: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_geometry: Option<WindowGeometry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_layout: Option<ShellLayout>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub pane_stow: HashMap<String, serde_json::Value>,
    /// lane（address key）ごとの Workspace の並列ペイン配置。pane id は `s<session key>`。
    /// 旧版は知らない key を無視して読む（`deny_unknown_fields` を付けないので互換）。
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub lane_pane_layouts: HashMap<String, creo_ui_gpui::PaneLayout>,
    /// repo path ごとの熱量（Lanes の `PROCESSINGS` で、ピン無しの稼働 Repo を並べる元）。
    /// 旧版は知らない key を無視して読むので互換。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub repo_warmth: BTreeMap<String, RepoWarmthEntry>,
    /// この Window 個別の Creo テーマ id（`None` = ユーザ既定 [`crate::settings::Settings::default_theme_id`] に従う）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    #[serde(default = "default_open")]
    pub open: bool,

    #[serde(skip)]
    instance_index: usize,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            repos: HashMap::new(),
            active_lane_address: None,
            currents_order: None,
            window_geometry: None,
            shell_layout: None,
            pane_stow: HashMap::new(),
            lane_pane_layouts: HashMap::new(),
            repo_warmth: BTreeMap::new(),
            theme: None,
            open: true,
            instance_index: 0,
        }
    }
}

impl SessionState {
    /// Repo に熱を加える。窓でまとめる種類で、前回から [`WARMTH_COALESCE_MS`] 以内なら何もしない。
    /// 変わったら `true`（呼び手が保存する）。
    ///
    /// [`WARMTH_COALESCE_MS`]: crate::ui::lanes_layers::WARMTH_COALESCE_MS
    pub fn note_repo_heat(
        &mut self,
        repo_path: &str,
        kind: crate::ui::lanes_layers::HeatKind,
        now_ms: u64,
    ) -> bool {
        if repo_path.is_empty() {
            return false;
        }
        let entry = self.repo_warmth.entry(repo_path.to_string()).or_default();
        if kind.coalesces()
            && entry.last_heat_ms > 0
            && now_ms.saturating_sub(entry.last_heat_ms)
                < crate::ui::lanes_layers::WARMTH_COALESCE_MS
        {
            return false;
        }
        entry.heat_score = entry.warmth_at(now_ms) + kind.weight();
        entry.last_heat_ms = now_ms;
        true
    }

    pub fn path(instance_index: usize) -> Option<PathBuf> {
        Some(vp_paths::vp_state_dir().join(session_file_name(instance_index)))
    }

    pub fn load(instance_index: usize) -> Self {
        let fallback = || Self {
            instance_index,
            ..Self::default()
        };
        let Some(p) = Self::path(instance_index) else {
            tracing::warn!("state_dir 取得失敗、SessionState::default() を使用");
            return fallback();
        };
        if !p.exists() {
            tracing::debug!("SessionState file 不在、 default を使用: {}", p.display());
            return fallback();
        }
        match std::fs::read_to_string(&p) {
            Ok(s) => match serde_json::from_str::<SessionState>(&s) {
                Ok(mut state) => {
                    state.instance_index = instance_index;
                    // ⚠️ 旧形の address は正規化しない（client に address の形式を知るコードを作らないため）。
                    // 一致しなければ選択なしで起動し、user が選び直せば新形が入る。黙って外れないよう 1 行 log を残す。
                    if let Some(addr) = &state.active_lane_address
                        && (!addr.contains("/lane/")
                            || vp_paths::LEGACY_ROOT_LANE_NAMES
                                .iter()
                                .any(|old| addr.ends_with(&format!("/lane/{old}"))))
                    {
                        tracing::info!(
                            "active lane が旧世代の address ({addr}) — daemon の発行形と一致しないため選択なしで起動します（lane を選び直せば新形で保存されます）"
                        );
                    }
                    tracing::info!(
                        "SessionState 読込 [instance={}]: {} ({} repos, active_lane={:?}, open={})",
                        instance_index,
                        p.display(),
                        state.repos.len(),
                        state.active_lane_address,
                        state.open
                    );
                    state
                }
                Err(e) => {
                    // 読めたが JSON でない file は、起動直後の save が default で上書きする前に退避する。
                    let backup = Self::corrupt_backup_path(&p);
                    match std::fs::rename(&p, &backup) {
                        Ok(()) => tracing::warn!(
                            "SessionState JSON パース失敗 ({}): {} - {} に退避して default 使用",
                            p.display(),
                            e,
                            backup.display()
                        ),
                        Err(re) => tracing::warn!(
                            "SessionState JSON パース失敗 ({}): {} - 退避も失敗 ({}) のため default で上書きします",
                            p.display(),
                            e,
                            re
                        ),
                    }
                    fallback()
                }
            },
            Err(e) => {
                tracing::warn!(
                    "SessionState 読込失敗 ({}): {} - default 使用",
                    p.display(),
                    e
                );
                fallback()
            }
        }
    }

    fn corrupt_backup_path(p: &std::path::Path) -> PathBuf {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("session.json");
        p.with_file_name(format!("{name}.corrupt-{ts}"))
    }

    pub fn save(&self) {
        let Some(p) = Self::path(self.instance_index) else {
            tracing::warn!("state_dir 取得失敗、SessionState save skip");
            return;
        };
        if let Err(e) = self.save_inner(&p) {
            tracing::warn!("SessionState save 失敗 ({}): {}", p.display(), e);
        }
    }

    fn save_inner(&self, p: &std::path::Path) -> anyhow::Result<()> {
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let s = serde_json::to_string_pretty(self)?;
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, s)?;
        std::fs::rename(&tmp, p)?;
        tracing::debug!("SessionState 保存: {}", p.display());
        Ok(())
    }

    pub fn instance_index(&self) -> usize {
        self.instance_index
    }

    /// この Window に明示保存されたテーマ id（未設定・未知の値は `None`）。
    #[must_use]
    pub fn theme_id(&self) -> Option<creo_ui_gpui::CreoThemeId> {
        crate::settings::parse_theme_id(self.theme.as_deref())
    }

    /// この Window で使う実効テーマ（Window 個別 → ユーザ既定 → `MintDark`）。
    #[must_use]
    pub fn effective_theme_id(
        &self,
        settings: &crate::settings::Settings,
    ) -> creo_ui_gpui::CreoThemeId {
        self.theme_id()
            .unwrap_or_else(|| settings.default_theme_id())
    }

    pub fn repo_expanded(&self, path: &str) -> Option<bool> {
        self.repos.get(path).map(|p| p.expanded)
    }

    pub fn set_repo_expanded(&mut self, path: impl Into<String>, expanded: bool) {
        self.repos.entry(path.into()).or_default().expanded = expanded;
    }

    pub fn set_window_geometry(&mut self, geom: WindowGeometry) {
        self.window_geometry = Some(geom);
    }

    pub fn shell_layout(&self) -> Option<&ShellLayout> {
        self.shell_layout.as_ref().filter(|l| l.is_valid())
    }

    pub fn set_shell_layout(&mut self, layout: ShellLayout) {
        self.shell_layout = Some(layout.clamped());
    }

    pub fn set_display_mode(&mut self, mode: DisplayMode, monitor: Option<String>) {
        match self.window_geometry.as_mut() {
            Some(g) => {
                g.display_mode = mode;
                if monitor.is_some() {
                    g.monitor = monitor;
                }
            }
            None => {
                self.window_geometry = Some(WindowGeometry {
                    width: GEOMETRY_MIN_WIDTH,
                    height: GEOMETRY_MIN_HEIGHT,
                    x: 0.0,
                    y: 0.0,
                    monitor,
                    display_mode: mode,
                });
            }
        }
    }

    pub fn window_geometry(&self) -> Option<&WindowGeometry> {
        self.window_geometry.as_ref().filter(|g| g.is_valid())
    }

    pub fn set_open(&mut self, open: bool) {
        self.open = open;
    }

    pub fn open_secondary_indices() -> Vec<usize> {
        let dir = vp_paths::vp_state_dir();
        let mut out: Vec<usize> = Vec::new();
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return out;
        };
        for entry in rd.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some(idx) = session_file_index(name) else {
                continue;
            };
            if idx == 0 {
                continue;
            }
            if Self::load(idx).open {
                out.push(idx);
            }
        }
        out.sort_unstable();
        out
    }

    pub fn legacy_midi_navigation_in(dir: &std::path::Path) -> Option<serde_json::Value> {
        let mut found: Vec<(usize, serde_json::Value)> = std::fs::read_dir(dir)
            .ok()?
            .flatten()
            .filter_map(|entry| {
                let idx = session_file_index(entry.file_name().to_str()?)?;
                let text = std::fs::read_to_string(entry.path()).ok()?;
                let value: serde_json::Value = serde_json::from_str(&text).ok()?;
                let pins = value.get("midi_navigation")?.clone();
                pins.is_object().then_some((idx, pins))
            })
            .collect();
        found.sort_by_key(|(idx, _)| *idx);
        found.into_iter().next().map(|(_, pins)| pins)
    }

    /// caller は採番直後に open=true で予約 save する（連打時に次の Cmd+N が同じ index を選ばないため）。
    pub fn next_free_secondary_index() -> usize {
        let occupied: std::collections::HashSet<usize> =
            Self::open_secondary_indices().into_iter().collect();
        Self::next_free_index_from(&occupied)
    }

    fn next_free_index_from(occupied: &std::collections::HashSet<usize>) -> usize {
        let mut idx = 1usize;
        while occupied.contains(&idx) {
            idx += 1;
        }
        idx
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn note_repo_heat_adds_weight_decays_and_coalesces_console_input() {
        use crate::ui::lanes_layers::{HeatKind, WARMTH_COALESCE_MS, WARMTH_HALF_LIFE_MS};
        let mut s = SessionState::default();
        assert!(!s.note_repo_heat("", HeatKind::Resume, 1));
        assert!(s.note_repo_heat("/a", HeatKind::ChatSubmit, 1_000));
        assert!((s.repo_warmth["/a"].warmth_at(1_000) - 1.0).abs() < 1e-9);
        // 半減期後に再加熱: 0.5 + 1.0
        let later = 1_000 + WARMTH_HALF_LIFE_MS;
        assert!(s.note_repo_heat("/a", HeatKind::Resume, later));
        assert!((s.repo_warmth["/a"].warmth_at(later) - 1.5).abs() < 1e-9);
        // コンソール入力は窓の中ではまとめる
        assert!(!s.note_repo_heat("/a", HeatKind::ConsoleInput, later + 10));
        assert!(s.note_repo_heat("/a", HeatKind::ConsoleInput, later + WARMTH_COALESCE_MS));
    }

    #[test]
    fn repo_warmth_round_trips_and_old_files_without_it_still_load() {
        let mut s = SessionState::default();
        s.note_repo_heat("/a", crate::ui::lanes_layers::HeatKind::Resume, 42);
        let json = serde_json::to_string(&s).expect("ser");
        let parsed: SessionState = serde_json::from_str(&json).expect("de");
        assert_eq!(parsed.repo_warmth, s.repo_warmth);
        let old: SessionState = serde_json::from_str(r#"{"open":true}"#).expect("old");
        assert!(old.repo_warmth.is_empty());
        // 空なら書き出さない
        assert!(
            !serde_json::to_string(&SessionState::default())
                .expect("ser")
                .contains("repo_warmth")
        );
    }

    #[test]
    fn default_is_empty_and_open() {
        let s = SessionState::default();
        assert!(s.repos.is_empty());
        assert!(s.active_lane_address.is_none());
        assert!(s.currents_order.is_none());
        assert!(s.window_geometry.is_none());
        assert!(s.open);
        assert_eq!(s.instance_index(), 0);
    }

    #[test]
    fn round_trip_json() {
        let mut s = SessionState::default();
        s.set_repo_expanded("/path/to/proj", true);
        s.active_lane_address = Some("proj/root".into());
        s.currents_order = Some(vec!["/proj-a".into(), "/proj-b".into()]);
        let json = serde_json::to_string(&s).unwrap();
        let parsed: SessionState = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.repo_expanded("/path/to/proj"), Some(true));
        assert_eq!(parsed.active_lane_address.as_deref(), Some("proj/root"));
        assert_eq!(
            parsed.currents_order.as_deref(),
            Some(&["/proj-a".to_string(), "/proj-b".to_string()][..])
        );
    }

    #[test]
    fn deserialize_empty_object_is_default() {
        let parsed: SessionState = serde_json::from_str("{}").unwrap();
        assert!(parsed.repos.is_empty());
        assert!(parsed.active_lane_address.is_none());
        assert!(parsed.open);
    }

    #[test]
    fn deserialize_partial_only_active_lane() {
        let json = r#"{"active_lane_address":"foo/root"}"#;
        let parsed: SessionState = serde_json::from_str(json).unwrap();
        assert!(parsed.repos.is_empty());
        assert_eq!(parsed.active_lane_address.as_deref(), Some("foo/root"));
    }

    #[test]
    fn set_repo_expanded_creates_entry() {
        let mut s = SessionState::default();
        s.set_repo_expanded("/x", true);
        assert_eq!(s.repo_expanded("/x"), Some(true));
        s.set_repo_expanded("/x", false);
        assert_eq!(s.repo_expanded("/x"), Some(false));
    }

    #[test]
    fn repo_expanded_unknown_returns_none() {
        let s = SessionState::default();
        assert_eq!(s.repo_expanded("/missing"), None);
    }

    #[test]
    fn file_name_is_per_instance() {
        assert_eq!(session_file_name(0), "session.json");
        assert_eq!(session_file_name(1), "session.1.json");
        assert_eq!(session_file_name(3), "session.3.json");
    }

    #[test]
    fn open_flag_round_trips_and_close_persists() {
        let mut s = SessionState::default();
        s.set_open(false);
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("\"open\":false"));
        let parsed: SessionState = serde_json::from_str(&json).unwrap();
        assert!(!parsed.open);
    }

    #[test]
    fn legacy_retired_fields_are_ignored_on_load() {
        let json = r##"{
            "midi_navigation": {"slots": [{"address": "vp/lane/lead"}], "colors": ["#abcdef"]},
            "window_geometries": [
                {"width": 1200.0, "height": 800.0, "x": 0.0, "y": 0.0},
                {"width": 1400.0, "height": 900.0, "x": 100.0, "y": 50.0}
            ],
            "window_geometry": {"width": 1300.0, "height": 850.0, "x": 10.0, "y": 20.0},
            "shell_layout": {"sidebar_width": 300.0, "right_sidebar_width": 420.0,
                "sidebar_form": "slim", "right_sidebar_open": true, "right_sidebar_pct": 30.0},
            "active_lane_address": "vp/lane/lead"
        }"##;
        let parsed: SessionState = serde_json::from_str(json).expect("旧 field 入りでも読める");
        assert_eq!(parsed.window_geometry().map(|g| g.width), Some(1300.0));
        let l = parsed
            .shell_layout()
            .expect("旧 px 幅があっても shell layout は valid");
        assert_eq!(l.sidebar_width, 300.0);
        assert_eq!(l.right_sidebar_pct, Some(30.0));
        assert_eq!(parsed.active_lane_address.as_deref(), Some("vp/lane/lead"));
        let out = serde_json::to_string(&parsed).unwrap();
        for retired in ["midi_navigation", "window_geometries"] {
            assert!(!out.contains(retired), "{retired} が保存に残った: {out}");
        }
    }

    #[test]
    fn saved_shell_layout_keeps_legacy_right_width_for_downgrade() {
        let mut s = SessionState::default();
        s.set_shell_layout(ShellLayout {
            sidebar_width: 300.0,
            sidebar_form: SidebarForm::Full,
            right_sidebar_open: true,
            right_sidebar_pct: Some(30.0),
            rrail_drawer_width: Some(440.0),
        });
        let v = serde_json::to_value(&s).unwrap();
        let px = v["shell_layout"]["right_sidebar_width"]
            .as_f64()
            .expect("旧版の必須 key が書き出されていない");
        assert!(
            (240.0..=900.0).contains(&px),
            "旧版の is_valid を外れる: {px}"
        );
        let back: SessionState = serde_json::from_value(v).unwrap();
        assert_eq!(back.shell_layout().unwrap().right_sidebar_pct, Some(30.0));
        assert_eq!(back.shell_layout().unwrap().rrail_drawer_width, Some(440.0));
    }

    #[test]
    fn legacy_retired_fields_do_not_trigger_corrupt_backup() {
        let _env = crate::test_env::state_dir();
        let path = SessionState::path(0).expect("path");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"midi_navigation":null,"window_geometries":[],"active_lane_address":"vp/lane/x",
                "shell_layout":{"sidebar_width":300.0,"right_sidebar_width":420.0}}"#,
        )
        .unwrap();
        let state = SessionState::load(0);
        assert_eq!(state.active_lane_address.as_deref(), Some("vp/lane/x"));
        assert!(path.exists(), "file が退避されていない");
    }

    #[test]
    fn shell_layout_is_clamped_on_set() {
        let mut s = SessionState::default();
        s.set_shell_layout(ShellLayout {
            sidebar_width: 0.0,
            sidebar_form: SidebarForm::Slim,
            right_sidebar_open: true,
            right_sidebar_pct: Some(99.0),
            rrail_drawer_width: Some(999.0),
        });
        let l = s.shell_layout().expect("clamp 後は valid");
        assert_eq!(l.right_sidebar_pct, Some(RIGHT_SIDEBAR_MAX_PCT));
        assert_eq!(l.rrail_drawer_width, Some(RRAIL_DRAWER_MAX_WIDTH));
        assert_eq!(l.sidebar_width, SIDEBAR_MIN_WIDTH);
        assert_eq!(l.sidebar_form, SidebarForm::Slim);
        assert!(l.right_sidebar_open);
    }

    #[test]
    fn shell_layout_survives_non_finite() {
        let mut s = SessionState::default();
        s.set_shell_layout(ShellLayout {
            sidebar_width: f64::NAN,
            sidebar_form: SidebarForm::Full,
            right_sidebar_open: false,
            right_sidebar_pct: Some(f64::NAN),
            rrail_drawer_width: Some(f64::NAN),
        });
        let l = s.shell_layout().expect("NaN でも既定へ倒して valid に");
        assert_eq!(
            l.right_sidebar_pct, None,
            "壊れた比率は未 drag（既定 25%）に戻す"
        );
        assert_eq!(l.rrail_drawer_width, None);
    }

    #[test]
    fn shell_layout_keeps_full_width_while_slim() {
        let mut s = SessionState::default();
        s.set_shell_layout(ShellLayout {
            sidebar_width: 320.0,
            sidebar_form: SidebarForm::Slim,
            right_sidebar_open: false,
            right_sidebar_pct: None,
            rrail_drawer_width: None,
        });
        let l = s.shell_layout().expect("valid");
        assert_eq!(l.sidebar_width, 320.0, "slim 中でも full の幅を覚えている");
    }

    #[test]
    fn shell_layout_invalid_is_filtered() {
        let s = SessionState {
            shell_layout: Some(ShellLayout {
                sidebar_width: 5.0,
                sidebar_form: SidebarForm::Full,
                right_sidebar_open: false,
                right_sidebar_pct: None,
                rrail_drawer_width: None,
            }),
            ..SessionState::default()
        };
        assert!(s.shell_layout().is_none());
    }

    #[test]
    fn window_geometry_invalid_is_filtered() {
        let mut s = SessionState::default();
        s.set_window_geometry(WindowGeometry {
            width: 10.0,
            height: 10.0,
            x: 0.0,
            y: 0.0,
            monitor: None,
            display_mode: DisplayMode::Windowed,
        });
        assert!(s.window_geometry().is_none());
    }

    #[test]
    fn display_mode_defaults_to_windowed_on_legacy_file() {
        let json = r#"{"window_geometry":{"width":1200.0,"height":800.0,"x":0.0,"y":0.0}}"#;
        let parsed: SessionState = serde_json::from_str(json).unwrap();
        let g = parsed.window_geometry().expect("valid geometry");
        assert_eq!(g.display_mode, DisplayMode::Windowed);
    }

    #[test]
    fn display_mode_round_trips() {
        let mut s = SessionState::default();
        s.set_window_geometry(WindowGeometry {
            width: 1200.0,
            height: 800.0,
            x: 10.0,
            y: 20.0,
            monitor: Some("Built-in".into()),
            display_mode: DisplayMode::Fullscreen,
        });
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("\"display_mode\":\"fullscreen\""));
        let parsed: SessionState = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed.window_geometry().unwrap().display_mode,
            DisplayMode::Fullscreen
        );
    }

    #[test]
    fn set_display_mode_preserves_windowed_bounds() {
        let mut s = SessionState::default();
        s.set_window_geometry(WindowGeometry {
            width: 1200.0,
            height: 800.0,
            x: 10.0,
            y: 20.0,
            monitor: Some("Built-in".into()),
            display_mode: DisplayMode::Windowed,
        });
        s.set_display_mode(DisplayMode::Fullscreen, Some("DELL".into()));
        let g = s.window_geometry().expect("bounds 保持");
        assert_eq!(g.width, 1200.0);
        assert_eq!(g.height, 800.0);
        assert_eq!(g.x, 10.0);
        assert_eq!(g.display_mode, DisplayMode::Fullscreen);
        assert_eq!(g.monitor.as_deref(), Some("DELL"));
    }

    #[test]
    fn set_display_mode_without_prior_geometry_creates_box() {
        let mut s = SessionState::default();
        s.set_display_mode(DisplayMode::Fullscreen, None);
        let g = s.window_geometry().expect("MIN 箱が作られる");
        assert_eq!(g.display_mode, DisplayMode::Fullscreen);
        assert_eq!(g.width, GEOMETRY_MIN_WIDTH);
    }

    #[test]
    fn next_free_index_from_picks_smallest_gap() {
        use std::collections::HashSet;
        assert_eq!(SessionState::next_free_index_from(&HashSet::new()), 1);
        assert_eq!(SessionState::next_free_index_from(&HashSet::from([1])), 2);
        assert_eq!(
            SessionState::next_free_index_from(&HashSet::from([1, 2])),
            3
        );
        assert_eq!(SessionState::next_free_index_from(&HashSet::from([2])), 1);
        assert_eq!(
            SessionState::next_free_index_from(&HashSet::from([1, 3])),
            2
        );
    }

    #[test]
    fn corrupt_file_is_backed_up_before_fallback() {
        let _env = crate::test_env::state_dir();
        let p = SessionState::path(0).expect("state dir");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "{ this is not json").unwrap();

        let s = SessionState::load(0);
        assert!(
            s.active_lane_address.is_none() && s.open,
            "default で起動する"
        );
        assert!(!p.exists(), "壊れた file は元の path から退避される");
        let dir = p.parent().unwrap();
        let backups: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("session.json.corrupt-"))
            .collect();
        assert_eq!(backups.len(), 1, "退避 file が 1 つ: {backups:?}");
        assert_eq!(
            std::fs::read_to_string(dir.join(&backups[0])).unwrap(),
            "{ this is not json",
            "中身はそのまま（手で直せる）"
        );
        let mut s = s;
        s.set_open(true);
        s.save();
        assert!(p.exists());
        assert_eq!(
            std::fs::read_to_string(dir.join(&backups[0])).unwrap(),
            "{ this is not json"
        );
    }

    #[test]
    fn valid_or_missing_file_is_not_backed_up() {
        let _env = crate::test_env::state_dir();
        let p = SessionState::path(0).expect("state dir");
        let dir = p.parent().unwrap();
        let count = |dir: &std::path::Path| {
            std::fs::read_dir(dir)
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
                        .count()
                })
                .unwrap_or(0)
        };
        let _ = SessionState::load(0);
        assert_eq!(count(dir), 0);
        SessionState {
            active_lane_address: Some("vp/lane/root".into()),
            ..SessionState::default()
        }
        .save();
        let loaded = SessionState::load(0);
        assert_eq!(loaded.active_lane_address.as_deref(), Some("vp/lane/root"));
        assert_eq!(count(dir), 0);
    }
}

#[cfg(test)]
mod pane_stow_tests {
    use super::*;
    #[test]
    fn pane_stow_round_trip_and_old_file() {
        let value = serde_json::json!({"pane_stow": {"repo/root": {
            "version": 1, "layout": {"structure": {"columns": [{"panes": ["chat-session-1"]}]},
            "attention": {"chat-session-1": 0}}, "shares": {"chat-session-1": 0.7}
        }}});
        let state: SessionState = serde_json::from_value(value.clone()).unwrap();
        let saved = serde_json::to_value(state).unwrap();
        assert_eq!(saved["pane_stow"], value["pane_stow"]);
        let old: SessionState = serde_json::from_str("{}").unwrap();
        assert!(serde_json::to_value(old).unwrap()["pane_stow"].is_null());
    }
}

#[cfg(test)]
mod lane_pane_layout_tests {
    use super::*;
    use creo_ui_gpui::PaneLayout;

    #[test]
    fn lane_pane_layouts_round_trip_per_lane() {
        let mut state = SessionState::default();
        let mut split = PaneLayout::from_notation_equal("s1 | s2/s3").unwrap();
        split.attention.insert("s3".into(), 0.0);
        state
            .lane_pane_layouts
            .insert("vp/lane/gpui".into(), split.clone());
        state
            .lane_pane_layouts
            .insert("vp/lane/lead".into(), PaneLayout::from_single("s1"));

        let json = serde_json::to_string(&state).unwrap();
        let back: SessionState = serde_json::from_str(&json).unwrap();
        assert_eq!(back.lane_pane_layouts.len(), 2);
        assert_eq!(back.lane_pane_layouts["vp/lane/gpui"], split);
        assert_eq!(
            back.lane_pane_layouts["vp/lane/lead"],
            PaneLayout::from_single("s1")
        );
    }

    #[test]
    fn lane_pane_layouts_absent_on_old_file_and_omitted_when_empty() {
        let old: SessionState = serde_json::from_str(r#"{"active_lane_address":"a"}"#).unwrap();
        assert!(old.lane_pane_layouts.is_empty());
        let saved = serde_json::to_value(&old).unwrap();
        assert!(saved.get("lane_pane_layouts").is_none());
    }

    #[test]
    fn session_state_ignores_keys_it_does_not_know() {
        // 旧版がこの key を知らずに読むのと同じ性質を、実物の SessionState で確かめる:
        // 知らない key（ここでは将来の key）があっても file ごと捨てない（deny_unknown_fields を付けていない）
        let json = r#"{"lane_pane_layouts":{"vp/lane/gpui":{"structure":{"columns":[{"panes":["s1"]}]},"attention":{"s1":1.0}}},"future_key":{"x":1}}"#;
        let state: SessionState = serde_json::from_str(json).unwrap();
        assert_eq!(
            state.lane_pane_layouts["vp/lane/gpui"],
            PaneLayout::from_single("s1")
        );
    }

    // Memory: mem_1Ci5DPcraNqsGro5LcckCt
    #[test]
    fn window_theme_resolves_override_before_user_default_and_omits_when_none() {
        use crate::settings::Settings;
        use creo_ui_gpui::CreoThemeId;

        let default_json = serde_json::to_value(SessionState::default()).unwrap();
        assert!(default_json.get("theme").is_none());

        let settings = Settings {
            theme: Some("oldschool-dark".into()),
            ..Default::default()
        };
        let mut win = SessionState::default();
        assert_eq!(win.theme_id(), None);
        assert_eq!(
            win.effective_theme_id(&settings),
            CreoThemeId::OldschoolDark
        );

        win.theme = Some("contrast-light".into());
        assert_eq!(win.theme_id(), Some(CreoThemeId::ContrastLight));
        assert_eq!(
            win.effective_theme_id(&settings),
            CreoThemeId::ContrastLight
        );

        let round_trip: SessionState =
            serde_json::from_str(&serde_json::to_string(&win).unwrap()).unwrap();
        assert_eq!(round_trip.theme_id(), Some(CreoThemeId::ContrastLight));

        // 手編集などで未知の値が入っていても JSON 破損扱いせずユーザ既定にフォールバックする
        let unknown: SessionState = serde_json::from_str(r#"{"theme":"unknown-theme"}"#).unwrap();
        assert_eq!(unknown.theme_id(), None);
        assert_eq!(
            unknown.effective_theme_id(&settings),
            CreoThemeId::OldschoolDark
        );
    }
}
