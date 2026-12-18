//! Repo アイコン（`<repo_root>/.vp.kdl` の `icon` / `name`）の解決・キャッシュ・描画。
//!
//! - data: [`ResolvedRepoIcon`]（描画できる形に解決済みのアイコン）、[`RepoBadge`]（表示名の上書き + アイコン）
//! - calculations: [`icns_best_png`]（`.icns` から PNG チャンクを選ぶ）、[`appiconset_best`]（`Contents.json` から選ぶ）、
//!   `tree_is_monochrome`（usvg の木から SVG の単色を判定）、[`preset_icon`]（組み込みの slug 表）
//! - actions: [`resolve_icon`]（ファイルを読んで解決する）、[`RepoIconCache::badge`]（スロットル付きの再読込）
//! - 描画: [`render_repo_icon`]（Luau は [`super::repo_icon_luau`] の `gpui::canvas`）
//!
//! `.vp.kdl` の解析は `vp_paths::manifest` が単一正本。GUI は daemon を通さず自分で読むので、
//! アイコンの変更は daemon の再起動なしに反映される。
//!
//! 性能の規律: 描画のたびに fs に触らない。[`RepoIconCache`] は repo ごとに最後に確かめた時刻を持ち、
//! [`RECHECK_INTERVAL`] より短い間隔では `stat` もしない。再読込のための timer も持たない
//! （描画が起きた時にだけ確かめる = 静止時に frame を要求しない）。
//! ラスター画像とフルカラー SVG は読み込み時に一辺 [`RASTER_MAX_PX`] の PNG にする（1024px の app icon を
//! そのまま GPU に載せて 13px に縮めると、mipmap が無いので荒れる）。縦横が [`MAX_RASTER_SIDE_PX`] を超える
//! ラスターは decode せずに出さない。

use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use creo_ui_gpui::{CreoIcon, CreoIconName, CreoIconSize, logical_px};
use gpui::{AnyElement, Hsla, IntoElement, ObjectFit, Styled, StyledImage, img};
use vp_paths::manifest::{self, IconMode, IconSourceSpec, RepoManifest};

use super::repo_icon_luau::{
    IconPalette, IconRhythm, IconState, LuauIconCtx, LuauIconProgram, MAX_LUAU_SCRIPT_BYTES,
    render_luau_icon,
};
use crate::chat::user_icon::UserChatIcon;

/// 同じ repo の `.vp.kdl` / アセットを確かめ直す最短間隔。
pub const RECHECK_INTERVAL: Duration = Duration::from_millis(2500);
/// ラスター画像を縮小する一辺の上限（px）。表示は最大 ~13.5pt なので @2x でも 27px、余裕を見て 64。
pub const RASTER_MAX_PX: u32 = 64;
/// `.icns` / `*.appiconset` から選ぶ時の目標の一辺（px）。
const PICK_TARGET_PX: u32 = 64;
/// 読み込むアセットの上限（壊れた・巨大なファイルで UI を止めない）。
const MAX_ASSET_BYTES: u64 = 8 * 1024 * 1024;
/// decode するラスター画像の縦横の上限（px）。圧縮率の高い巨大画像（数百 KB で 1 億 pixel 超）で
/// 描画スレッドとメモリを止めないよう、decode の前に寸法だけを読んで弾く。
const MAX_RASTER_SIDE_PX: u32 = 4096;
/// `*.appiconset` の fallback で中を見るエントリ数の上限。
const APPICONSET_SCAN_MAX: usize = 64;
/// SVG の木のノード数の上限（`<use>` の展開を含む）。アイコンには十分で、描画と書き戻しの量を縛る。
const MAX_SVG_NODES: usize = 4096;
/// mask として gpui に渡す SVG 文字列の上限（gpui は描画のたびに bytes を複製してハッシュする）。
const MAX_MASK_SVG_BYTES: usize = 256 * 1024;

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

// ── data ─────────────────────────────────────────────────────────────────────────────────────

/// 描画できる形に解決した Repo アイコン。
#[derive(Clone)]
pub enum ResolvedRepoIcon {
    /// 色をそのまま描く画像（PNG / JPEG / フルカラー SVG / icns / appiconset）。
    Image(Arc<gpui::Image>),
    /// テーマ色で tint するアルファマスク SVG。
    Mask(Arc<[u8]>),
    /// テーマ色で tint する creo-ui 組み込みアイコン。
    Builtin(CreoIconName),
    /// sandbox の Luau VM が返す図形を `gpui::canvas` で描く手続き的アイコン。
    Luau(Arc<LuauIconProgram>),
}

impl std::fmt::Debug for ResolvedRepoIcon {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Image(i) => write!(f, "Image({:?}, {} bytes)", i.format(), i.bytes().len()),
            Self::Mask(b) => write!(f, "Mask({} bytes)", b.len()),
            Self::Builtin(n) => write!(f, "Builtin({n:?})"),
            Self::Luau(p) => write!(f, "Luau({p:?})"),
        }
    }
}

/// repo の表示に `.vp.kdl` が足すもの（表示名の上書きとアイコン）。どちらも無ければ従来の文字だけ。
#[derive(Debug, Clone, Default)]
pub struct RepoBadge {
    pub name: Option<String>,
    pub icon: Option<ResolvedRepoIcon>,
    /// `.vp.kdl` の Primary Atlas 指定（`creo_atlases.first()`）。単一 Atlas を要する文脈が使う。
    pub creo_atlas: Option<String>,
    /// `.vp.kdl` の所属 Atlas 指定列（先頭 = Primary）。Lanes `ATLASES` の複数枠表示が使う。
    pub creo_atlases: Vec<String>,
}

impl RepoBadge {
    /// 表示名。`.vp.kdl` の `name` があればそれ、無ければ従来の [`super::lanes_layers::display_repo_name`]。
    #[must_use]
    pub fn display_name(&self, repo_slug: &str) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| super::lanes_layers::display_repo_name(repo_slug))
    }
}

// ── calculations ─────────────────────────────────────────────────────────────────────────────

/// 一辺 `px` の候補が目標にどれだけ遠いか（小さいほど良い）。縮小で済む大きい方を、
/// 拡大になる小さい方より優先する。
fn pick_score(px: u32) -> u32 {
    if px >= PICK_TARGET_PX {
        px - PICK_TARGET_PX
    } else {
        (PICK_TARGET_PX - px) * 4
    }
}

/// `.icns` の chunk type → 一辺の px（PNG を入れうる近代の type だけ）。
fn icns_type_px(ty: &[u8; 4]) -> Option<u32> {
    Some(match ty {
        b"icp4" => 16,
        b"icp5" | b"ic11" => 32,
        b"icp6" | b"ic12" => 64,
        b"ic07" => 128,
        b"ic08" | b"ic13" => 256,
        b"ic09" | b"ic14" => 512,
        b"ic10" => 1024,
        _ => return None,
    })
}

/// `.icns` から UI 用に最適な PNG チャンクを取り出す（純 Rust、外部コマンドなし）。
///
/// PNG シグネチャを持つチャンクだけを候補にし、目標 [`PICK_TARGET_PX`] に近いものを選ぶ。
/// 旧形式（RLE の `is32` / `ICN#` 等、JPEG 2000）しか無い・壊れているときは `None`。
#[must_use]
pub fn icns_best_png(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 8 || &bytes[0..4] != b"icns" {
        return None;
    }
    let total = u32::from_be_bytes(bytes[4..8].try_into().ok()?) as usize;
    let end = total.min(bytes.len());
    let mut pos = 8usize;
    let mut best: Option<(u32, &[u8])> = None;
    while pos + 8 <= end {
        let ty: [u8; 4] = bytes[pos..pos + 4].try_into().ok()?;
        let len = u32::from_be_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
        if len < 8 || pos + len > end {
            break;
        }
        let data = &bytes[pos + 8..pos + len];
        if let Some(px) = icns_type_px(&ty)
            && data.starts_with(PNG_SIGNATURE)
        {
            let score = pick_score(px);
            if best.is_none_or(|(s, _)| score < s) {
                best = Some((score, data));
            }
        }
        pos += len;
    }
    best.map(|(_, d)| d.to_vec())
}

/// PNG の IHDR から幅を読む。
fn png_width(bytes: &[u8]) -> Option<u32> {
    if bytes.len() < 24 || !bytes.starts_with(PNG_SIGNATURE) || &bytes[12..16] != b"IHDR" {
        return None;
    }
    Some(u32::from_be_bytes(bytes[16..20].try_into().ok()?))
}

