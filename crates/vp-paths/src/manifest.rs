//! `<repo_root>/.vp.kdl` — repo 共通マニフェスト（Git 管理）の単一正本。
//!
//! daemon 側の lane 設定（`vantage-point::lane::config`）と GUI 側の Repo アイコン
//! （`vp-app::ui::repo_icon`）の両方がこの module を読む。GUI は自分で `.vp.kdl` を読むので、
//! アイコンや表示名の変更は daemon の再起動なしに反映される。
//!
//! - data: [`RepoManifest`] / [`IconSourceSpec`] / [`IconMode`] / [`ManifestError`]
//! - calculations: [`parse_manifest`]（文字列 → 型。fs に触らない）、[`validate_relative_path`]
//! - actions: [`load_manifest`]（読む）、[`resolve_jailed`]（実体を canonicalize して repo 外を弾く）
//!
//! 書ける node:
//!
//! ```kdl
//! name "Vantage Point"                       // 表示名の上書き
//! icon "assets/icon.svg" mode="mask"         // mode = auto | mask | color（SVG のみ意味を持つ）
//! icon preset="terminal"                     // 組み込みアイコン
//! model "assets/world/repo.glb"              // World 3D 用の席（描画は将来の別 Wave）
//! chain "scripts/chains/check.luau"          // R-Peek Chains の明示定義（複数書ける。vp-chains が評価する）
//! creo { atlas "vantage-point"; }            // repo の保存先 Atlas ID（先頭 = Primary）
//! creo { atlas "creo-memories" "plugins"; }  // 複数所属（1 行に並べても、atlas を複数行書いてもよい）
//! additional-directory "../creo-ui"           // 関連する別 repo 等。chat の engine（agy）に作業 root として渡す（複数書ける）
//! base-ref "nightly"                         // 以下は `.vp/sub-files.kdl` と同じ worktree 設定
//! symlink ".env"
//! copy "config/dev.toml"
//! symlink-pattern "**/*.local.*"
//! post-setup "bun install"
//! ```
//!
//! `additional-directory` は repo の外を指すためのものなので、絶対 path・`~/`・`..` も書ける（相対 path は
//! repo root が起点）。文字列のまま [`RepoManifest::additional_directories`] に入れ、実在の確認は使う側がする。
//!
//! `icon` / `model` / `chain` の path は repo root からの相対 path に限る。空・絶対 path・`..` を含む path は
//! 型の段階で弾き（[`RepoManifest::rejected`] に理由を残す）、実体の読み込み時には
//! [`resolve_jailed`] が symlink を辿った先も repo の中にあるかを確かめる。

use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use club_kdl::KdlDeserialize;

/// repo root に置くマニフェストのファイル名。
pub const MANIFEST_FILE: &str = ".vp.kdl";

/// `.vp.kdl` の大きさの上限。人が書く設定なので 64 KiB で十分。
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

// ── data ─────────────────────────────────────────────────────────────────────────────────────

/// SVG アイコンの描き方。PNG / JPEG / icns には意味を持たない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IconMode {
    /// SVG の中身から判定する（単色ならテーマ色で tint、多色・グラデーションならそのまま）。
    #[default]
    Auto,
    /// アルファマスクとしてテーマ色で tint する。
    Mask,
    /// SVG の色をそのまま描く。
    Color,
}

impl IconMode {
    fn from_attr(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim) {
            None | Some("") | Some("auto") => Ok(Self::Auto),
            Some("mask") => Ok(Self::Mask),
            Some("color") => Ok(Self::Color),
            Some(other) => Err(format!("unknown icon mode '{other}' (auto | mask | color)")),
        }
    }
}

/// `icon` node の解決前の指定。path は [`validate_relative_path`] を通った repo 相対 path。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IconSourceSpec {
    Svg {
        path: String,
        mode: IconMode,
    },
    Png {
        path: String,
    },
    Jpeg {
        path: String,
    },
    /// macOS の `.icns`（PNG チャンクを持つもの）。
    Icns {
        path: String,
    },
    /// Xcode の `*.appiconset` ディレクトリ。
    AppIconSet {
        path: String,
    },
    /// Luau script による手続き描画（vp-app の `ui::repo_icon_luau` が sandbox の VM で評価して描く）。
    Luau {
        path: String,
    },
    /// 組み込みアイコンの slug。
    Preset {
        slug: String,
    },
}

impl IconSourceSpec {
    /// repo 相対 path を持つ種別ならその path（`Preset` は `None`）。
    #[must_use]
    pub fn path(&self) -> Option<&str> {
        match self {
            Self::Svg { path, .. }
            | Self::Png { path }
            | Self::Jpeg { path }
            | Self::Icns { path }
            | Self::AppIconSet { path }
            | Self::Luau { path } => Some(path),
            Self::Preset { .. } => None,
        }
    }
}

