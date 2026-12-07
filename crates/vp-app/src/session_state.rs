//! vp-app の session 状態永続化 ─ 起動を跨いで復元する UI state。
//!
//! `Settings` (vp-app.toml、 ユーザー preference) と分離。 こちらは
//! 「直前の作業文脈」 を残したい ephemeral state ─ どの repo が開いていたか、
//! どの Lane が active だったか等。 file 形式は JSON (将来 field 追加に強い)。
//!
//! ## 責務の切り分け (重要)
//!
//! - **Process state** (SSOT): daemon が保持 ─ running/dead/port、 repo 起動状態
//! - **UI state** (per-instance preference): この file ─ expanded / active selection / 表示順
//! - **User preference**: `Settings` (vp-app.toml) ─ developer_mode、 default_repo_root
//!
//! daemon に UI state を載せると secondary vp-app instance (`VP_APP_INSTANCE != 0`) が
//! 同 server に向かう時に「私はこの Lane を見る」 「私はあの Lane」 が両立できなくなる。
//! UI state は client ごとに独立であるべき ─ なのでここに置く。
//!
//! ## per-instance file 分離 (= multi-window state の SSOT 化)
//!
//! 各 vp-app instance は **自分専用の session file** を持つ。 共有 1 file 時代の
//! 「2 process が同 file を全体書き戻し → 互いの slot を clobber」 race を根治する。
//!
//! - instance 0 (primary): `~/.local/state/vp/session.json` (= 旧 file、 そのまま primary 用)
//! - instance N (N≥1、 Cmd+N で spawn された secondary): `~/.local/state/vp/session.<N>.json`
//!
//! 「どの window を起動時に開くか」 は **各 instance file の `open` flag** で表す。 primary は
//! 起動時に `session.<N>.json` (N≥1) を走査し、 `open==true` の instance を auto-spawn する。
//! clean close (`CloseRequested`) で `open=false`、 強制 kill (CloseRequested なし) では
//! `open=true` のまま残る ─ つまり「明示的に閉じた window は復活しない / kill された window は
//! 復元される」 という直感的な挙動になる。
//!
//! XDG: session 状態は runtime state なので XDG state zone (`$XDG_STATE_HOME` 優先、
//! default `~/.local/state/vp/`) 配下。

use std::collections::HashMap;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// instance 0 (primary) の session file 名。 secondary は `session.<N>.json`。
const SESSION_FILE_PRIMARY: &str = "session.json";

/// instance index → file 名。 0 = `session.json`、 N≥1 = `session.<N>.json`。
fn session_file_name(instance_index: usize) -> String {
    if instance_index == 0 {
        SESSION_FILE_PRIMARY.to_string()
    } else {
        format!("session.{instance_index}.json")
    }
}

/// session file 名 → instance index（`session.json` = 0 / `session.<N>.json` = N）。
/// `session.json.tmp`（atomic write 中間）や `.corrupt-*` は None。[`session_file_name`] の逆。
fn session_file_index(name: &str) -> Option<usize> {
    if name == SESSION_FILE_PRIMARY {
        return Some(0);
    }
    name.strip_prefix("session.")?
        .strip_suffix(".json")?
        .parse()
        .ok()
}

/// `open` field の serde default。 既存 file (= flag 不在) は「開いていた」 扱いにする
/// (= load できた file は閉じられていない限り開く対象)。
fn default_open() -> bool {
    true
}

/// Per-repo UI state ─ repo path がキー。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepoUiState {
    /// sidebar accordion 開閉状態
    #[serde(default)]
    pub expanded: bool,
    // 将来 field 候補: per-repo の Sub form expanded、 lane custom order 等
}

/// 保存 geometry が valid 判定の閾値 (LogicalPixel)。 これ未満は無視して default に
/// fallback する (= 破損 / race / 異常 close 由来の極小値ガード)。
/// `app.rs` 側の `MIN_WINDOW_WIDTH` / `MIN_WINDOW_HEIGHT` と整合させる (= 720x480)。
pub const GEOMETRY_MIN_WIDTH: f64 = 720.0;
pub const GEOMETRY_MIN_HEIGHT: f64 = 480.0;