/// `Contents.json` の 1 項目（`size` = `"32x32"`、`scale` = `"2x"`）から一辺の px を出す。
fn appicon_entry_px(size: &str, scale: Option<&str>) -> Option<u32> {
    let w: f32 = size.split('x').next()?.trim().parse().ok()?;
    let s: f32 = scale
        .map(|s| s.trim().trim_end_matches('x').parse().unwrap_or(1.0))
        .unwrap_or(1.0);
    let px = (w * s).round();
    (px > 0.0).then_some(px as u32)
}

/// `*.appiconset` の `Contents.json` から目標に近い PNG のファイル名を選ぶ（calculation）。
#[must_use]
pub fn appiconset_best(contents_json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(contents_json).ok()?;
    let mut best: Option<(u32, String)> = None;
    for img in v.get("images")?.as_array()? {
        let Some(filename) = img.get("filename").and_then(|f| f.as_str()) else {
            continue;
        };
        if !filename.to_ascii_lowercase().ends_with(".png") {
            continue;
        }
        let Some(px) = img
            .get("size")
            .and_then(|s| s.as_str())
            .and_then(|s| appicon_entry_px(s, img.get("scale").and_then(|x| x.as_str())))
        else {
            continue;
        };
        let score = pick_score(px);
        if best.as_ref().is_none_or(|(s, _)| score < *s) {
            best = Some((score, filename.to_string()));
        }
    }
    best.map(|(_, f)| f)
}

/// 信頼できない SVG を一度だけ parse する（[`untrusted_svg_options`]）。単色の判定・mask の書き直し・
/// カラーのラスタライズはすべてこの木から行い、SVG の文字列を自前で走査しない（判定を usvg に揃え、
/// 手書きの文字列走査で計算量や解釈がずれる、を避ける）。
///
/// 描いてよい構造を先に決める（allowlist）。危ない要素を 1 つずつ禁止する形は、usvg / resvg の増幅
/// （svgz の展開、pattern のタイル確保、`<use>` の展開）を後追いで塞ぎ続けることになるため:
/// - gzip（svgz）は受けない（展開に上限が無く、8MiB の上限が圧縮後にしか効かない）
/// - pattern・filter・clip-path・mask を含む木は描かない（pattern はタイルを rect × scale で確保し上限が無い。
///   clip-path / mask は参照する group の数 × 中身で描画量を掛け算に増やす）
/// - ノード数は [`MAX_SVG_NODES`] まで（`<use>` の展開で膨らんだ木を描かない）
fn parse_untrusted_svg(svg: &[u8]) -> Option<resvg::usvg::Tree> {
    if svg.starts_with(&[0x1f, 0x8b]) {
        tracing::warn!("repo icon: 圧縮された SVG（svgz）は出さない");
        return None;
    }
    let tree = resvg::usvg::Tree::from_data(svg, &untrusted_svg_options()).ok()?;
    // clip path / mask は「参照する group の数 × 中身」で描画の仕事量を掛け算に増やし、usvg の一覧
    // （clip_paths / masks）は 2 段目までしか集めないのでノード数でも縛れない。アイコンには要らないので描かない。
    // 1 段目が一覧に載るので、何段つないでも一覧が空でなくなる
    if !tree.patterns().is_empty()
        || !tree.filters().is_empty()
        || !tree.clip_paths().is_empty()
        || !tree.masks().is_empty()
    {
        tracing::warn!("repo icon: pattern / filter / clip-path / mask を含む SVG は出さない");
        return None;
    }
    if svg_node_count_exceeds(&tree, MAX_SVG_NODES) {
        tracing::warn!("repo icon: SVG のノードが多すぎるので出さない（上限 {MAX_SVG_NODES}）");
        return None;
    }
    Some(tree)
}

/// 木（clip path・mask の中身を含む）のノード数が `limit` を超えるか。超えた時点で打ち切る。
fn svg_node_count_exceeds(tree: &resvg::usvg::Tree, limit: usize) -> bool {
    use resvg::usvg::Node;
    let mut stack: Vec<&resvg::usvg::Group> = vec![tree.root()];
    stack.extend(tree.clip_paths().iter().map(|c| c.root()));
    stack.extend(tree.masks().iter().map(|m| m.root()));
    let mut count = 0usize;
    while let Some(group) = stack.pop() {
        for node in group.children() {
            count += 1;
            if count > limit {
                return true;
            }
            match node {
                Node::Group(g) => stack.push(g),
                Node::Text(t) => stack.push(t.flattened()),
                Node::Path(_) | Node::Image(_) => {}
            }
        }
    }
    false
}

/// SVG（usvg の木）が単色（テーマ色で tint してよい）か。
///
/// グラデーションがあれば多色（pattern・filter は [`parse_untrusted_svg`] で弾くので、ここの分岐は保険）。
/// 塗り / 線の色を集め、2 色目が見つかった時点で
/// 多色と決める（木の大きさに対して線形）。`currentColor` は usvg が解決済みの色として現れる。
#[must_use]
fn tree_is_monochrome(tree: &resvg::usvg::Tree) -> bool {
    use resvg::usvg::{Node, Paint};
    let mut first: Option<resvg::usvg::Color> = None;
    // 深い入れ子でも stack を溢れさせないよう、再帰でなく明示的な stack で辿る
    let mut stack: Vec<&resvg::usvg::Group> = vec![tree.root()];
    while let Some(group) = stack.pop() {
        if !group.filters().is_empty() {
            return false;
        }
        for node in group.children() {
            match node {
                Node::Group(g) => stack.push(g),
                Node::Text(t) => stack.push(t.flattened()),
                // href を解決しない設定なので画像は木に現れない（現れたら色を持つものとして多色に倒す）
                Node::Image(_) => return false,
                Node::Path(path) => {
                    let paints = path
                        .fill()
                        .map(|f| f.paint())
                        .into_iter()
                        .chain(path.stroke().map(|s| s.paint()));
                    for paint in paints {
                        match paint {
                            Paint::Color(c) => match first {
                                None => first = Some(*c),
                                Some(f) if f != *c => return false,
                                Some(_) => {}
                            },
                            Paint::LinearGradient(_)
                            | Paint::RadialGradient(_)
                            | Paint::Pattern(_) => return false,
                        }
                    }
                }
            }
        }
    }
    true
}

/// 組み込みアイコンの slug 表（`icon preset="…"`）。Chat のユーザーアイコンのプリセットも同じ slug で使える。
#[must_use]
pub fn preset_icon(slug: &str) -> Option<ResolvedRepoIcon> {
    if let Some(user) = UserChatIcon::from_slug(slug) {
        return Some(match (user.custom_svg(), user.builtin()) {
            (Some(svg), _) => ResolvedRepoIcon::Mask(svg),
            (None, Some(name)) => ResolvedRepoIcon::Builtin(name),
            (None, None) => return None,
        });
    }
    let name = match slug.trim().to_ascii_lowercase().as_str() {
        "folder" => CreoIconName::Folder,
        "code" => CreoIconName::Code,
        "globe" => CreoIconName::Globe,
        "git-branch" => CreoIconName::GitBranch,
        "cpu" => CreoIconName::Cpu,
        "flask" => CreoIconName::Flask,
        "wrench" => CreoIconName::Wrench,
        "star" => CreoIconName::Star,
        "browser" => CreoIconName::Browser,
        "robot" => CreoIconName::Robot,
        "piano-keys" => CreoIconName::PianoKeys,
        "devices" => CreoIconName::Devices,
        "file-text" => CreoIconName::FileText,
        "envelope" => CreoIconName::Envelope,
        "gear" => CreoIconName::Gear,
        "chat" => CreoIconName::Chat,
        "tree" => CreoIconName::TreeStructure,
        _ => return None,
    };
    Some(ResolvedRepoIcon::Builtin(name))
}