/// `.vp.kdl` の解析結果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoManifest {
    pub name: Option<String>,
    /// repo の Creo 上の居場所（Primary）。表示名ではなく Atlas ID。常に `creo_atlases.first()` と同じ。
    /// 単一 Atlas を要する文脈（Actions の自動スコープ・Creo 連携先）はこれを使う。
    pub creo_atlas: Option<String>,
    /// repo が所属する Atlas 指定の全体（書いた順、先頭 = Primary。trim・大小文字を無視した重複除去済み）。
    /// Lanes の `ATLASES` は全所属 Atlas の枠に Repo を出す。正規化は [`crate::atlas_list`]。
    pub creo_atlases: Vec<String>,
    pub icon: Option<IconSourceSpec>,
    /// World 3D 用の `.glb` / `.gltf`（repo 相対 path。描画は将来の別 Wave）。
    pub model: Option<String>,
    /// `chain "<path>.luau"`（repo 相対 path、書いた順）。中身の評価は vp-chains が行う。
    pub chains: Vec<String>,
    /// `additional-directory "<path>"`（書いた順、空は落とす）。repo の外も指せる。解決は使う側がする。
    pub additional_directories: Vec<String>,
    pub base_ref: Option<String>,
    pub post_setup: Option<String>,
    pub symlinks: Vec<String>,
    pub copies: Vec<String>,
    pub symlink_patterns: Vec<String>,
    /// 弾いた指定（不正な path、未知の拡張子など）。マニフェスト全体は捨てず、その node だけを落とす。
    pub rejected: Vec<ManifestError>,
}

/// `.vp.kdl` の読み込み・解析・path 検証のエラー。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestError {
    /// ファイルを読めなかった（存在しないのは error ではなく `Ok(None)`）。
    Io(String),
    /// KDL として読めなかった。
    Parse(String),
    /// `icon` / `model` の path が repo 相対 path でない。
    InvalidPath {
        field: &'static str,
        path: String,
        reason: PathRejection,
    },
    /// 実体（symlink を辿った先）が repo の外にある。
    OutsideRepo { field: &'static str, path: String },
    /// `icon` / `model` の指定の形が不正（未知の拡張子、未知の mode、path と preset の両方 等）。
    InvalidSpec {
        field: &'static str,
        message: String,
    },
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{MANIFEST_FILE}: 読み込み失敗: {e}"),
            Self::Parse(e) => write!(f, "{MANIFEST_FILE}: KDL 解析失敗: {e}"),
            Self::InvalidPath {
                field,
                path,
                reason,
            } => write!(f, "{MANIFEST_FILE}: {field} \"{path}\" を拒否: {reason}"),
            Self::OutsideRepo { field, path } => {
                write!(
                    f,
                    "{MANIFEST_FILE}: {field} \"{path}\" の実体が repo の外にある"
                )
            }
            Self::InvalidSpec { field, message } => {
                write!(f, "{MANIFEST_FILE}: {field}: {message}")
            }
        }
    }
}

impl std::error::Error for ManifestError {}

/// repo 相対 path として受け付けない理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathRejection {
    Empty,
    Absolute,
    ParentDir,
}

impl fmt::Display for PathRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Empty => "空の path",
            Self::Absolute => "絶対 path",
            Self::ParentDir => "`..` を含む path",
        })
    }
}

// ── KDL の生の形 ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, KdlDeserialize)]
#[kdl(name = "name")]
struct RawName {
    #[kdl(argument)]
    value: String,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(name = "icon")]
struct RawIcon {
    #[kdl(argument)]
    path: Option<String>,
    #[kdl(property)]
    mode: Option<String>,
    #[kdl(property)]
    preset: Option<String>,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(name = "model")]
struct RawModel {
    #[kdl(argument)]
    path: String,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(name = "chain")]
struct RawChain {
    #[kdl(argument)]
    path: String,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(name = "symlink")]
struct RawSymlink {
    #[kdl(argument)]
    path: String,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(name = "copy")]
struct RawCopy {
    #[kdl(argument)]
    path: String,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(name = "symlink-pattern")]
struct RawSymlinkPattern {
    #[kdl(argument)]
    pattern: String,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(name = "post-setup")]
struct RawPostSetup {
    #[kdl(argument)]
    command: String,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(name = "base-ref")]
struct RawBaseRef {
    #[kdl(argument)]
    name: String,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(document)]
struct RawManifest {
    #[kdl(child, name = "name")]
    name: Option<RawName>,
    #[kdl(children, name = "symlink")]
    symlinks: Vec<RawSymlink>,
    #[kdl(children, name = "copy")]
    copies: Vec<RawCopy>,
    #[kdl(children, name = "symlink-pattern")]
    symlink_patterns: Vec<RawSymlinkPattern>,
    #[kdl(child, name = "post-setup")]
    post_setup: Option<RawPostSetup>,
    #[kdl(child, name = "base-ref")]
    base_ref: Option<RawBaseRef>,
}

// `icon` / `model` は型の不正（`icon 42`、引数なしの `model` 等）でも他の node を巻き添えにしないよう、
// 別の document として読む（[`parse_manifest`]）。
#[derive(Debug, KdlDeserialize)]
#[kdl(document)]
struct RawIconDoc {
    #[kdl(child, name = "icon")]
    icon: Option<RawIcon>,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(document)]
struct RawModelDoc {
    #[kdl(child, name = "model")]
    model: Option<RawModel>,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(document)]
struct RawChainDoc {
    #[kdl(children, name = "chain")]
    chains: Vec<RawChain>,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(name = "additional-directory")]
struct RawAdditionalDirectory {
    #[kdl(argument)]
    path: String,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(document)]