/// L sidebar の幅の許容範囲 (LogicalPixel)。破損 file や暴走 drag で
/// 「幅 0 で二度と掴めない」「画面全部が sidebar」を構造的に防ぐ。
/// L は **peek の幅**（doc 87 slice 1 — 左 edge = rail 列 48px + peek。列の幅は含まない）。
pub const SIDEBAR_MIN_WIDTH: f64 = 180.0;
pub const SIDEBAR_MAX_WIDTH: f64 = 640.0;
/// R sidebar の幅（shell 幅に対する %）の許容範囲（doc 82）。既定 25% は webview 側の値
/// （保存が無ければ Rust は撃たない = 既定を二重に書かない）。下限 px（320）は CSS の
/// `min-width` が持つので、ここは比率の端だけを守る。
pub const RIGHT_SIDEBAR_MIN_PCT: f64 = 15.0;
pub const RIGHT_SIDEBAR_MAX_PCT: f64 = 60.0;

/// L sidebar の形 (doc 56 / sidebar view modes → doc 87 slice 1)。`full` = rail 列 + peek、
/// `slim` = rail 列だけ (peek を畳む)。
///
/// ⚠️ **slim の幅 (rail 列 48px) は [`ShellLayout::sidebar_width`] に含めない**。含めると
/// 「slim のまま終了 → 次回 full に戻したら peek が下限（180px）に潰れる」になる
/// （48 は SIDEBAR_MIN_WIDTH で clamp される）。drag が決めるのは **peek の幅**だけで、
/// slim の幅は webview 側 (creo-ui の CURail が peek を畳み、rail 列だけが残る) が決める。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarForm {
    /// 一覧を出すフル形 (既定)
    #[default]
    Full,
    /// rail 列だけ (peek を畳む)
    Slim,
}

/// shell (L sidebar | main | R sidebar) の形。**この instance の window の形**なので
/// [`WindowGeometry`] の隣に置く (= session.json、instance ごと)。
///
/// 「window をどう開いていたか」を丸ごと再現するため、幅だけでなく **形 (full/slim) と
/// R の開閉**も持つ。旧実装は毎回 full × R 閉で始まっていた。
///
/// ⚠️ 旧 field `right_sidebar_width`（R の幅の px、doc 82 以前の正）を持つ file も読める —
/// 未知 key として無視する（`deny_unknown_fields` 禁止）。R の幅の正は `right_sidebar_pct`。
///
/// ⚠️ 保存時だけは `right_sidebar_width` を固定値で**書き出す**（[`ShellLayoutOnDisk`]）。v0.97.0 以前は
/// この key が必須で、無い file を読むと session.json 全体を `.corrupt-*` に退避して既定で起動する —
/// dogfood の「`app:swap` → `brew reinstall`」で公式版へ戻すたびに window / lane の状態が消える。
/// 読む側はどこも使わない。旧版が出回らなくなったら写しごと消す。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(into = "ShellLayoutOnDisk")]
pub struct ShellLayout {
    /// L の **peek の**幅 (LogicalPixel、doc 87 slice 1)。rail 列 (48px) と slim は webview 側の固定値なので含めない。
    pub sidebar_width: f64,
    /// L sidebar の形 (full / slim)。
    #[serde(default)]
    pub sidebar_form: SidebarForm,
    /// R sidebar を開いていたか。
    #[serde(default)]
    pub right_sidebar_open: bool,
    /// R sidebar の幅（shell 幅に対する %、doc 82）。`None` = 未 drag（webview の既定 25%）。
    /// 閉じていても最後の幅を覚えておく（開くたびに既定幅へ戻らない）。
    #[serde(default)]
    pub right_sidebar_pct: Option<f64>,
}