/// PNG / JPEG を一辺 [`RASTER_MAX_PX`] 以下に縮めて PNG で返す。一辺が上限以下の PNG は元の bytes のまま（JPEG は小さくても PNG に変換する）。
fn downscale_raster(bytes: &[u8], format: image::ImageFormat) -> Option<Vec<u8>> {
    let (w, h) = image::ImageReader::with_format(Cursor::new(bytes), format)
        .into_dimensions()
        .ok()?;
    if w == 0 || h == 0 || w > MAX_RASTER_SIDE_PX || h > MAX_RASTER_SIDE_PX {
        tracing::warn!(
            "repo icon: {w}x{h} は大きすぎるので出さない（上限 {MAX_RASTER_SIDE_PX}px）"
        );
        return None;
    }
    let decoded = image::load_from_memory_with_format(bytes, format).ok()?;
    if decoded.width() <= RASTER_MAX_PX
        && decoded.height() <= RASTER_MAX_PX
        && format == image::ImageFormat::Png
    {
        return Some(bytes.to_vec());
    }
    let scaled = if decoded.width() > RASTER_MAX_PX || decoded.height() > RASTER_MAX_PX {
        decoded.resize(
            RASTER_MAX_PX,
            RASTER_MAX_PX,
            image::imageops::FilterType::CatmullRom,
        )
    } else {
        decoded
    };
    let mut out = Vec::new();
    scaled
        .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some(out)
}

/// 信頼できない SVG を読むための usvg の設定。`<image href>` / `<feImage>` の参照を一切解決しない。
///
/// usvg の既定の resolver は href を file path とみなして `fs::read` する（path-jail の外、`/dev/zero` なら
/// 読み込みが終わらない）。Repo アイコンに埋め込み画像は要らないので、data URI も含めてすべて捨てる。
fn untrusted_svg_options() -> resvg::usvg::Options<'static> {
    use resvg::usvg;
    usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..usvg::Options::default()
    }
}

/// mask として gpui に渡す SVG（外部参照を落とした木を usvg の writer で書き戻したもの）。
///
/// gpui の `svg()` は自分の usvg 設定（既定の resolver）で parse し直すので、元の bytes ではなく
/// [`untrusted_svg_options`] で parse 済みの木から書き戻した文字列を渡す。
fn mask_svg_from_tree(tree: &resvg::usvg::Tree) -> String {
    tree.to_string(&resvg::usvg::WriteOptions::default())
}

/// フルカラー SVG（usvg の木）を一辺 [`RASTER_MAX_PX`] に収まるよう縦横比を保って PNG に描く。
///
/// gpui の `Image`（SVG）は SVG 自身の大きさ × 1.0 で描くので、`width="1024"` なら 1024px の texture を
/// 13pt に縮めて荒れ、`width="16"` なら引き伸ばしてぼやける。ここで表示に見合う大きさに揃える。
fn rasterize_svg_tree(tree: &resvg::usvg::Tree) -> Option<Vec<u8>> {
    use resvg::tiny_skia;
    let size = tree.size();
    let (sw, sh) = (size.width(), size.height());
    if !(sw > 0.0 && sh > 0.0) {
        return None;
    }
    let scale = RASTER_MAX_PX as f32 / sw.max(sh);
    let w = ((sw * scale).round() as u32).clamp(1, RASTER_MAX_PX);
    let h = ((sh * scale).round() as u32).clamp(1, RASTER_MAX_PX);
    let mut pixmap = tiny_skia::Pixmap::new(w, h)?;
    resvg::render(
        tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    // tiny-skia は premultiplied alpha。PNG は straight alpha なので戻してから書く
    let rgba: Vec<u8> = pixmap
        .pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect();
    let img = image::RgbaImage::from_raw(w, h, rgba)?;
    let mut out = Vec::new();
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .ok()?;
    Some(out)
}

fn raster_icon(bytes: &[u8], format: image::ImageFormat) -> Option<ResolvedRepoIcon> {
    let png = downscale_raster(bytes, format)?;
    Some(ResolvedRepoIcon::Image(Arc::new(gpui::Image::from_bytes(
        gpui::ImageFormat::Png,
        png,
    ))))
}

// ── actions ──────────────────────────────────────────────────────────────────────────────────

fn read_capped(path: &Path, cap: u64) -> Option<Vec<u8>> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > cap {
        return None;
    }
    // 確認の後に伸びたファイルでも上限 + 1 byte までしか読まない
    let mut out = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(fs::File::open(path).ok()?, cap + 1),
        &mut out,
    )
    .ok()?;
    (out.len() as u64 <= cap).then_some(out)
}

fn read_jailed(repo_root: &Path, rel: &str) -> Option<Vec<u8>> {
    read_jailed_capped(repo_root, rel, MAX_ASSET_BYTES)
}

fn read_jailed_capped(repo_root: &Path, rel: &str, cap: u64) -> Option<Vec<u8>> {
    match manifest::resolve_jailed(repo_root, rel, "icon") {
        Ok(path) => read_capped(&path, cap),
        Err(e) => {
            tracing::warn!("{e} ({})", repo_root.display());
            None
        }
    }
}

/// `.luau` を path-jail を通して読み（上限 [`MAX_LUAU_SCRIPT_BYTES`]）、sandbox の VM で評価する。
fn luau_icon(repo_root: &Path, rel: &str) -> Option<ResolvedRepoIcon> {
    let Some(bytes) = read_jailed_capped(repo_root, rel, MAX_LUAU_SCRIPT_BYTES as u64) else {
        tracing::warn!(
            "repo icon: {rel} を読めない（無い・大きすぎる（上限 {MAX_LUAU_SCRIPT_BYTES} bytes）・repo の外）"
        );
        return None;
    };
    let Ok(source) = String::from_utf8(bytes) else {
        tracing::warn!("repo icon: {rel} が UTF-8 でない");
        return None;
    };
    match LuauIconProgram::compile(rel, &source) {
        Ok(p) => Some(ResolvedRepoIcon::Luau(Arc::new(p))),
        Err(e) => {
            tracing::warn!("repo icon: {rel}: {e}");
            None
        }
    }
}

/// `*.appiconset` の中から最適な PNG を読む。`Contents.json` が無い・合わない時は実ファイルの幅で選ぶ。
fn read_appiconset(repo_root: &Path, set_rel: &str) -> Option<Vec<u8>> {
    let from_contents = read_jailed(repo_root, &format!("{set_rel}/Contents.json"))
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| appiconset_best(&s))
        .filter(|f| manifest::validate_relative_path(f).is_ok() && !f.contains(['/', '\\']))
        .and_then(|f| read_jailed(repo_root, &format!("{set_rel}/{f}")));
    if from_contents.is_some() {
        return from_contents;
    }
    // fallback: 実ファイルの PNG の幅で選ぶ。幅は先頭 24 bytes（IHDR）だけ読み、本体は選んだ 1 枚だけ読む。
    // 見る数にも上限を付ける（何百枚も並べた appiconset で描画を止めない）
    let dir = manifest::resolve_jailed(repo_root, set_rel, "icon").ok()?;
    let mut best: Option<(u32, String)> = None;
    for entry in fs::read_dir(dir).ok()?.flatten().take(APPICONSET_SCAN_MAX) {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.to_ascii_lowercase().ends_with(".png") {
            continue;
        }
        let rel = format!("{set_rel}/{name}");
        let Ok(path) = manifest::resolve_jailed(repo_root, &rel, "icon") else {
            continue;
        };
        let Some(w) = read_png_header_width(&path) else {
            continue;
        };
        let score = pick_score(w);
        if best.as_ref().is_none_or(|(s, _)| score < *s) {
            best = Some((score, rel));
        }
    }
    best.and_then(|(_, rel)| read_jailed(repo_root, &rel))
}

/// 通常ファイルの先頭 24 bytes だけを読んで PNG の幅を返す。
fn read_png_header_width(path: &Path) -> Option<u32> {
    use std::io::Read;
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut head = [0u8; 24];
    fs::File::open(path).ok()?.read_exact(&mut head).ok()?;
    png_width(&head)
}