struct RawAdditionalDirectoryDoc {
    #[kdl(children, name = "additional-directory")]
    entries: Vec<RawAdditionalDirectory>,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(name = "atlas")]
struct RawAtlas {
    /// `atlas "a"` も `atlas "a" "b"` も受ける（1 行複数引数）。
    #[kdl(arguments)]
    ids: Vec<String>,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(name = "creo")]
struct RawCreo {
    /// `atlas` は複数行書ける（書いた順に連結する）。
    #[kdl(children, name = "atlas")]
    atlases: Vec<RawAtlas>,
}

#[derive(Debug, KdlDeserialize)]
#[kdl(document)]
struct RawCreoDoc {
    #[kdl(child, name = "creo")]
    creo: Option<RawCreo>,
}

// ── calculations ─────────────────────────────────────────────────────────────────────────────

/// repo 相対 path として受け付けられるか（fs に触らない）。
///
/// 空、絶対 path（`/x`、Windows の `C:\x` / `\\server\share`）、`..` を含む path を弾く。
/// 区切りは `/` と `\` の両方を見る（Mac 上で Windows 形の path を書かれても抜け道にしない）。
pub fn validate_relative_path(raw: &str) -> Result<(), PathRejection> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PathRejection::Empty);
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(PathRejection::Absolute);
    }
    // `C:` のような drive prefix（どの OS で動いていても弾く）
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(PathRejection::Absolute);
    }
    if trimmed.split(['/', '\\']).any(|seg| seg == "..") {
        return Err(PathRejection::ParentDir);
    }
    let path = Path::new(trimmed);
    for comp in path.components() {
        match comp {
            Component::ParentDir => return Err(PathRejection::ParentDir),
            Component::RootDir | Component::Prefix(_) => return Err(PathRejection::Absolute),
            Component::CurDir | Component::Normal(_) => {}
        }
    }
    Ok(())
}

/// 拡張子（とディレクトリ名）から icon の種別を決める。
fn icon_spec_from_path(path: String, mode: IconMode) -> Result<IconSourceSpec, String> {
    let lower = path.trim_end_matches(['/', '\\']).to_ascii_lowercase();
    let ext = Path::new(&lower)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let path = path.trim_end_matches(['/', '\\']).to_string();
    match ext {
        "svg" => Ok(IconSourceSpec::Svg { path, mode }),
        "png" => Ok(IconSourceSpec::Png { path }),
        "jpg" | "jpeg" => Ok(IconSourceSpec::Jpeg { path }),
        "icns" => Ok(IconSourceSpec::Icns { path }),
        "appiconset" => Ok(IconSourceSpec::AppIconSet { path }),
        "luau" => Ok(IconSourceSpec::Luau { path }),
        other => Err(format!(
            "未対応の拡張子 '.{other}'（svg / png / jpg / jpeg / icns / appiconset / luau）"
        )),
    }
}

fn parse_icon(raw: RawIcon) -> Result<IconSourceSpec, ManifestError> {
    let invalid = |message: String| ManifestError::InvalidSpec {
        field: "icon",
        message,
    };
    let mode = IconMode::from_attr(raw.mode.as_deref()).map_err(invalid)?;
    match (raw.path, raw.preset) {
        (Some(_), Some(_)) => Err(invalid(
            "path と preset は同時に書けない（どちらか一方）".to_string(),
        )),
        (None, None) => Err(invalid("path か preset=\"…\" が必要".to_string())),
        (None, Some(slug)) => {
            let slug = slug.trim().to_string();
            if slug.is_empty() {
                Err(invalid("preset が空".to_string()))
            } else {
                Ok(IconSourceSpec::Preset { slug })
            }
        }
        (Some(path), None) => {
            validate_relative_path(&path).map_err(|reason| ManifestError::InvalidPath {
                field: "icon",
                path: path.clone(),
                reason,
            })?;
            icon_spec_from_path(path.trim().to_string(), mode).map_err(invalid)
        }
    }
}

fn parse_model(raw: RawModel) -> Result<String, ManifestError> {
    let path = raw.path.trim().to_string();
    validate_relative_path(&path).map_err(|reason| ManifestError::InvalidPath {
        field: "model",
        path: raw.path.clone(),
        reason,
    })?;
    let lower = path.to_ascii_lowercase();
    if !(lower.ends_with(".glb") || lower.ends_with(".gltf")) {
        return Err(ManifestError::InvalidSpec {
            field: "model",
            message: format!("未対応の model '{path}'（.glb / .gltf）"),
        });
    }
    Ok(path)
}

fn parse_chain(raw: RawChain) -> Result<String, ManifestError> {
    let path = raw.path.trim().to_string();
    validate_relative_path(&path).map_err(|reason| ManifestError::InvalidPath {
        field: "chain",
        path: raw.path.clone(),
        reason,
    })?;
    if !path.to_ascii_lowercase().ends_with(".luau") {
        return Err(ManifestError::InvalidSpec {
            field: "chain",
            message: format!("未対応の chain '{path}'（.luau のみ）"),
        });
    }
    Ok(path)
}