/// [`ShellLayout`] の保存形 = 本体 + 旧版向けの `right_sidebar_width`（書き出し専用の写し）。
#[derive(Serialize)]
struct ShellLayoutOnDisk {
    sidebar_width: f64,
    /// v0.97.0 以前の必須 key。旧版の `is_valid`（240〜900）を通る値なら何でもよい — 旧版の webview も
    /// R の幅には `right_sidebar_pct` を使い、この px は読まない。
    right_sidebar_width: f64,
    sidebar_form: SidebarForm,
    right_sidebar_open: bool,
    right_sidebar_pct: Option<f64>,
}

/// 旧版向けに書き出す `right_sidebar_width`（旧既定の 420px）。
const LEGACY_RIGHT_SIDEBAR_WIDTH: f64 = 420.0;

impl From<ShellLayout> for ShellLayoutOnDisk {
    fn from(l: ShellLayout) -> Self {
        Self {
            sidebar_width: l.sidebar_width,
            right_sidebar_width: LEGACY_RIGHT_SIDEBAR_WIDTH,
            sidebar_form: l.sidebar_form,
            right_sidebar_open: l.right_sidebar_open,
            right_sidebar_pct: l.right_sidebar_pct,
        }
    }
}

impl ShellLayout {
    /// 保存値が valid か (= 破損ガード)。invalid なら caller が `None` 扱いにして既定へ倒す。
    /// [`WindowGeometry::is_valid`] と同じ規律 — **読めない値で画面を壊さない**。
    pub fn is_valid(&self) -> bool {
        self.sidebar_width.is_finite()
            && (SIDEBAR_MIN_WIDTH..=SIDEBAR_MAX_WIDTH).contains(&self.sidebar_width)
            && self
                .right_sidebar_pct
                .is_none_or(|p| (RIGHT_SIDEBAR_MIN_PCT..=RIGHT_SIDEBAR_MAX_PCT).contains(&p))
    }

    /// 範囲外を端に丸める。webview から届いた値は **信用せず必ず通す**
    /// (drag の暴走や版ズレで極端な値が来ても、次回起動で掴めなくならないように)。
    pub fn clamped(mut self) -> Self {
        if !self.sidebar_width.is_finite() {
            self.sidebar_width = SIDEBAR_MIN_WIDTH;
        }
        self.sidebar_width = self
            .sidebar_width
            .clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH);
        // 比率は「壊れていたら未 drag に戻す」— 端へ丸めると NaN が 15% の極細を生む
        self.right_sidebar_pct = self
            .right_sidebar_pct
            .filter(|p| p.is_finite())
            .map(|p| p.clamp(RIGHT_SIDEBAR_MIN_PCT, RIGHT_SIDEBAR_MAX_PCT));
        self
    }
}

/// Window の表示モード (= 通常ウィンドウ / 全画面)。 起動を跨いで復元する対象 (doc 30 §6.1)。
/// serde default = `Windowed` ── 旧 session file (`display_mode` 不在) は通常ウィンドウ扱い。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayMode {
    /// 通常ウィンドウ。 位置・サイズ = `WindowGeometry` の x/y/width/height。
    #[default]
    Windowed,
    /// 全画面 (macOS の Space 分離 fullscreen = tao `Fullscreen::Borderless`)。
    /// 復元は windowed 座標を base に build 後 `set_fullscreen` する (元の窓サイズを保つ)。
    Fullscreen,
}