/// `icon` の指定を描画できる形に解決する。読めない・壊れているなら `None`。
#[must_use]
pub fn resolve_icon(repo_root: &Path, spec: &IconSourceSpec) -> Option<ResolvedRepoIcon> {
    match spec {
        IconSourceSpec::Preset { slug } => preset_icon(slug),
        IconSourceSpec::Luau { path } => luau_icon(repo_root, path),
        IconSourceSpec::Png { path } => {
            raster_icon(&read_jailed(repo_root, path)?, image::ImageFormat::Png)
        }
        IconSourceSpec::Jpeg { path } => {
            raster_icon(&read_jailed(repo_root, path)?, image::ImageFormat::Jpeg)
        }
        IconSourceSpec::Icns { path } => {
            let png = icns_best_png(&read_jailed(repo_root, path)?)?;
            raster_icon(&png, image::ImageFormat::Png)
        }
        IconSourceSpec::AppIconSet { path } => {
            raster_icon(&read_appiconset(repo_root, path)?, image::ImageFormat::Png)
        }
        IconSourceSpec::Svg { path, mode } => {
            let tree = parse_untrusted_svg(&read_jailed(repo_root, path)?)?;
            // 描くものが残らない SVG（画像だけ・フォントの無い text だけ）は、見えない空白を作らず文字だけにする
            if !tree.root().has_children() {
                return None;
            }
            let as_mask = match mode {
                IconMode::Mask => true,
                IconMode::Color => false,
                IconMode::Auto => tree_is_monochrome(&tree),
            };
            if as_mask {
                let svg = mask_svg_from_tree(&tree);
                if svg.len() > MAX_MASK_SVG_BYTES {
                    tracing::warn!("repo icon: mask の SVG が大きすぎるので出さない");
                    return None;
                }
                Some(ResolvedRepoIcon::Mask(Arc::from(svg.into_bytes())))
            } else {
                let png = rasterize_svg_tree(&tree)?;
                Some(ResolvedRepoIcon::Image(Arc::new(gpui::Image::from_bytes(
                    gpui::ImageFormat::Png,
                    png,
                ))))
            }
        }
    }
}

fn mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// 変化を見張るアセット。`.vp.kdl` に書かれた repo 内の path そのもの（読み込み時に実在しなくてよい）。
#[derive(Debug, Clone)]
struct AssetWatch {
    path: PathBuf,
    /// `*.appiconset` なら中のエントリの mtime も見る。
    scan_children: bool,
}

/// アセットの変化を見る mtime（calculation に近い action。stat だけで中身は読まない）。
///
/// - path 自身は `symlink_metadata` で見る（symlink を辿らない。作成・削除・symlink の付け替えを拾い、
///   repo の外の実体を stat しない）
/// - `*.appiconset` が本物のディレクトリなら、中のエントリ（これも辿らない）の最新 mtime を含める
///   （同じ名前で PNG を上書きしてもディレクトリの mtime は変わらないため）。見るのは
///   [`APPICONSET_SCAN_MAX`] 件まで
/// - 無ければ `None`（後で作られれば `Some` に変わるので読み直しが起きる）
fn asset_mtime(watch: &AssetWatch) -> Option<SystemTime> {
    let meta = fs::symlink_metadata(&watch.path).ok()?;
    let own = meta.modified().ok()?;
    if !watch.scan_children || !meta.is_dir() {
        return Some(own);
    }
    let newest_child = fs::read_dir(&watch.path)
        .ok()?
        .flatten()
        .take(APPICONSET_SCAN_MAX)
        .filter_map(|e| {
            fs::symlink_metadata(e.path())
                .and_then(|m| m.modified())
                .ok()
        })
        .max();
    Some(newest_child.map_or(own, |c| c.max(own)))
}

/// 変化を見る指紋（`.vp.kdl` とアセットの mtime）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Fingerprint {
    manifest: Option<SystemTime>,
    asset: Option<SystemTime>,
}

#[derive(Debug)]
struct Entry {
    badge: RepoBadge,
    checked_at: Instant,
    fingerprint: Fingerprint,
    /// 変化を見張るアセット（`icon` が path を持つ時）。
    asset: Option<AssetWatch>,
}

/// repo ごとの [`RepoBadge`] のキャッシュ。`VpShell` が 1 つ持つ。
#[derive(Debug, Default)]
pub struct RepoIconCache {
    entries: HashMap<String, Entry>,
    /// 実際に `.vp.kdl` を読み直した回数（テストでスロットルを確かめる）。
    loads: u64,
}

impl RepoIconCache {
    /// repo の [`RepoBadge`]。前回の確認から [`RECHECK_INTERVAL`] 未満ならキャッシュをそのまま返し、
    /// fs には触らない。過ぎていれば mtime を見て、変わった時だけ読み直す。
    pub fn badge(&mut self, repo_path: &str, now: Instant) -> RepoBadge {
        if repo_path.is_empty() {
            return RepoBadge::default();
        }
        if let Some(e) = self.entries.get(repo_path)
            && now.saturating_duration_since(e.checked_at) < RECHECK_INTERVAL
        {
            return e.badge.clone();
        }
        let root = Path::new(repo_path);
        let manifest_mtime = mtime(&manifest::manifest_path(root));
        if let Some(e) = self.entries.get_mut(repo_path) {
            let current = Fingerprint {
                manifest: manifest_mtime,
                asset: e.asset.as_ref().and_then(asset_mtime),
            };
            if current == e.fingerprint {
                e.checked_at = now;
                return e.badge.clone();
            }
        }
        let entry = self.load(root, manifest_mtime, now);
        let badge = entry.badge.clone();
        self.entries.insert(repo_path.to_string(), entry);
        badge
    }

    fn load(&mut self, root: &Path, manifest_mtime: Option<SystemTime>, now: Instant) -> Entry {
        self.loads += 1;
        let parsed: Option<RepoManifest> = if manifest_mtime.is_some() {
            manifest::load_manifest_lenient(root)
        } else {
            None
        };
        let (name, icon, creo_atlases, asset) = match parsed {
            Some(m) => {
                // 見張る先は `.vp.kdl` に書かれた path そのもの。実在しなくても見張る（後から作られたアイコンを
                // 拾う）。中身を読むのは resolve_icon（path-jail を通す）だけ
                let asset = m.icon.as_ref().and_then(|spec| {
                    spec.path().map(|p| AssetWatch {
                        path: root.join(p),
                        scan_children: matches!(spec, IconSourceSpec::AppIconSet { .. }),
                    })
                });
                let icon = m.icon.as_ref().and_then(|spec| resolve_icon(root, spec));
                let creo_atlases = vp_paths::atlas_list::normalize_atlas_list(&m.creo_atlases);
                (m.name, icon, creo_atlases, asset)
            }
            None => (None, None, Vec::new(), None),
        };
        Entry {
            fingerprint: Fingerprint {
                manifest: manifest_mtime,
                asset: asset.as_ref().and_then(asset_mtime),
            },
            badge: RepoBadge {
                name,
                icon,
                creo_atlas: creo_atlases.first().cloned(),
                creo_atlases,
            },
            checked_at: now,
            asset,
        }
    }
}

impl super::VpShell {
    /// repo の [`RepoBadge`]（`.vp.kdl` の表示名・アイコン）。fs への確認は [`RECHECK_INTERVAL`] ごと。
    pub(crate) fn repo_badge(&self, repo_path: &str) -> RepoBadge {
        self.repo_icons
            .borrow_mut()
            .badge(repo_path, Instant::now())
    }
}

// ── 描画 ─────────────────────────────────────────────────────────────────────────────────────

/// アイコンの一辺（pt）の下限・基準値。図（Repo が主役の行）/ 地（Repo が添え物の行）/ Workspace ヘッダ。
pub const REPO_ICON_FIGURE_PX: f32 = 13.5;
pub const REPO_ICON_GROUND_PX: f32 = 11.0;
pub const REPO_ICON_WORKSPACE_PX: f32 = 11.5;

/// アイコンを描く場所の文脈。Luau アイコンの `render(ctx)` に渡す状態と、名前付きの色の実体。
///
/// 画像・mask・組み込みのアイコンは使わない（tint だけで描く）。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RepoIconCtx {
    pub luau: LuauIconCtx,
    pub palette: IconPalette,
}

impl RepoIconCtx {
    /// `theme` から dark / light と色を取り、Repo の状態を添える。`rhythm` は `vp-rhythm` が動いている時
    /// だけ [`IconRhythm::sample`] で取り、それ以外は [`IconRhythm::STILL`] を渡す。
    #[must_use]
    pub fn new(
        theme: &creo_ui_gpui::CreoTheme,
        state: IconState,
        sub_count: usize,
        active: bool,
        rhythm: IconRhythm,
    ) -> Self {
        let dark = creo_ui_gpui::CreoThemeId::from_id(theme.id).is_none_or(|id| id.is_dark());
        Self {
            luau: LuauIconCtx {
                state,
                sub_count: u32::try_from(sub_count).unwrap_or(u32::MAX),
                active,
                dark,
                rhythm: if state == IconState::Paused {
                    IconRhythm::STILL
                } else {
                    rhythm
                },
            },
            palette: IconPalette::from_theme(theme),
        }
    }
}