/// `creo { atlas … }` を所属リストへ（calculation）。空の指定・カンマ入りの指定はその値だけを落として
/// `rejected` に理由を積む（運び形 `atlas="a,b"` の区切りと衝突するため、カンマは Atlas 指定に使えない）。
fn parse_creo_atlases(creo: Option<RawCreo>, rejected: &mut Vec<ManifestError>) -> Vec<String> {
    let Some(creo) = creo else {
        return Vec::new();
    };
    let mut specs: Vec<String> = Vec::new();
    for atlas in creo.atlases {
        if atlas.ids.is_empty() {
            rejected.push(ManifestError::InvalidSpec {
                field: "creo",
                message: "atlas には空でない Atlas ID を指定してください".into(),
            });
        }
        for id in atlas.ids {
            let id = id.trim();
            if id.is_empty() {
                rejected.push(ManifestError::InvalidSpec {
                    field: "creo",
                    message: "atlas には空でない Atlas ID を指定してください".into(),
                });
            } else if id.contains(crate::atlas_list::ATLAS_LIST_SEPARATOR) {
                rejected.push(ManifestError::InvalidSpec {
                    field: "creo",
                    message: format!(
                        "Atlas 指定 '{id}' にカンマは使えません（複数なら atlas \"a\" \"b\" と並べる）"
                    ),
                });
            } else {
                specs.push(id.to_string());
            }
        }
    }
    crate::atlas_list::normalize_atlas_list(specs)
}

fn non_empty(s: String) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// `.vp.kdl` の中身を解析する（calculation）。
///
/// KDL として壊れている、または `name` / worktree 設定の型が不正なら `Err(Parse)`。
/// `icon` / `model` / `chain` の不正（path・拡張子・mode の値・型の不正）はその node だけを落として
/// [`RepoManifest::rejected`] に積む（表示名や worktree 設定まで巻き添えにしない）。
/// 同じ node が複数あれば先頭だけを使う。
pub fn parse_manifest(content: &str) -> Result<RepoManifest, ManifestError> {
    // 構文エラーと worktree 設定・name の型の不正はここで全体の Err（sub-files.kdl と同じ厳しさ）
    let raw: RawManifest =
        club_kdl::from_str(content).map_err(|e| ManifestError::Parse(e.to_string()))?;
    let mut rejected = Vec::new();
    let creo_atlases = match club_kdl::from_str::<RawCreoDoc>(content) {
        Ok(doc) => parse_creo_atlases(doc.creo, &mut rejected),
        Err(e) => {
            rejected.push(ManifestError::InvalidSpec {
                field: "creo",
                message: e.to_string(),
            });
            Vec::new()
        }
    };
    let icon = match club_kdl::from_str::<RawIconDoc>(content) {
        Ok(doc) => doc.icon.and_then(|i| match parse_icon(i) {
            Ok(spec) => Some(spec),
            Err(e) => {
                rejected.push(e);
                None
            }
        }),
        Err(e) => {
            rejected.push(ManifestError::InvalidSpec {
                field: "icon",
                message: e.to_string(),
            });
            None
        }
    };
    let model = match club_kdl::from_str::<RawModelDoc>(content) {
        Ok(doc) => doc.model.and_then(|m| match parse_model(m) {
            Ok(p) => Some(p),
            Err(e) => {
                rejected.push(e);
                None
            }
        }),
        Err(e) => {
            rejected.push(ManifestError::InvalidSpec {
                field: "model",
                message: e.to_string(),
            });
            None
        }
    };
    // `chain` は複数書ける。不正な 1 本だけを落とし、残りは書いた順に残す
    let chains = match club_kdl::from_str::<RawChainDoc>(content) {
        Ok(doc) => doc
            .chains
            .into_iter()
            .filter_map(|c| match parse_chain(c) {
                Ok(p) => Some(p),
                Err(e) => {
                    rejected.push(e);
                    None
                }
            })
            .collect(),
        Err(e) => {
            rejected.push(ManifestError::InvalidSpec {
                field: "chain",
                message: e.to_string(),
            });
            Vec::new()
        }
    };
    let additional_directories = match club_kdl::from_str::<RawAdditionalDirectoryDoc>(content) {
        Ok(doc) => doc
            .entries
            .into_iter()
            .filter_map(|e| {
                let path = non_empty(e.path);
                if path.is_none() {
                    rejected.push(ManifestError::InvalidPath {
                        field: "additional-directory",
                        path: String::new(),
                        reason: PathRejection::Empty,
                    });
                }
                path
            })
            .collect(),
        Err(e) => {
            rejected.push(ManifestError::InvalidSpec {
                field: "additional-directory",
                message: e.to_string(),
            });
            Vec::new()
        }
    };
    Ok(RepoManifest {
        additional_directories,
        name: raw.name.and_then(|n| non_empty(n.value)),
        creo_atlas: creo_atlases.first().cloned(),
        creo_atlases,
        icon,
        model,
        chains,
        base_ref: raw.base_ref.and_then(|b| non_empty(b.name)),
        post_setup: raw.post_setup.and_then(|p| non_empty(p.command)),
        symlinks: raw.symlinks.into_iter().map(|e| e.path).collect(),
        copies: raw.copies.into_iter().map(|e| e.path).collect(),
        symlink_patterns: raw
            .symlink_patterns
            .into_iter()
            .map(|e| e.pattern)
            .collect(),
        rejected,
    })
}