/// 起動時に main window の位置 / サイズ / monitor / 表示モードを復元するための snapshot。
///
/// 単位は **LogicalPixel** (= scale_factor 込みの DPI 補正後座標)。 保存時に
/// `outer_position().to_logical(scale_factor)` で取得し、 復元時に `with_position`
/// + `with_inner_size` に渡す。 raw physical pixel だと HiDPI 切替で破綻する。
///
/// `monitor` は tao の `MonitorHandle::name()` (= OS が提供する display 名、 macOS なら
/// e.g. "Built-in Retina Display" / "DELL U3415W")。 multi-screen 切断 → 再接続で
/// 保存 monitor が消失した場合は、 primary monitor 内に clamp して復元する。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowGeometry {
    /// Window inner size width (LogicalPixel)
    pub width: f64,
    /// Window inner size height (LogicalPixel)
    pub height: f64,
    /// Window outer position x (LogicalPixel、 OS screen 全体での top-left 座標)
    pub x: f64,
    /// Window outer position y (LogicalPixel)
    pub y: f64,
    /// 保存時 window が居た monitor の name (= tao `MonitorHandle::name()` の戻り値)。
    /// 復元時に同名 monitor が available なら geometry を尊重、 消失していれば
    /// primary monitor 内に clamp する。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor: Option<String>,
    /// 保存時の表示モード (通常 / 全画面)。 `#[serde(default)]` で旧 file は `Windowed`。
    /// 全画面時は x/y/width/height に **直前の windowed 値**を保持し (fullscreen frame で
    /// 上書きしない)、 復元時に windowed 座標 → build → `set_fullscreen` の順で戻す。
    #[serde(default)]
    pub display_mode: DisplayMode,
}

impl WindowGeometry {
    /// 保存 geometry が valid か (= 破損 / 異常極小値ガード)。
    /// 起動時 clamp と被るため、 invalid なら caller 側で None 扱いに fallback。
    pub fn is_valid(&self) -> bool {
        self.width >= GEOMETRY_MIN_WIDTH
            && self.height >= GEOMETRY_MIN_HEIGHT
            && self.width.is_finite()
            && self.height.is_finite()
            && self.x.is_finite()
            && self.y.is_finite()
    }
}

/// vp-app **1 instance** の session UI state。
///
/// 起動時に `load(instance_index)` で自分の file を復元、 IPC mutation 時に `save()` で
/// 自分の file に書き戻す。 他 instance の file は触らない (= clobber free)。
///
/// ⚠️ 撤去した旧 field（`window_geometries` = PR #459 の multi-slot 形 / `midi_navigation` = doc 81 で
/// `midi-pins.json` へ移った window 別ピン）を持つ file も読める — 未知 key として無視する
/// （`deny_unknown_fields` 禁止）。旧ピンの移行は [`Self::legacy_midi_navigation_in`] が raw JSON から拾う。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionState {
    /// repo path → UI state (sidebar accordion 等)
    #[serde(default)]
    pub repos: HashMap<String, RepoUiState>,
    /// 直前 active Lane の address (Display 形 `"<repo>/root"` / `"<repo>/sub/<name>"`)。
    /// 起動後の最初の LanesLoaded で実在 lane と照合して復元される (mismatch なら無視)。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_lane_address: Option<String>,
    /// Currents セクションの repo 表示順 (path の order)。
    /// `None` なら daemon の registration 順。 sidebar の DnD で書き込まれる。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currents_order: Option<Vec<String>>,
    /// **この instance** の window 位置 / サイズ / monitor。
    /// `CloseRequested` / resize / move で自分の file に save、 起動時に復元。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_geometry: Option<WindowGeometry>,
    /// shell (L sidebar | main | R sidebar) の形。**この instance** の window の形なので
    /// `window_geometry` の隣。drag / form 切替 / R 開閉のたびに save、起動時に復元。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_layout: Option<ShellLayout>,
    /// lane address → 版付き pane 配置と復元用 share。WebView 側で内容を検証する。
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub pane_stow: HashMap<String, serde_json::Value>,
    /// この instance window が「開いている / 開くべき」 か。 primary が起動時に
    /// `open==true` の secondary file を auto-spawn する signal。 clean close で false。
    #[serde(default = "default_open")]
    pub open: bool,

    /// 自 instance index (= 0 primary / N≥1 secondary)。 file path 決定に使う。
    /// file 名で表現されるので **永続化しない** (`skip`)。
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
            open: true,
            instance_index: 0,
        }
    }
}