/// 稼働の状態（[`super::ambient_path::AmbientFlowActivity`]）→ アイコンの状態と拍。
///
/// 拍は `activity` がフレームを要求する時（稼働中・応答待ちで reduced motion でない）だけ取る。
/// アイコン自身はフレームを要求しないので、拍が進むのはその部品が要求したフレームに相乗りした時だけ。
#[must_use]
pub(crate) fn icon_state_from_activity(
    activity: super::ambient_path::AmbientFlowActivity,
    tuning: super::ambient_path::AmbientTuning,
) -> (IconState, IconRhythm) {
    use super::ambient_path::AmbientFlowActivity as A;
    let state = match activity {
        A::NeedsYou => IconState::NeedsYou,
        A::Active => IconState::Working,
        A::Calm | A::Focused => IconState::Idle,
    };
    let rhythm = IconRhythm::sample(
        activity.animates(tuning),
        super::ambient_path::ambient_elapsed_secs(),
        super::ambient_path::safe_bpm(tuning.bpm),
    );
    (state, rhythm)
}

/// [`RepoBadge`] にアイコンがあれば描いた要素（無ければ `None` = 何も出さない。Luau が何も返さない・
/// 失敗した時も `None`）。
#[must_use]
pub fn repo_icon_element(
    badge: &RepoBadge,
    size_px: f32,
    tint: impl Into<Hsla>,
    ctx: &RepoIconCtx,
) -> Option<AnyElement> {
    badge
        .icon
        .as_ref()
        .and_then(|icon| render_repo_icon(icon, size_px, tint.into(), ctx))
}