// ── actions ──────────────────────────────────────────────────────────────────────────────────

/// `<repo_root>/.vp.kdl` の path。
#[must_use]
pub fn manifest_path(repo_root: &Path) -> PathBuf {
    repo_root.join(MANIFEST_FILE)
}

/// `.vp.kdl` を読んで解析する。ファイルが無ければ `Ok(None)`。
///
/// `.vp.kdl` も clone した他人の repo から来るので、読む前に確かめる:
/// - 実体（symlink を辿った先）が repo の中にあること（`/dev/zero` や `~/.ssh/…` への symlink を読まない）
/// - 通常のファイルであること（device や FIFO で読み込みが終わらない、を防ぐ）
/// - [`MAX_MANIFEST_BYTES`] 以下であること（上限 + 1 byte までしか読まない）
pub fn load_manifest(repo_root: &Path) -> Result<Option<RepoManifest>, ManifestError> {
    let path = manifest_path(repo_root);
    match fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ManifestError::Io(e.to_string())),
    }
    let real = match resolve_jailed(repo_root, MANIFEST_FILE, "manifest") {
        Ok(p) => p,
        // 壊れた symlink（指す先が無い）は「無い」と同じに扱う
        Err(ManifestError::Io(_)) if !path.exists() => return Ok(None),
        Err(e) => return Err(e),
    };
    // open より先に種別を見る（書き手のいない FIFO は open の時点でブロックする）
    let meta = fs::metadata(&real).map_err(|e| ManifestError::Io(e.to_string()))?;
    if !meta.is_file() {
        return Err(ManifestError::Io(format!(
            "{MANIFEST_FILE} が通常のファイルではない"
        )));
    }
    let file = fs::File::open(&real).map_err(|e| ManifestError::Io(e.to_string()))?;
    let mut content = String::new();
    io::Read::read_to_string(
        &mut io::Read::take(file, MAX_MANIFEST_BYTES + 1),
        &mut content,
    )
    .map_err(|e| ManifestError::Io(e.to_string()))?;
    if content.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(ManifestError::Io(format!(
            "{MANIFEST_FILE} が大きすぎる（上限 {MAX_MANIFEST_BYTES} bytes）"
        )));
    }
    parse_manifest(&content).map(Some)
}

/// 呼び出し側を止めない読み込み。読めない・壊れているときは warn を出して `None` に倒す。
#[must_use]
pub fn load_manifest_lenient(repo_root: &Path) -> Option<RepoManifest> {
    match load_manifest(repo_root) {
        Ok(Some(m)) => {
            for r in &m.rejected {
                tracing::warn!("{} ({})", r, repo_root.display());
            }
            Some(m)
        }
        Ok(None) => None,
        Err(e) => {
            tracing::warn!("{} ({}) — 無視して続行", e, repo_root.display());
            None
        }
    }
}