impl SessionState {
    /// 指定 instance の永続 file の絶対 path。
    pub fn path(instance_index: usize) -> Option<PathBuf> {
        Some(vp_paths::vp_state_dir().join(session_file_name(instance_index)))
    }

    /// 指定 instance の session file を読み込む。 不在 / 壊れた JSON は default を返す
    /// (= 起動を阻害しない)。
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
                    // ⚠️ **旧形の address は正規化しない**（mako 2026-08-10）。この値は daemon が
                    // 発行する key と**比較するだけ**で、一致しなければ「選択なし」で起動し、
                    // user が選び直した瞬間に新形が入る = 実害は初回 1 回。
                    // ⚠️ 6-2b b-3 以降、旧形の値は「復元待ち」のまま file に残り続ける（daemon の値で
                    // 自動的に上書きされない）。直るのは user が lane を選び直した時だけ。
                    //
                    // ⚠️ ここで直すと **client 側に「address の形式を知るコード」が再び生まれる**
                    // — 形式を daemon の 1 箇所に閉じるという今回の設計と逆行する
                    // （memory「migration コードは既定でない」）。
                    //
                    // ただし**黙って外れるのは避ける**。理由が見えないと bug に見えるので、
                    // 旧形を検出したら 1 行残す（復旧は lane を選び直すだけ）。
                    // ⚠️ 検出は「形が旧い」に加えて「**予約名が旧世代**」も見る —
                    // `<repo>/lane/root` は形こそ現行だが、daemon が発行する新名
                    // （`<repo>/lane/lead`）とは一致しないので同じく 1 回外れる。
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
                    // 危険 A（doc 60 §8）: 読めたが JSON でない file は、起動直後の `set_open(true)` +
                    // save が default で上書きする前に **退避**する。手で直せる形で残し、default で起動。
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

    /// 壊れた session file の退避先（`session.json.corrupt-<unix 秒>`）。同秒に 2 回壊れても
    /// 後勝ちで済む（復旧の手掛かりが 1 つ残れば足りる）。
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