/// Repo 名の直前に置くアイコン。mask / 組み込み / Luau は `tint` で塗り、画像は `tint` のアルファを
/// 不透明度に使う（消灯・非選択の行で画像だけが明るく浮かないように）。
#[must_use]
pub fn render_repo_icon(
    icon: &ResolvedRepoIcon,
    size_px: f32,
    tint: Hsla,
    ctx: &RepoIconCtx,
) -> Option<AnyElement> {
    let size = logical_px(size_px);
    Some(match icon {
        ResolvedRepoIcon::Image(image) => img(Arc::clone(image))
            .size(size)
            .flex_shrink_0()
            .object_fit(ObjectFit::Contain)
            .rounded(logical_px(size_px * 0.22))
            .opacity(tint.a)
            .into_any_element(),
        ResolvedRepoIcon::Mask(bytes) => CreoIcon::from_svg_bytes(Arc::clone(bytes))
            .size(CreoIconSize::Custom(size))
            .color(tint)
            .into_any_element(),
        ResolvedRepoIcon::Builtin(name) => CreoIcon::new(*name)
            .size(CreoIconSize::Custom(size))
            .color(tint)
            .into_any_element(),
        ResolvedRepoIcon::Luau(program) => {
            return render_luau_icon(program, size_px, tint, &ctx.luau, ctx.palette);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([10, 20, 30, 255]));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    fn tiny_jpeg(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbImage::from_pixel(w, h, image::Rgb([200, 10, 10]));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Jpeg)
            .unwrap();
        out
    }

    fn icns(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (ty, data) in chunks {
            body.extend_from_slice(*ty);
            body.extend_from_slice(&((data.len() + 8) as u32).to_be_bytes());
            body.extend_from_slice(data);
        }
        let mut out = b"icns".to_vec();
        out.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
        out.extend(body);
        out
    }

    fn decode_with_gpui(format: gpui::ImageFormat, bytes: Vec<u8>) -> (u32, u32) {
        let image = gpui::Image::from_bytes(format, bytes);
        let data = image
            .to_image_data(gpui::SvgRenderer::new(Arc::new(())))
            .expect("gpui が decode できる");
        let size = data.size(0);
        (size.width.0 as u32, size.height.0 as u32)
    }

    #[test]
    fn gpui_decodes_png_jpeg_and_svg() {
        assert_eq!(
            decode_with_gpui(gpui::ImageFormat::Png, tiny_png(5, 3)),
            (5, 3)
        );
        assert_eq!(
            decode_with_gpui(gpui::ImageFormat::Jpeg, tiny_jpeg(8, 4)),
            (8, 4)
        );
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="12" height="12" viewBox="0 0 12 12"><rect width="12" height="12" fill="#ff0000"/></svg>"##;
        let (w, h) = decode_with_gpui(gpui::ImageFormat::Svg, svg.to_vec());
        assert!(w > 0 && h > 0);
    }

    #[test]
    fn raster_icons_are_downscaled_to_png() {
        for (bytes, fmt) in [
            (tiny_png(1024, 512), image::ImageFormat::Png),
            (tiny_jpeg(300, 300), image::ImageFormat::Jpeg),
        ] {
            let Some(ResolvedRepoIcon::Image(img)) = raster_icon(&bytes, fmt) else {
                panic!("raster を Image に解決する");
            };
            assert_eq!(img.format(), gpui::ImageFormat::Png);
            let (w, h) = decode_with_gpui(gpui::ImageFormat::Png, img.bytes().to_vec());
            assert!(w <= RASTER_MAX_PX && h <= RASTER_MAX_PX, "{w}x{h}");
            assert_eq!(w, RASTER_MAX_PX, "長辺を上限に揃える");
        }
        let small = tiny_png(16, 16);
        let Some(ResolvedRepoIcon::Image(img)) = raster_icon(&small, image::ImageFormat::Png)
        else {
            panic!()
        };
        assert_eq!(img.bytes(), small.as_slice(), "小さい PNG はそのまま");
        assert!(raster_icon(b"not an image", image::ImageFormat::Png).is_none());
    }

    #[test]
    fn oversized_raster_is_refused_before_decode() {
        // 単色の巨大 PNG は圧縮後が小さく、ファイルサイズの上限をすり抜ける
        let huge = tiny_png(MAX_RASTER_SIDE_PX + 1, 1);
        assert!(raster_icon(&huge, image::ImageFormat::Png).is_none());
        let edge = tiny_png(MAX_RASTER_SIDE_PX, 1);
        assert!(raster_icon(&edge, image::ImageFormat::Png).is_some());
    }

    #[test]
    fn color_svg_is_rasterized_to_display_size() {
        for (w, h) in [(1024, 512), (16, 16)] {
            let svg = format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}"><rect width="{w}" height="{h}" fill="#f00"/><rect width="1" height="1" fill="#00f"/></svg>"##
            );
            let png =
                rasterize_svg_tree(&parse_untrusted_svg(svg.as_bytes()).expect("parse できる"))
                    .expect("描ける");
            let (pw, ph) = decode_with_gpui(gpui::ImageFormat::Png, png);
            assert_eq!(
                pw.max(ph),
                RASTER_MAX_PX,
                "{w}x{h} は長辺を {RASTER_MAX_PX}px に揃える"
            );
            assert_eq!(pw * h, ph * w, "縦横比を保つ");
        }
        assert!(parse_untrusted_svg(b"<not svg").is_none());
    }

    #[test]
    fn icns_picks_png_chunk_nearest_64() {
        let p16 = tiny_png(16, 16);
        let p64 = tiny_png(64, 64);
        let p1024 = tiny_png(2, 2); // 中身の寸法ではなく chunk type で選ぶ
        let file = icns(&[
            (b"icp4", p16.clone()),
            (b"ic10", p1024.clone()),
            (b"ic12", p64.clone()),
            (b"is32", vec![1, 2, 3]),
        ]);
        assert_eq!(icns_best_png(&file), Some(p64));
        // 64 が無ければ縮小で済む大きい方（128）を、拡大になる 32 より優先
        let p128 = tiny_png(3, 3);
        let file = icns(&[(b"icp5", tiny_png(1, 1)), (b"ic07", p128.clone())]);
        assert_eq!(icns_best_png(&file), Some(p128));
    }

    #[test]
    fn icns_with_only_legacy_or_broken_chunks_is_none() {
        assert_eq!(
            icns_best_png(&icns(&[(b"is32", vec![0; 20]), (b"ICN#", vec![0; 8])])),
            None
        );
        // PNG を名乗る type でも中身が JPEG 2000 等なら候補にしない
        assert_eq!(icns_best_png(&icns(&[(b"ic09", vec![0, 0, 0, 12])])), None);
        assert_eq!(icns_best_png(b"nope"), None);
        assert_eq!(icns_best_png(b""), None);
        // 長さが嘘のチャンクで panic しない
        let mut bad = icns(&[(b"ic12", tiny_png(1, 1))]);
        bad[12..16].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(icns_best_png(&bad), None);
        let mut bad = icns(&[(b"ic12", tiny_png(1, 1))]);
        bad.truncate(20);
        assert_eq!(icns_best_png(&bad), None);
    }

    #[test]
    fn appiconset_contents_picks_nearest_64() {
        let json = r#"{"images":[
            {"filename":"16.png","size":"16x16","scale":"1x"},
            {"filename":"32@2x.png","size":"32x32","scale":"2x"},
            {"filename":"512@2x.png","size":"512x512","scale":"2x"},
            {"size":"128x128","scale":"1x"},
            {"filename":"x.pdf","size":"64x64","scale":"1x"}
        ]}"#;
        assert_eq!(appiconset_best(json).as_deref(), Some("32@2x.png"));
        assert_eq!(
            appiconset_best(r#"{"images":[{"filename":"a.png","size":"16x16"},{"filename":"b.png","size":"128x128"}]}"#)
                .as_deref(),
            Some("b.png")
        );
        assert_eq!(appiconset_best("{}"), None);
        assert_eq!(appiconset_best("broken"), None);
    }

    #[test]
    fn appiconset_dir_falls_back_to_png_widths_and_respects_jail() {
        let repo = tempfile::tempdir().unwrap();
        let set = repo.path().join("App.appiconset");
        fs::create_dir_all(&set).unwrap();
        fs::write(set.join("a.png"), tiny_png(16, 16)).unwrap();
        fs::write(set.join("b.png"), tiny_png(70, 70)).unwrap();
        let got = read_appiconset(repo.path(), "App.appiconset").unwrap();
        assert_eq!(png_width(&got), Some(70));
        // Contents.json が repo の外を指す filename を書いても読まない
        fs::write(
            set.join("Contents.json"),
            r#"{"images":[{"filename":"../../evil.png","size":"64x64"}]}"#,
        )
        .unwrap();
        let got = read_appiconset(repo.path(), "App.appiconset").unwrap();
        assert_eq!(
            png_width(&got),
            Some(70),
            "不正な filename は捨てて実ファイルから選ぶ"
        );
        let spec = IconSourceSpec::AppIconSet {
            path: "App.appiconset".into(),
        };
        assert!(matches!(
            resolve_icon(repo.path(), &spec),
            Some(ResolvedRepoIcon::Image(_))
        ));
    }

    fn mono(body: &str) -> bool {
        let svg =
            format!(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 8 8">{body}</svg>"#);
        tree_is_monochrome(&parse_untrusted_svg(svg.as_bytes()).expect("parse できる"))
    }

    #[test]
    fn svg_mode_auto_detection() {
        assert!(mono(r#"<path d="M0 0h4v4z"/>"#), "fill 未指定（既定の黒）");
        assert!(mono(
            r##"<g fill="#000000"><path fill="#000000" d="M0 0h4v4z"/></g>"##
        ));
        assert!(mono(
            r#"<path fill="currentColor" stroke="none" d="M0 0h4v4z"/>"#
        ));
        assert!(mono(
            r#"<path style="fill:#fff;stroke:none" d="M0 0h4v4z"/>"#
        ));
        assert!(
            mono(r##"<path fill="#f00" d="M0 0h4v4z"/><path fill="red" d="M4 4h4v4z"/>"##),
            "同じ色の別表記"
        );
        assert!(!mono(
            r##"<path fill="#f00" d="M0 0h4v4z"/><path fill="#0f0" d="M4 4h4v4z"/>"##
        ));
        assert!(!mono(
            r##"<defs><linearGradient id="g"><stop offset="0" stop-color="#f00"/><stop offset="1" stop-color="#00f"/></linearGradient></defs><path fill="url(#g)" d="M0 0h4v4z"/>"##
        ));
        assert!(!mono(
            r##"<path fill="#000" stroke="#f00" d="M0 0h4v4z"/>"##
        ));
        assert!(
            !mono(
                r##"<g><g><g><path fill="#000" d="M0 0h4v4z"/></g></g><path fill="#00f" d="M4 4h4v4z"/></g>"##
            ),
            "入れ子の中の 2 色目も見る"
        );
    }

    #[test]
    fn many_colors_stop_at_the_second_color() {
        // 色が何千種類あっても 2 色目で打ち切る（文字列を自前で走査しない。ノード数の上限 4096 の内側で見る）
        let body: String = (0..4_000)
            .map(|i| format!(r##"<path fill="#{:06x}" d="M0 0h1v1z"/>"##, i))
            .collect();
        assert!(!mono(&body));
    }

    #[test]
    fn mask_svg_is_rewritten_from_the_parsed_tree() {
        let tree = parse_untrusted_svg(
            br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 8 8"><path fill="currentColor" d="M0 0h4v4z"/></svg>"#,
        )
        .unwrap();
        let out = mask_svg_from_tree(&tree);
        assert!(!out.to_ascii_lowercase().contains("currentcolor"), "{out}");
        assert!(out.contains("<path"), "{out}");
    }

    #[test]
    fn svg_resolves_by_mode() {
        let repo = tempfile::tempdir().unwrap();
        fs::write(
            repo.path().join("m.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 8 8"><path fill="currentColor" d="M0 0h4v4z"/></svg>"#,
        )
        .unwrap();
        fs::write(
            repo.path().join("c.svg"),
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 8 8"><path fill="#f00" d="M0 0h4v4z"/><path fill="#00f" d="M4 4h4v4z"/></svg>"##,
        )
        .unwrap();
        let svg = |p: &str, mode| IconSourceSpec::Svg {
            path: p.into(),
            mode,
        };
        assert!(matches!(
            resolve_icon(repo.path(), &svg("m.svg", IconMode::Auto)),
            Some(ResolvedRepoIcon::Mask(_))
        ));
        assert!(matches!(
            resolve_icon(repo.path(), &svg("c.svg", IconMode::Auto)),
            Some(ResolvedRepoIcon::Image(_))
        ));
        assert!(matches!(
            resolve_icon(repo.path(), &svg("c.svg", IconMode::Mask)),
            Some(ResolvedRepoIcon::Mask(_))
        ));
        assert!(matches!(
            resolve_icon(repo.path(), &svg("m.svg", IconMode::Color)),
            Some(ResolvedRepoIcon::Image(_))
        ));
    }

    #[test]
    fn svg_external_image_refs_are_never_followed() {
        // `<image href="/dev/zero">` を辿ると読み込みが終わらない。auto（多色扱い）と mask の両方を見る
        let repo = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.png");
        fs::write(&secret, tiny_png(4, 4)).unwrap();
        let body = format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="8" height="8"><image href="/dev/zero" width="8" height="8"/><image xlink:href="{}" width="8" height="8"/><path d="M0 0h4v4z"/></svg>"##,
            secret.display()
        );
        fs::write(repo.path().join("x.svg"), &body).unwrap();
        let root = repo.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let svg = |mode| IconSourceSpec::Svg {
                path: "x.svg".into(),
                mode,
            };
            let auto = resolve_icon(&root, &svg(IconMode::Auto));
            let mask = resolve_icon(&root, &svg(IconMode::Mask));
            let _ = tx.send((auto, mask));
        });
        let (auto, mask) = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("外部参照を辿らずにすぐ返る");
        // 解決しない <image> は木から落ちるので、残った黒い path だけを見て auto は単色（mask）になる
        assert!(matches!(auto, Some(ResolvedRepoIcon::Mask(_))));
        let Some(ResolvedRepoIcon::Mask(bytes)) = mask else {
            panic!("mask は外部参照を落として描ける");
        };
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(!text.contains("/dev/zero"), "{text}");
        assert!(!text.contains("secret.png"), "{text}");
        assert!(!text.contains("<image"), "{text}");
    }

    #[test]
    fn svg_with_nothing_drawable_shows_no_icon() {
        let repo = tempfile::tempdir().unwrap();
        // data URI の PNG を包んだだけの SVG と、text だけの SVG（どちらも解決・描画できるものが残らない）
        fs::write(
            repo.path().join("img.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><image href="data:image/png;base64,AAAA" width="8" height="8"/></svg>"#,
        )
        .unwrap();
        fs::write(
            repo.path().join("txt.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><text x="0" y="8">VP</text></svg>"#,
        )
        .unwrap();
        for (file, mode) in [
            ("img.svg", IconMode::Auto),
            ("img.svg", IconMode::Color),
            ("txt.svg", IconMode::Auto),
            ("txt.svg", IconMode::Mask),
        ] {
            let spec = IconSourceSpec::Svg {
                path: file.into(),
                mode,
            };
            assert!(
                resolve_icon(repo.path(), &spec).is_none(),
                "{file} {mode:?}"
            );
        }
    }

    #[test]
    fn svg_amplifiers_are_refused() {
        // svgz（gzip のマジック）
        assert!(parse_untrusted_svg(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0]).is_none());
        // pattern（タイルを rect × scale で確保する）。描画する前に弾くので確保は起きない
        let pattern = br#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1" viewBox="0 0 1 1"><defs><pattern id="p" patternUnits="userSpaceOnUse" width="100000" height="100000"><rect width="100000" height="100000" fill="red"/></pattern></defs><rect width="1" height="1" fill="url(#p)"/></svg>"#;
        assert!(parse_untrusted_svg(pattern).is_none());
        // filter
        let filter = br##"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><filter id="f"><feGaussianBlur stdDeviation="2"/></filter><rect width="8" height="8" fill="#000" filter="url(#f)"/></svg>"##;
        assert!(parse_untrusted_svg(filter).is_none());
        // <use> の入れ子で膨らむ木（9^5 ≒ 59,000 ノード）
        let mut defs = String::from(r##"<path id="l0" d="M0 0h1v1z" fill="#000"/>"##);
        for level in 1..=5 {
            defs.push_str(&format!(r#"<g id="l{level}">"#));
            for _ in 0..9 {
                defs.push_str(&format!(r##"<use href="#l{}"/>"##, level - 1));
            }
            defs.push_str("</g>");
        }
        let bomb = format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><defs>{defs}</defs><use href="#l5"/></svg>"##
        );
        assert!(parse_untrusted_svg(bomb.as_bytes()).is_none());
        // clip-path（3 段つないで中身を数え漏らさせる形）と mask
        let mut rects = String::new();
        for _ in 0..5000 {
            rects.push_str(r#"<rect width="1" height="1"/>"#);
        }
        let clip_chain = format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><defs><clipPath id="c">{rects}</clipPath><clipPath id="b" clip-path="url(#c)"><rect width="8" height="8"/></clipPath><clipPath id="a" clip-path="url(#b)"><rect width="8" height="8"/></clipPath></defs><g clip-path="url(#a)"><rect width="8" height="8" fill="#f00"/></g></svg>"##
        );
        assert!(parse_untrusted_svg(clip_chain.as_bytes()).is_none());
        let mask = br##"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><mask id="m"><rect width="8" height="8" fill="#fff"/></mask><rect width="8" height="8" fill="#000" mask="url(#m)"/></svg>"##;
        assert!(parse_untrusted_svg(mask).is_none());
        // 普通のアイコンは通る
        let ok = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 8 8"><path fill="#000" d="M0 0h4v4z"/></svg>"##;
        assert!(parse_untrusted_svg(ok).is_some());
    }

    #[test]
    fn presets_luau_and_missing_files() {
        let repo = tempfile::tempdir().unwrap();
        let r = repo.path();
        assert!(matches!(
            preset_icon("terminal"),
            Some(ResolvedRepoIcon::Builtin(_))
        ));
        assert!(matches!(
            preset_icon("cat"),
            Some(ResolvedRepoIcon::Mask(_))
        ));
        assert!(matches!(
            preset_icon("Folder"),
            Some(ResolvedRepoIcon::Builtin(_))
        ));
        assert!(preset_icon("no-such-icon").is_none());
        assert!(
            resolve_icon(
                r,
                &IconSourceSpec::Luau {
                    path: "i.luau".into()
                }
            )
            .is_none()
        );
        assert!(
            resolve_icon(
                r,
                &IconSourceSpec::Png {
                    path: "none.png".into()
                }
            )
            .is_none()
        );
    }

    /// docs/design/97 に載せているサンプル（そのまま動くことを確かめる）。
    const SAMPLE_LUAU: &str = r#"
-- icons/repo.luau — 状態で色が変わり、稼働中は拍に合わせて弧が回る
function render(ctx)
  local color = "muted"
  if ctx.state == "working" then color = "accent"
  elseif ctx.state == "needs_you" then color = "warning"
  elseif ctx.state == "paused" then color = "muted" end
  local out = {
    { kind = "circle", x = 0.5, y = 0.5, r = 0.42, stroke = color, width = 0.1 },
    { kind = "circle", x = 0.5, y = 0.5, r = 0.16, fill = color },
  }
  if ctx.rhythm.active then
    local a = ctx.rhythm.phase * 2 * math.pi
    out[#out + 1] = { kind = "arc", x = 0.5, y = 0.5, r = 0.42, start = a, sweep = math.pi / 2, stroke = "tint", width = 0.14 }
  end
  for i = 1, math.min(ctx.sub_count, 4) do
    out[#out + 1] = { kind = "rect", x = 0.06 + (i - 1) * 0.24, y = 0.9, w = 0.16, h = 0.08, fill = "info" }
  end
  return out
end
"#;

    fn luau_prims(icon: &ResolvedRepoIcon, ctx: LuauIconCtx) -> usize {
        let ResolvedRepoIcon::Luau(p) = icon else {
            panic!("Luau に解決する: {icon:?}")
        };
        p.primitives(&ctx).len()
    }

    #[test]
    fn luau_icon_resolves_and_reacts_to_ctx() {
        let repo = tempfile::tempdir().unwrap();
        fs::create_dir_all(repo.path().join("icons")).unwrap();
        fs::write(repo.path().join("icons/repo.luau"), SAMPLE_LUAU).unwrap();
        let spec = IconSourceSpec::Luau {
            path: "icons/repo.luau".into(),
        };
        let icon = resolve_icon(repo.path(), &spec).expect("解決できる");
        let idle = LuauIconCtx::default();
        assert_eq!(luau_prims(&icon, idle), 2);
        let busy = LuauIconCtx {
            state: IconState::Working,
            sub_count: 9,
            rhythm: IconRhythm {
                active: true,
                phase: 0.25,
            },
            ..idle
        };
        assert_eq!(luau_prims(&icon, busy), 2 + 1 + 4);
    }

    #[test]
    fn luau_icon_size_cap_and_broken_scripts_show_nothing() {
        let repo = tempfile::tempdir().unwrap();
        let spec = |p: &str| IconSourceSpec::Luau { path: p.into() };
        let big = format!(
            "function render() return {{}} end\n--{}",
            "x".repeat(MAX_LUAU_SCRIPT_BYTES)
        );
        fs::write(repo.path().join("big.luau"), big).unwrap();
        assert!(resolve_icon(repo.path(), &spec("big.luau")).is_none());
        fs::write(repo.path().join("bad.luau"), "function render(").unwrap();
        assert!(resolve_icon(repo.path(), &spec("bad.luau")).is_none());
        fs::write(repo.path().join("bin.luau"), [0xff, 0xfe, 0x00]).unwrap();
        assert!(resolve_icon(repo.path(), &spec("bin.luau")).is_none());
        assert!(resolve_icon(repo.path(), &spec("../outside.luau")).is_none());
        // 何も返さない script は Luau として解決するが、描く要素は出さない
        fs::write(
            repo.path().join("empty.luau"),
            "function render() return {} end",
        )
        .unwrap();
        let icon = resolve_icon(repo.path(), &spec("empty.luau")).unwrap();
        assert_eq!(luau_prims(&icon, LuauIconCtx::default()), 0);
    }

    #[test]
    fn cache_reloads_luau_script_on_mtime_change() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().to_str().unwrap().to_string();
        let script = repo.path().join("i.luau");
        fs::write(
            &script,
            r#"function render() return { { kind = "circle", x = 0.5, y = 0.5, r = 0.4 } } end"#,
        )
        .unwrap();
        fs::write(
            repo.path().join(manifest::MANIFEST_FILE),
            "icon \"i.luau\"\n",
        )
        .unwrap();
        let t0 = Instant::now();
        let mut cache = RepoIconCache::default();
        let icon = cache.badge(&root, t0).icon.expect("Luau アイコン");
        assert_eq!(luau_prims(&icon, LuauIconCtx::default()), 1);
        fs::write(
            &script,
            r#"function render() return { { kind = "rect", x = 0, y = 0, w = 1, h = 1 }, { kind = "rect", x = 0, y = 0, w = 1, h = 1 } } end"#,
        )
        .unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&script)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        // 間隔内はキャッシュのまま
        let same = cache
            .badge(&root, t0 + Duration::from_millis(100))
            .icon
            .unwrap();
        assert_eq!(luau_prims(&same, LuauIconCtx::default()), 1);
        let icon = cache.badge(&root, t0 + RECHECK_INTERVAL).icon.unwrap();
        assert_eq!(cache.loads, 2, "script の mtime が変われば読み直す");
        assert_eq!(luau_prims(&icon, LuauIconCtx::default()), 2);
    }

    #[test]
    fn repo_icon_ctx_reads_theme_and_stops_paused_rhythm() {
        let beat = IconRhythm {
            active: true,
            phase: 0.5,
        };
        let dark = RepoIconCtx::new(
            &creo_ui_gpui::CreoTheme::MINT_DARK,
            IconState::Working,
            2,
            true,
            beat,
        );
        assert!(dark.luau.dark);
        assert_eq!(dark.luau.rhythm, beat);
        assert_eq!(dark.luau.sub_count, 2);
        let light = RepoIconCtx::new(
            &creo_ui_gpui::CreoTheme::MINT_LIGHT,
            IconState::Paused,
            usize::MAX,
            false,
            beat,
        );
        assert!(!light.luau.dark);
        assert_eq!(light.luau.rhythm, IconRhythm::STILL, "paused は拍を止める");
        assert_eq!(light.luau.sub_count, u32::MAX);
    }

    #[test]
    fn activity_maps_to_icon_state_and_rhythm_only_when_animating() {
        use super::super::ambient_path::{AmbientFlowActivity as A, AmbientTuning};
        let tuning = AmbientTuning::default();
        let still = AmbientTuning {
            reduced_motion: true,
            ..tuning
        };
        assert_eq!(
            icon_state_from_activity(A::Calm, tuning),
            (IconState::Idle, IconRhythm::STILL)
        );
        assert_eq!(
            icon_state_from_activity(A::Focused, tuning),
            (IconState::Idle, IconRhythm::STILL)
        );
        let (s, r) = icon_state_from_activity(A::Active, tuning);
        assert_eq!(s, IconState::Working);
        assert!(r.active);
        let (s, r) = icon_state_from_activity(A::NeedsYou, still);
        assert_eq!(s, IconState::NeedsYou);
        assert_eq!(r, IconRhythm::STILL, "reduced motion では拍を渡さない");
    }

    #[cfg(unix)]
    #[test]
    fn icon_symlinked_outside_repo_is_not_read() {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("x.png"), tiny_png(4, 4)).unwrap();
        let repo = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path().join("x.png"), repo.path().join("i.png"))
            .unwrap();
        assert!(
            resolve_icon(
                repo.path(),
                &IconSourceSpec::Png {
                    path: "i.png".into()
                }
            )
            .is_none()
        );
    }

    #[test]
    fn cache_throttles_fs_checks_and_reloads_on_change() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().to_str().unwrap().to_string();
        let t0 = Instant::now();
        let mut cache = RepoIconCache::default();

        // .vp.kdl が無い repo は名前もアイコンも無し（文字のみ）
        let b = cache.badge(&root, t0);
        assert!(b.name.is_none() && b.icon.is_none());
        assert_eq!(cache.loads, 1);

        fs::write(repo.path().join("i.png"), tiny_png(4, 4)).unwrap();
        fs::write(
            repo.path().join(manifest::MANIFEST_FILE),
            "name \"Mine\"\nicon \"i.png\"\n",
        )
        .unwrap();

        // 間隔内は fs を見ない（作ったばかりの .vp.kdl もまだ出ない）
        for ms in [0u64, 16, 1000, 2499] {
            let b = cache.badge(&root, t0 + Duration::from_millis(ms));
            assert!(b.name.is_none(), "{ms}ms ではキャッシュのまま");
        }
        assert_eq!(cache.loads, 1, "間隔内は読み直さない");

        // 間隔を過ぎたら mtime が変わっているので読み直す
        let t1 = t0 + RECHECK_INTERVAL;
        let b = cache.badge(&root, t1);
        assert_eq!(b.name.as_deref(), Some("Mine"));
        assert!(matches!(b.icon, Some(ResolvedRepoIcon::Image(_))));
        assert_eq!(b.display_name("vantage-point"), "Mine");
        assert_eq!(cache.loads, 2);

        // 何も変わらなければ間隔を過ぎても読み直さない（stat だけ）
        let _ = cache.badge(&root, t1 + RECHECK_INTERVAL);
        assert_eq!(cache.loads, 2);

        // アセットだけ変わっても読み直す（mtime が確実に動くよう未来の時刻を書く）
        let f = fs::OpenOptions::new()
            .write(true)
            .open(repo.path().join("i.png"))
            .unwrap();
        f.set_modified(SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        let _ = cache.badge(&root, t1 + RECHECK_INTERVAL * 2);
        assert_eq!(cache.loads, 3);

        // .vp.kdl を消せば文字だけに戻る
        fs::remove_file(repo.path().join(manifest::MANIFEST_FILE)).unwrap();
        let b = cache.badge(&root, t1 + RECHECK_INTERVAL * 3);
        assert!(b.name.is_none() && b.icon.is_none());
        assert_eq!(b.display_name("vantage-point"), "Vantage Point");
    }

    #[test]
    fn cache_reloads_when_a_png_inside_appiconset_is_overwritten() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().to_str().unwrap().to_string();
        let set = repo.path().join("A.appiconset");
        fs::create_dir_all(&set).unwrap();
        fs::write(set.join("a.png"), tiny_png(8, 8)).unwrap();
        fs::write(
            repo.path().join(manifest::MANIFEST_FILE),
            "icon \"A.appiconset\"\n",
        )
        .unwrap();
        let t0 = Instant::now();
        let mut cache = RepoIconCache::default();
        assert!(cache.badge(&root, t0).icon.is_some());
        assert_eq!(cache.loads, 1);
        let f = fs::OpenOptions::new()
            .write(true)
            .open(set.join("a.png"))
            .unwrap();
        f.set_modified(SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        let _ = cache.badge(&root, t0 + RECHECK_INTERVAL);
        assert_eq!(cache.loads, 2, "中の PNG だけが変わっても読み直す");
    }

    #[test]
    fn cache_picks_up_an_icon_created_after_the_manifest() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().to_str().unwrap().to_string();
        fs::write(
            repo.path().join(manifest::MANIFEST_FILE),
            "icon \"late.png\"\n",
        )
        .unwrap();
        let t0 = Instant::now();
        let mut cache = RepoIconCache::default();
        assert!(cache.badge(&root, t0).icon.is_none(), "まだ無い");
        fs::write(repo.path().join("late.png"), tiny_png(4, 4)).unwrap();
        assert!(
            cache.badge(&root, t0 + RECHECK_INTERVAL).icon.is_some(),
            ".vp.kdl を触らなくても、後から作ったアイコンを拾う"
        );
        fs::remove_file(repo.path().join("late.png")).unwrap();
        assert!(
            cache.badge(&root, t0 + RECHECK_INTERVAL * 2).icon.is_none(),
            "消えたら文字だけに戻る"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cache_notices_symlink_retarget_inside_repo() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().to_str().unwrap().to_string();
        fs::write(repo.path().join("a.png"), tiny_png(4, 4)).unwrap();
        fs::write(repo.path().join("b.png"), tiny_png(6, 6)).unwrap();
        std::os::unix::fs::symlink(repo.path().join("a.png"), repo.path().join("i.png")).unwrap();
        fs::write(
            repo.path().join(manifest::MANIFEST_FILE),
            "icon \"i.png\"\n",
        )
        .unwrap();
        let t0 = Instant::now();
        let mut cache = RepoIconCache::default();
        let _ = cache.badge(&root, t0);
        assert_eq!(cache.loads, 1);
        // 付け替え（新しい link は新しい mtime を持つ）
        std::thread::sleep(Duration::from_millis(20));
        fs::remove_file(repo.path().join("i.png")).unwrap();
        std::os::unix::fs::symlink(repo.path().join("b.png"), repo.path().join("i.png")).unwrap();
        let _ = cache.badge(&root, t0 + RECHECK_INTERVAL);
        assert_eq!(cache.loads, 2, "symlink の付け替えで読み直す");
    }

    #[test]
    fn cache_empty_path_does_nothing() {
        let mut cache = RepoIconCache::default();
        assert!(cache.badge("", Instant::now()).icon.is_none());
        assert_eq!(cache.loads, 0);
    }
}