/// repo 相対 path を実体へ解決し、symlink を辿った先が repo の中にあることを確かめる。
///
/// 1. [`validate_relative_path`] で字面を検査する
/// 2. `canonicalize(repo_root / rel)` が `canonicalize(repo_root)` の配下にあるかを見る
///    （repo 内の symlink が repo の外を指していれば `OutsideRepo`）
pub fn resolve_jailed(
    repo_root: &Path,
    rel: &str,
    field: &'static str,
) -> Result<PathBuf, ManifestError> {
    validate_relative_path(rel).map_err(|reason| ManifestError::InvalidPath {
        field,
        path: rel.to_string(),
        reason,
    })?;
    let root = dunce::canonicalize(repo_root).map_err(|e| ManifestError::Io(e.to_string()))?;
    let candidate = dunce::canonicalize(repo_root.join(rel.trim()))
        .map_err(|e| ManifestError::Io(e.to_string()))?;
    if !candidate.starts_with(&root) {
        return Err(ManifestError::OutsideRepo {
            field,
            path: rel.to_string(),
        });
    }
    Ok(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn additional_directories_keep_order_and_may_point_outside_the_repo() {
        let m = parse(
            "name \"VP\"\nadditional-directory \"../creo-ui\"\nadditional-directory \" ~/repos/x \"\nadditional-directory \"  \"\n",
        );
        assert_eq!(m.additional_directories, vec!["../creo-ui", "~/repos/x"]);
        assert_eq!(
            m.rejected.len(),
            1,
            "空は理由付きで落とす: {:?}",
            m.rejected
        );
        assert!(parse("name \"VP\"\n").additional_directories.is_empty());
        // 型の不正は、ほかの node を巻き添えにしない
        let m = parse("name \"VP\"\nadditional-directory 42\n");
        assert_eq!(m.name.as_deref(), Some("VP"));
        assert!(m.additional_directories.is_empty());
        assert_eq!(m.rejected.len(), 1);
    }

    #[test]
    fn creo_atlas_is_repo_scoped_and_optional() {
        let m = parse("name \"VP\"\ncreo { atlas \" vantage-point \"; }\n");
        assert_eq!(m.creo_atlas.as_deref(), Some("vantage-point"));
        assert!(m.rejected.is_empty());
        assert_eq!(parse("atlas \"outside-namespace\"\n").creo_atlas, None);
        assert_eq!(parse("creo {}\n").creo_atlas, None);
    }

    #[test]
    fn creo_atlases_accept_multiple_lines_and_multiple_arguments() {
        let multi_line = parse("creo {\n  atlas \"creo-memories\"\n  atlas \"plugins\"\n}\n");
        assert_eq!(multi_line.creo_atlases, vec!["creo-memories", "plugins"]);
        assert_eq!(multi_line.creo_atlas.as_deref(), Some("creo-memories"));
        assert!(multi_line.rejected.is_empty());

        let one_line = parse("creo { atlas \"creo-memories\" \"plugins\"; }\n");
        assert_eq!(one_line.creo_atlases, vec!["creo-memories", "plugins"]);
        assert_eq!(one_line.creo_atlas.as_deref(), Some("creo-memories"));

        // 後方互換: 単一指定は 1 要素
        let single = parse("creo { atlas \"vantage-point\"; }\n");
        assert_eq!(single.creo_atlases, vec!["vantage-point"]);
        assert_eq!(single.creo_atlas.as_deref(), Some("vantage-point"));
        assert!(parse("name \"x\"\n").creo_atlases.is_empty());
    }

    #[test]
    fn creo_atlases_dedup_case_insensitively_and_keep_first_as_primary() {
        let m = parse("creo {\n  atlas \" Plugins \" \"creo\"\n  atlas \"plugins\" \"vp\"\n}\n");
        assert_eq!(m.creo_atlases, vec!["Plugins", "creo", "vp"]);
        assert_eq!(m.creo_atlas.as_deref(), Some("Plugins"));
    }

    #[test]
    fn creo_atlases_drop_only_the_invalid_values() {
        let m = parse("creo { atlas \"creo\" \"  \" \"a,b\" \"plugins\"; }\n");
        assert_eq!(m.creo_atlases, vec!["creo", "plugins"]);
        assert_eq!(
            m.rejected
                .iter()
                .filter(|e| matches!(e, ManifestError::InvalidSpec { field: "creo", .. }))
                .count(),
            2,
            "空とカンマ入りの 2 つを理由付きで報告する: {:?}",
            m.rejected
        );
        // 引数なしの atlas も黙って無視しない
        let empty = parse("creo { atlas; }\n");
        assert!(empty.creo_atlases.is_empty());
        assert!(!empty.rejected.is_empty());
    }

    // mem_1Ci4hJt6UFqj8V6pLPEkm5: 保存先の不正を黙って未設定にしない。
    #[test]
    fn invalid_creo_atlas_is_rejected_without_losing_repo_name() {
        for value in ["\"   \"", "42"] {
            let m = parse(&format!("name \"VP\"\ncreo {{ atlas {value}; }}\n"));
            assert_eq!(m.name.as_deref(), Some("VP"));
            assert!(
                m.rejected
                    .iter()
                    .any(|e| matches!(e, ManifestError::InvalidSpec { field: "creo", .. })),
                "invalid Atlas must be reported: {value}"
            );
        }
    }

    fn parse(s: &str) -> RepoManifest {
        parse_manifest(s).expect("valid kdl")
    }

    #[test]
    fn parses_all_nodes() {
        let m = parse(
            r#"
name "Vantage Point"
icon "assets/brand/icon.svg" mode="mask"
model "assets/world/repo.glb"
base-ref "nightly"
symlink ".env"
symlink ".mcp.json"
copy "config/dev.toml"
symlink-pattern "**/*.local.*"
post-setup "bun install"
"#,
        );
        assert_eq!(m.name.as_deref(), Some("Vantage Point"));
        assert_eq!(
            m.icon,
            Some(IconSourceSpec::Svg {
                path: "assets/brand/icon.svg".into(),
                mode: IconMode::Mask
            })
        );
        assert_eq!(m.model.as_deref(), Some("assets/world/repo.glb"));
        assert_eq!(m.base_ref.as_deref(), Some("nightly"));
        assert_eq!(m.symlinks, vec![".env", ".mcp.json"]);
        assert_eq!(m.copies, vec!["config/dev.toml"]);
        assert_eq!(m.symlink_patterns, vec!["**/*.local.*"]);
        assert_eq!(m.post_setup.as_deref(), Some("bun install"));
        assert!(m.rejected.is_empty());
    }

    #[test]
    fn empty_document_is_default() {
        assert_eq!(parse(""), RepoManifest::default());
        assert_eq!(parse("// comment only\n"), RepoManifest::default());
    }

    #[test]
    fn unknown_nodes_are_ignored() {
        // 将来の node を古い VP が読んでも壊れない
        let m = parse("name \"X\"\nfuture-node \"y\" a=1\n");
        assert_eq!(m.name.as_deref(), Some("X"));
    }

    #[test]
    fn broken_kdl_is_parse_error() {
        assert!(matches!(
            parse_manifest("name \"unclosed"),
            Err(ManifestError::Parse(_))
        ));
        assert!(matches!(
            parse_manifest("= broken {\n"),
            Err(ManifestError::Parse(_))
        ));
    }

    #[test]
    fn icon_kind_follows_extension() {
        let kind = |p: &str| parse(&format!("icon \"{p}\"")).icon;
        assert!(matches!(
            kind("a.SVG"),
            Some(IconSourceSpec::Svg {
                mode: IconMode::Auto,
                ..
            })
        ));
        assert!(matches!(kind("a.png"), Some(IconSourceSpec::Png { .. })));
        assert!(matches!(kind("a.jpg"), Some(IconSourceSpec::Jpeg { .. })));
        assert!(matches!(kind("a.JPEG"), Some(IconSourceSpec::Jpeg { .. })));
        assert!(matches!(
            kind("App.icns"),
            Some(IconSourceSpec::Icns { .. })
        ));
        assert_eq!(
            kind("Assets.xcassets/AppIcon.appiconset/"),
            Some(IconSourceSpec::AppIconSet {
                path: "Assets.xcassets/AppIcon.appiconset".into()
            })
        );
        assert!(matches!(
            kind("icon.luau"),
            Some(IconSourceSpec::Luau { .. })
        ));
    }

    #[test]
    fn icon_preset_and_color_mode() {
        assert_eq!(
            parse("icon preset=\"terminal\"").icon,
            Some(IconSourceSpec::Preset {
                slug: "terminal".into()
            })
        );
        assert_eq!(
            parse("icon \"a.svg\" mode=\"color\"").icon,
            Some(IconSourceSpec::Svg {
                path: "a.svg".into(),
                mode: IconMode::Color
            })
        );
    }

    #[test]
    fn bad_icon_is_dropped_but_rest_survives() {
        for bad in [
            r#"icon "/etc/passwd.png""#,
            r#"icon "../outside.png""#,
            r#"icon "assets/../../outside.png""#,
            r#"icon "C:\\Windows\\x.png""#,
            r#"icon "\\\\server\\share\\x.png""#,
            r#"icon """#,
            r#"icon "a.gif""#,
            r#"icon "a.svg" mode="rainbow""#,
            r#"icon "a.png" preset="terminal""#,
            r#"icon preset="""#,
        ] {
            let m = parse(&format!("name \"Keep\"\nbase-ref \"nightly\"\n{bad}\n"));
            assert_eq!(m.icon, None, "{bad} は落とす");
            assert_eq!(m.rejected.len(), 1, "{bad} の理由を残す");
            assert_eq!(
                m.name.as_deref(),
                Some("Keep"),
                "{bad} で name を巻き添えにしない"
            );
            assert_eq!(m.base_ref.as_deref(), Some("nightly"));
        }
    }

    #[test]
    fn type_errors_in_icon_or_model_drop_only_that_node() {
        for bad in [
            "model",
            "model 1",
            "icon 42",
            "icon \"a.png\" mode=1",
            "icon \"a.png\" preset=3",
        ] {
            let m = parse_manifest(&format!("name \"Keep\"\nbase-ref \"nightly\"\n{bad}\n"))
                .unwrap_or_else(|e| panic!("{bad} で全体を落とさない: {e}"));
            assert_eq!(m.name.as_deref(), Some("Keep"), "{bad}");
            assert_eq!(m.base_ref.as_deref(), Some("nightly"), "{bad}");
            assert_eq!(m.icon, None, "{bad}");
            assert_eq!(m.model, None, "{bad}");
            assert_eq!(m.rejected.len(), 1, "{bad} の理由を残す");
        }
    }

    #[test]
    fn model_is_path_jailed_and_typed() {
        assert_eq!(
            parse("model \"w/a.gltf\"").model.as_deref(),
            Some("w/a.gltf")
        );
        for bad in ["/abs.glb", "../x.glb", "x.obj", ""] {
            let m = parse(&format!("model \"{bad}\""));
            assert_eq!(m.model, None, "{bad}");
            assert_eq!(m.rejected.len(), 1, "{bad}");
        }
    }

    #[test]
    fn chains_keep_order_and_drop_only_invalid_entries() {
        let m = parse(
            "name \"x\"\n\
             chain \"scripts/chains/check.luau\"\n\
             chain \"../escape.luau\"\n\
             chain \"/abs.luau\"\n\
             chain \"scripts/run.sh\"\n\
             chain \"scripts/chains/test.LUAU\"\n",
        );
        assert_eq!(
            m.chains,
            vec!["scripts/chains/check.luau", "scripts/chains/test.LUAU"]
        );
        assert_eq!(
            m.name.as_deref(),
            Some("x"),
            "chain の不正は name を巻き添えにしない"
        );
        assert_eq!(m.rejected.len(), 3);
        assert!(m.rejected.iter().all(|r| matches!(
            r,
            ManifestError::InvalidPath { field: "chain", .. }
                | ManifestError::InvalidSpec { field: "chain", .. }
        )));
    }

    #[test]
    fn chain_type_error_drops_only_chains() {
        let m = parse("name \"x\"\nchain 42\n");
        assert!(m.chains.is_empty());
        assert_eq!(m.name.as_deref(), Some("x"));
        assert_eq!(m.rejected.len(), 1);
    }

    #[test]
    fn validate_relative_path_cases() {
        assert_eq!(validate_relative_path("a/b.png"), Ok(()));
        assert_eq!(validate_relative_path("./a.png"), Ok(()));
        assert_eq!(
            validate_relative_path("a..b.png"),
            Ok(()),
            "`..` を名前に含むのは可"
        );
        assert_eq!(validate_relative_path("  "), Err(PathRejection::Empty));
        assert_eq!(validate_relative_path("/a"), Err(PathRejection::Absolute));
        assert_eq!(validate_relative_path("\\a"), Err(PathRejection::Absolute));
        assert_eq!(validate_relative_path("D:a"), Err(PathRejection::Absolute));
        assert_eq!(
            validate_relative_path("a/../b"),
            Err(PathRejection::ParentDir)
        );
        assert_eq!(
            validate_relative_path("a\\..\\b"),
            Err(PathRejection::ParentDir)
        );
    }

    #[test]
    fn load_manifest_absent_is_none() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(load_manifest(tmp.path()), Ok(None));
        assert_eq!(load_manifest_lenient(tmp.path()), None);
    }

    #[test]
    fn load_manifest_lenient_swallows_parse_error() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(MANIFEST_FILE), "name \"x").unwrap();
        assert!(matches!(
            load_manifest(tmp.path()),
            Err(ManifestError::Parse(_))
        ));
        assert_eq!(load_manifest_lenient(tmp.path()), None);
    }

    #[test]
    fn load_manifest_refuses_oversized_file() {
        let tmp = tempfile::tempdir().unwrap();
        let mut big = String::from("name \"x\"\n");
        big.push_str(&"// pad\n".repeat((MAX_MANIFEST_BYTES as usize) / 7 + 1));
        fs::write(tmp.path().join(MANIFEST_FILE), &big).unwrap();
        assert!(matches!(
            load_manifest(tmp.path()),
            Err(ManifestError::Io(_))
        ));
        assert_eq!(load_manifest_lenient(tmp.path()), None);
    }

    #[cfg(unix)]
    #[test]
    fn load_manifest_refuses_symlink_outside_repo_and_devices() {
        let repo = tempfile::tempdir().unwrap();
        // /dev/zero への symlink（終わらない読み込み）を読まない
        std::os::unix::fs::symlink("/dev/zero", repo.path().join(MANIFEST_FILE)).unwrap();
        let started = std::time::Instant::now();
        assert!(load_manifest(repo.path()).is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(2));

        // 書き手のいない FIFO も open せずに弾く（open の時点でブロックするため）
        let repo_fifo = tempfile::tempdir().unwrap();
        let fifo = repo_fifo.path().join(MANIFEST_FILE);
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        let root = repo_fifo.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(load_manifest(&root).is_err());
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(5))
                .expect("FIFO でブロックしない"),
            "FIFO は Err"
        );

        // repo の外の通常ファイルへの symlink も読まない
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("m.kdl"), "name \"Outside\"\n").unwrap();
        let repo2 = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("m.kdl"),
            repo2.path().join(MANIFEST_FILE),
        )
        .unwrap();
        assert!(matches!(
            load_manifest(repo2.path()),
            Err(ManifestError::OutsideRepo { .. })
        ));

        // repo の中を指す symlink は読む。壊れた symlink は「無い」
        let repo3 = tempfile::tempdir().unwrap();
        fs::write(repo3.path().join("real.kdl"), "name \"In\"\n").unwrap();
        std::os::unix::fs::symlink(
            repo3.path().join("real.kdl"),
            repo3.path().join(MANIFEST_FILE),
        )
        .unwrap();
        assert_eq!(
            load_manifest(repo3.path())
                .unwrap()
                .unwrap()
                .name
                .as_deref(),
            Some("In")
        );
        let repo4 = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(repo4.path().join("none"), repo4.path().join(MANIFEST_FILE))
            .unwrap();
        assert_eq!(load_manifest(repo4.path()), Ok(None));
    }

    #[test]
    fn resolve_jailed_accepts_inside_and_rejects_missing() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("assets")).unwrap();
        fs::write(tmp.path().join("assets/i.png"), b"x").unwrap();
        let got = resolve_jailed(tmp.path(), "assets/i.png", "icon").unwrap();
        assert!(got.ends_with("assets/i.png"));
        assert!(matches!(
            resolve_jailed(tmp.path(), "assets/none.png", "icon"),
            Err(ManifestError::Io(_))
        ));
        assert!(matches!(
            resolve_jailed(tmp.path(), "../x", "icon"),
            Err(ManifestError::InvalidPath { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_jailed_rejects_symlink_escape() {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.png"), b"x").unwrap();
        let repo = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.png"), repo.path().join("i.png"))
            .unwrap();
        std::os::unix::fs::symlink(outside.path(), repo.path().join("dir")).unwrap();
        assert!(matches!(
            resolve_jailed(repo.path(), "i.png", "icon"),
            Err(ManifestError::OutsideRepo { .. })
        ));
        assert!(matches!(
            resolve_jailed(repo.path(), "dir/secret.png", "icon"),
            Err(ManifestError::OutsideRepo { .. })
        ));
        // repo 内を指す symlink は可
        fs::write(repo.path().join("real.png"), b"x").unwrap();
        std::os::unix::fs::symlink(repo.path().join("real.png"), repo.path().join("alias.png"))
            .unwrap();
        assert!(resolve_jailed(repo.path(), "alias.png", "icon").is_ok());
    }
}