    /// 自 instance の file に atomic write (`tmp file → rename`)。
    /// 失敗は warn (UI 操作は継続させる、 次回 save で書き直し)。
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
        // tmp → rename で atomic write。 中途半端な書き込みで file が壊れない。
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, s)?;
        std::fs::rename(&tmp, p)?;
        tracing::debug!("SessionState 保存: {}", p.display());
        Ok(())
    }

    /// この state が属する instance index。
    pub fn instance_index(&self) -> usize {
        self.instance_index
    }

    /// repo の expanded 状態を取得 (未保存なら `None`)。
    pub fn repo_expanded(&self, path: &str) -> Option<bool> {
        self.repos.get(path).map(|p| p.expanded)
    }

    /// repo の expanded 状態を更新 (entry 無ければ作成)。
    pub fn set_repo_expanded(&mut self, path: impl Into<String>, expanded: bool) {
        self.repos.entry(path.into()).or_default().expanded = expanded;
    }

    /// この instance の window geometry を更新する。
    pub fn set_window_geometry(&mut self, geom: WindowGeometry) {
        self.window_geometry = Some(geom);
    }

    /// 復元用の shell layout。**壊れた値は `None`** に倒す（`window_geometry` と同じ規律 —
    /// 読めない値で画面を壊すより既定で開く方がまし）。
    pub fn shell_layout(&self) -> Option<&ShellLayout> {
        self.shell_layout.as_ref().filter(|l| l.is_valid())
    }

    /// shell layout を更新する。**必ず clamp を通す** — webview から届く値なので、
    /// drag の暴走や版ズレで極端な値が来ても次回起動で掴めなくならないように。
    pub fn set_shell_layout(&mut self, layout: ShellLayout) {
        self.shell_layout = Some(layout.clamped());
    }

    /// この instance の表示モードのみ更新する (windowed 座標は保持)。
    /// 全画面 save 時に呼ぶ ── `set_window_geometry` は fullscreen frame で windowed 値を
    /// 潰すため、 mode だけ差し替えて元の窓サイズを残す。 `monitor` が Some なら全画面先の
    /// display も更新。 既存 geometry が無ければ (= windowed save 前に即全画面) MIN サイズの
    /// 箱を作って mode を立てる (実際には起動直後の初回 Resized で windowed geometry が先に入る)。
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

    /// この instance の valid geometry を取得 (= 起動時 restore 用)。 invalid なら None。
    pub fn window_geometry(&self) -> Option<&WindowGeometry> {
        self.window_geometry.as_ref().filter(|g| g.is_valid())
    }

    /// この instance window の open flag を更新する (clean close で false にして save)。
    pub fn set_open(&mut self, open: bool) {
        self.open = open;
    }

    /// primary が auto-spawn すべき secondary instance index (≥1) の一覧。
    ///
    /// state dir 内の `session.<N>.json` (N≥1) を走査し、 `open==true` のものを集める。
    /// 走査失敗 / file 不在は空 Vec (= secondary 無し)。 戻りは昇順。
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
            // `session.<N>.json` (N≥1) のみ対象。 `session.json` (= primary) や
            // `session.json.tmp` (= atomic write 中間) は prefix/suffix strip で弾かれる。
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

    /// 旧 window 別 `midi_navigation` から、app 全体のピンへ移す 1 組を選ぶ（doc 81 の移行）。
    ///
    /// slot 0（`session.json`）を優先し、無ければ index の小さい順で最初の非 null。
    /// `open` は問わない（閉じた window の設定も user が作ったピン）。file は raw JSON として読むだけで、
    /// `load()` の副作用（壊れた file の退避）は起こさない。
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

    /// Cmd+N で spawn する次の空き secondary instance index (≥1)。
    ///
    /// `open_secondary_indices()` (= open==true の使用中 index、 file system を読む action)
    /// を occupied 集合とみなし、 純粋計算 `next_free_index_from` で未使用の最小 N (≥1) を導く。
    /// open==false / file 不在の index は「空き」 として再利用される (= file が無限に溜まらない)。
    ///
    /// Cmd+N が `VP_APP_INSTANCE` を採番せず全 secondary が instance 1 (= `session.1.json`)
    /// を共有していた bug の修正に使う。 caller は採番直後に open=true で予約 save して、
    /// 連打時に次の Cmd+N が同 index を選ばないようにする。
    pub fn next_free_secondary_index() -> usize {
        let occupied: std::collections::HashSet<usize> =
            Self::open_secondary_indices().into_iter().collect();
        Self::next_free_index_from(&occupied)
    }

    /// occupied (= 使用中 index) 集合から次の空き index (≥1) を計算する純粋関数。
    /// calculation を file system action (`open_secondary_indices`) から切り離してテスト可能化。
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
    fn default_is_empty_and_open() {
        let s = SessionState::default();
        assert!(s.repos.is_empty());
        assert!(s.active_lane_address.is_none());
        assert!(s.currents_order.is_none());
        assert!(s.window_geometry.is_none());
        // load できた / new instance は「開いている」 が default。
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
        // forward-compat: 空 object でも crash しない (新 field 追加時の back-compat 兼)。
        // `open` は default_open() で true に埋まる。
        let parsed: SessionState = serde_json::from_str("{}").unwrap();
        assert!(parsed.repos.is_empty());
        assert!(parsed.active_lane_address.is_none());
        assert!(parsed.open);
    }

    #[test]
    fn deserialize_partial_only_active_lane() {
        // expanded などの一部 field 欠落でも default で埋まる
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
        // clean close = open:false が serialize / deserialize される。
        let mut s = SessionState::default();
        s.set_open(false);
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("\"open\":false"));
        let parsed: SessionState = serde_json::from_str(&json).unwrap();
        assert!(!parsed.open);
    }

    /// ⚠️ 既存ユーザーの file に撤去済みの旧 field（`window_geometries` / `midi_navigation` /
    /// `shell_layout.right_sidebar_width`）が残っていても、読み込みがエラーにならないこと。
    /// ここが落ちると `load()` が file を `.corrupt-*` に退避し、window / lane / 幅が全部既定に戻る。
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
        // 書き戻しには撤去した field が出ない
        let out = serde_json::to_string(&parsed).unwrap();
        for retired in ["midi_navigation", "window_geometries"] {
            assert!(!out.contains(retired), "{retired} が保存に残った: {out}");
        }
    }

    /// ⚠️ ダウングレード互換: 保存する shell layout には v0.97.0 以前が必須とする `right_sidebar_width`
    /// が載ること（無いと旧版が session.json 全体を `.corrupt-*` に退避する）。値は旧版の is_valid
    /// （240〜900）を通ること。新版の読み込みには影響しない。
    #[test]
    fn saved_shell_layout_keeps_legacy_right_width_for_downgrade() {
        let mut s = SessionState::default();
        s.set_shell_layout(ShellLayout {
            sidebar_width: 300.0,
            sidebar_form: SidebarForm::Full,
            right_sidebar_open: true,
            right_sidebar_pct: Some(30.0),
        });
        let v = serde_json::to_value(&s).unwrap();
        let px = v["shell_layout"]["right_sidebar_width"]
            .as_f64()
            .expect("旧版の必須 key が書き出されていない");
        assert!(
            (240.0..=900.0).contains(&px),
            "旧版の is_valid を外れる: {px}"
        );
        // 往復しても本体の値は保たれる
        let back: SessionState = serde_json::from_value(v).unwrap();
        assert_eq!(back.shell_layout().unwrap().right_sidebar_pct, Some(30.0));
    }

    /// `load()`（file 経由）でも同じ — `.corrupt-*` に退避されずに読めること。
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

    /// ⚠️ **drag の暴走や壊れた file で「掴めない幅」を作らない**。
    /// webview から届く値なので、setter は必ず clamp を通す。
    #[test]
    fn shell_layout_is_clamped_on_set() {
        let mut s = SessionState::default();
        s.set_shell_layout(ShellLayout {
            sidebar_width: 0.0, // 潰した
            sidebar_form: SidebarForm::Slim,
            right_sidebar_open: true,
            right_sidebar_pct: Some(99.0),
        });
        let l = s.shell_layout().expect("clamp 後は valid");
        assert_eq!(l.right_sidebar_pct, Some(RIGHT_SIDEBAR_MAX_PCT));
        assert_eq!(l.sidebar_width, SIDEBAR_MIN_WIDTH);
        // 形と開閉は幅と独立に保たれる
        assert_eq!(l.sidebar_form, SidebarForm::Slim);
        assert!(l.right_sidebar_open);
    }

    /// NaN / 無限大でも掴める値に倒す（f64 の clamp は NaN を素通しするので明示的に潰す）。
    #[test]
    fn shell_layout_survives_non_finite() {
        let mut s = SessionState::default();
        s.set_shell_layout(ShellLayout {
            sidebar_width: f64::NAN,
            sidebar_form: SidebarForm::Full,
            right_sidebar_open: false,
            right_sidebar_pct: Some(f64::NAN),
        });
        let l = s.shell_layout().expect("NaN でも既定へ倒して valid に");
        assert_eq!(
            l.right_sidebar_pct, None,
            "壊れた比率は未 drag（既定 25%）に戻す"
        );
    }

    /// ⚠️ **slim の幅（rail 列）を幅として保存しない**ことの根拠 — 形と幅は別 field。
    /// 同じ field に畳むと「slim で終了 → 次回 full に戻したら peek が下限に潰れる」になる。
    #[test]
    fn shell_layout_keeps_full_width_while_slim() {
        let mut s = SessionState::default();
        s.set_shell_layout(ShellLayout {
            sidebar_width: 320.0,
            sidebar_form: SidebarForm::Slim,
            right_sidebar_open: false,
            right_sidebar_pct: None,
        });
        let l = s.shell_layout().expect("valid");
        assert_eq!(l.sidebar_width, 320.0, "slim 中でも full の幅を覚えている");
    }

    /// 壊れた file（範囲外のまま serde で読まれた値）は `None` に倒れ、既定で開く。
    #[test]
    fn shell_layout_invalid_is_filtered() {
        // setter（clamp）を通さず直に入れる = 破損 file から deserialize した状態を再現する。
        let s = SessionState {
            shell_layout: Some(ShellLayout {
                sidebar_width: 5.0,
                sidebar_form: SidebarForm::Full,
                right_sidebar_open: false,
                right_sidebar_pct: None,
            }),
            ..SessionState::default()
        };
        assert!(s.shell_layout().is_none());
    }

    #[test]
    fn window_geometry_invalid_is_filtered() {
        let mut s = SessionState::default();
        // MIN 未満 = invalid → window_geometry() は None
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
        // 旧 session file は display_mode を持たない → serde default で Windowed に埋まる。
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
        // 全画面 save は windowed 座標 (x/y/w/h) を潰さず mode + monitor だけ更新する。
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
        assert_eq!(g.width, 1200.0); // windowed 座標は保持
        assert_eq!(g.height, 800.0);
        assert_eq!(g.x, 10.0);
        assert_eq!(g.display_mode, DisplayMode::Fullscreen); // mode は更新
        assert_eq!(g.monitor.as_deref(), Some("DELL")); // monitor も更新
    }

    #[test]
    fn set_display_mode_without_prior_geometry_creates_box() {
        // windowed save 前に即全画面 (edge case) → MIN サイズの箱を作って mode を立てる。
        let mut s = SessionState::default();
        s.set_display_mode(DisplayMode::Fullscreen, None);
        let g = s.window_geometry().expect("MIN 箱が作られる");
        assert_eq!(g.display_mode, DisplayMode::Fullscreen);
        assert_eq!(g.width, GEOMETRY_MIN_WIDTH);
    }

    #[test]
    fn next_free_index_from_picks_smallest_gap() {
        use std::collections::HashSet;
        // 空 (= secondary 無し) → 最初の secondary は 1
        assert_eq!(SessionState::next_free_index_from(&HashSet::new()), 1);
        // {1} 使用中 → 2
        assert_eq!(SessionState::next_free_index_from(&HashSet::from([1])), 2);
        // {1,2} 使用中 → 3
        assert_eq!(
            SessionState::next_free_index_from(&HashSet::from([1, 2])),
            3
        );
        // {2} のみ使用中 (= 1 が closed/不在) → 1 を再利用
        assert_eq!(SessionState::next_free_index_from(&HashSet::from([2])), 1);
        // {1,3} 使用中 → 中間の gap 2 を埋める
        assert_eq!(
            SessionState::next_free_index_from(&HashSet::from([1, 3])),
            2
        );
    }

    /// 危険 A（doc 60 §8）: 壊れた session file は default で上書きする前に退避される。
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
        // 起動直後の save（Persist::boot 相当）が走っても、退避済の内容は上書きされない
        let mut s = s;
        s.set_open(true);
        s.save();
        assert!(p.exists());
        assert_eq!(
            std::fs::read_to_string(dir.join(&backups[0])).unwrap(),
            "{ this is not json"
        );
    }

    /// 不在 / 正常な file は退避しない（退避は「読めたが JSON でない」時だけ）。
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
        let _ = SessionState::load(0); // 不在
        assert_eq!(count(dir), 0);
        SessionState {
            active_lane_address: Some("vp/lane/root".into()),
            ..SessionState::default()
        }
        .save();
        let loaded = SessionState::load(0); // 正常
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
