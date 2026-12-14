//! `.vp.kdl` の `icon "….luau"` — sandbox の Luau VM で 2D の図形を返させ、`gpui::canvas` で描く。
//!
//! - data: [`LuauIconCtx`]（script に渡す読み取り専用の状態）、[`LuauPrimitive`]（正規化座標の図形）、
//!   [`IconColor`]、[`IconPalette`]
//! - calculations: [`parse_color`]、[`beat_phase`]、[`primitive_shapes`]（図形 → 折れ線）、
//!   `primitives_from_table`（Lua の戻り値 → 図形。rawget だけで読み、metamethod を走らせない）
//! - actions: [`LuauIconProgram::compile`]（VM を作って script を評価）、
//!   [`LuauIconProgram::primitives`]（量子化した状態ごとにキャッシュして評価）
//! - 描画: [`render_luau_icon`]
//!
//! 安全の規律（`vp-midi-script` の runtime に倣う）:
//! - 読み込む標準ライブラリは base + `math` だけ。`string` / `table` は読み込まない（plain の `find` は長さの積、
//!   比較関数なしの `sort` は長い文字列の memcmp の連続で、1 回の呼び出しが interrupt を挟まずに長く走り、
//!   予算では止められない。Santa 2・3 巡目の実測で 1 回 2 秒超 / 370ms。アイコンは `out[#out + 1] = …` で
//!   書け、`==` / `..` / `#` は使える）。script は text としてだけ読む（bytecode は Luau が検証しないので、
//!   自動判定に任せると細工したファイルで process が落ちる）。base からも `require` / `load` /
//!   `loadstring` / `dofile` / `loadfile` / `getfenv` / `setfenv` / `print` / `collectgarbage` を消し、
//!   `io` / `os` / `package` / `debug` は最初から無い。そのうえで `Lua::sandbox(true)` で全体を読み取り専用にする
//! - メモリは [`MAX_LUAU_MEMORY_BYTES`]（使用量が半分を超えていたら評価の前に回収する）、1 回の評価の
//!   interrupt 回数は [`MAX_LUAU_STEPS`]、壁時計は [`MAX_LUAU_WALL`] で打ち切る。切れたら、その評価の以後の
//!   interrupt はすべて失敗させる（`pcall` で握りつぶして続けさせない）。mlua の Luau 版には命令ごとの hook
//!   （`set_hook`）が無いので、関数呼び出しとループの後ろ向きジャンプで呼ばれる interrupt を数える。
//!   interrupt の無い一直線のコードの間は止められない（最悪は script の長さ × 文字列の長さ、64 KiB × 2 MiB で
//!   約 100ms。Santa 4 巡目の実測）ので、時間の超過を一度起こした program は読み直されるまで評価しない
//! - さらに program ごとに VM 時間を [`RATE_WINDOW`] あたり [`MAX_VM_TIME_PER_WINDOW`] までに縛る。判定は評価の
//!   前なので、窓あたりの最大は上限 + 評価 1 回ぶん。使い切ったら、同じ状態（拍の位相を除いた鍵）の直前の
//!   成功結果を返す（無ければ空）
//! - 失敗（構文・実行・上限超過・戻り値の型）は `tracing::warn!` を 1 度だけ出して何も描かない
//!   （時間の超過で止めた時はもう 1 度出す）
//!
//! 省 CPU の規律: この module は timer も `request_animation_frame` も持たない。拍の位相
//! （[`IconRhythm`]）は呼び出し側が `vp-rhythm` の動いている時だけ渡し、他の部品が要求したフレームに
//! 相乗りして進む。同じ量子化状態（[`LuauIconCtx`] → `CtxKey`）の結果はキャッシュを返し、VM を回さない
//! （面ごとに `active` が違えば鍵も違うので、それぞれ 1 回ずつ評価する）。

use std::collections::HashMap;
use std::f32::consts::TAU;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use creo_ui_gpui::logical_px;
use gpui::{
    AnyElement, Bounds, Hsla, IntoElement, LineCap, ParentElement, PathBuilder, PathStyle, Pixels,
    StrokeOptions, Styled, canvas, div, point,
};
use mlua::{Lua, LuaOptions, RegistryKey, StdLib, Table, Value, VmState};

/// script の大きさの上限。
pub const MAX_LUAU_SCRIPT_BYTES: usize = 64 * 1024;
/// 1 回の評価で受け取る図形の数の上限（超えた分は捨てる）。
pub const MAX_LUAU_PRIMITIVES: usize = 64;
/// `poly` の頂点数の上限（超えた `poly` は描かない）。
pub const MAX_POLY_POINTS: usize = 64;
/// VM のメモリ上限（標準ライブラリを含む全体）。
pub const MAX_LUAU_MEMORY_BYTES: usize = 2 * 1024 * 1024;
/// 1 回の評価（script の読み込み / `render` 1 回）で許す interrupt の回数。
pub const MAX_LUAU_STEPS: usize = 25_000;
/// 1 回の評価の壁時計の上限（interrupt の回数だけでは測れない、1 回あたりの重さへの保険）。
pub const MAX_LUAU_WALL: Duration = Duration::from_millis(8);
/// program ごとの VM 時間の上限（[`RATE_WINDOW`] あたり）。超えたら窓が終わるまで VM を回さず、同じ状態の
/// 直前の成功結果を返す。1 回の評価の上限（回数・時間）だけでは、新しい鍵（拍の位相）ごとに評価し直す
/// 手口や、成功と失敗を交互に返す手口で毎フレーム時間を食えるので、窓あたりの合計で縛る。判定は評価の前
/// なので、窓あたりの最大は上限 + 評価 1 回ぶん。
pub const MAX_VM_TIME_PER_WINDOW: Duration = Duration::from_millis(20);
/// [`MAX_VM_TIME_PER_WINDOW`] の窓。
pub const RATE_WINDOW: Duration = Duration::from_secs(1);
/// キャッシュする評価結果の数。超えたら全部捨てて作り直す（拍の位相 256 段 × 状態の組み合わせ）。
const MAX_CACHED_FRAMES: usize = 512;
/// 線幅（正規化。アイコンの一辺に対する比）の既定と範囲。
const DEFAULT_WIDTH: f32 = 0.08;
const MIN_WIDTH: f32 = 0.01;
const MAX_WIDTH: f32 = 0.5;
/// 1 周を折れ線にする時の分割数。
const FULL_TURN_SEGMENTS: f32 = 48.0;

// ── data ─────────────────────────────────────────────────────────────────────────────────────

/// Repo の状態（`ctx.state`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum IconState {
    #[default]
    Idle,
    Working,
    NeedsYou,
    Paused,
}

impl IconState {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::NeedsYou => "needs_you",
            Self::Paused => "paused",
        }
    }
}

/// `vp-rhythm` の拍（`ctx.rhythm`）。動いていない時は `active = false, phase = 0.0`。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct IconRhythm {
    pub active: bool,
    /// 拍の中の位置（`0.0..1.0`）。
    pub phase: f32,
}

impl IconRhythm {
    /// 静止（`active = false, phase = 0.0`）。
    pub const STILL: Self = Self {
        active: false,
        phase: 0.0,
    };

    /// `animates` の時だけ `elapsed_secs` と `bpm` から拍の位相を取る。それ以外は [`Self::STILL`]。
    #[must_use]
    pub fn sample(animates: bool, elapsed_secs: f64, bpm: f32) -> Self {
        if animates {
            Self {
                active: true,
                phase: beat_phase(elapsed_secs, bpm),
            }
        } else {
            Self::STILL
        }
    }
}

/// script に渡す読み取り専用の状態（`render(ctx)` の `ctx`）。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LuauIconCtx {
    pub state: IconState,
    /// その Repo の sub-lane の数。
    pub sub_count: u32,
    /// 選択中 / フォーカス中か。
    pub active: bool,
    /// テーマが dark か（`ctx.theme` = `"dark"` / `"light"`）。
    pub dark: bool,
    pub rhythm: IconRhythm,
}

/// 評価結果のキャッシュの鍵（位相は 256 段に量子化）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CtxKey {
    state: IconState,
    sub_count: u32,
    active: bool,
    dark: bool,
    phase: Option<u8>,
}

impl CtxKey {
    /// 拍の位相を除いた鍵（状態ごとの直前の成功結果を引く）。
    fn without_phase(self) -> Self {
        Self {
            phase: None,
            ..self
        }
    }
}

impl LuauIconCtx {
    /// 量子化した鍵。`paused` の Repo の拍は止める。
    fn key(&self) -> CtxKey {
        let phase = (self.rhythm.active && self.state != IconState::Paused).then(|| {
            let p = if self.rhythm.phase.is_finite() {
                self.rhythm.phase.rem_euclid(1.0)
            } else {
                0.0
            };
            ((p * 256.0) as u32).min(255) as u8
        });
        CtxKey {
            state: self.state,
            sub_count: self.sub_count,
            active: self.active,
            dark: self.dark,
            phase,
        }
    }
}

/// 図形の色。名前付きはテーマの色、`Rgba` は `#RRGGBB(AA)`（各 `0.0..=1.0`）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IconColor {
    /// 呼び出し元の文字色（省略時の既定）。
    Tint,
    Accent,
    Info,
    Success,
    Warning,
    Error,
    Muted,
    Rgba([f32; 4]),
}

/// 塗り / 線（`circle` / `rect` / `poly`）。両方 `None` なら [`IconColor::Tint`] で塗る。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Paint {
    pub fill: Option<IconColor>,
    pub stroke: Option<IconColor>,
    /// 線幅（正規化）。
    pub width: f32,
    pub alpha: f32,
}

/// script が返す図形（座標は `0.0..=1.0` に正規化、角度は radian・右が 0・時計回りが正）。
#[derive(Debug, Clone, PartialEq)]
pub enum LuauPrimitive {
    Circle {
        x: f32,
        y: f32,
        r: f32,
        paint: Paint,
    },
    Rect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        paint: Paint,
    },
    Line {
        from: (f32, f32),
        to: (f32, f32),
        color: IconColor,
        width: f32,
        alpha: f32,
    },
    Poly {
        points: Vec<(f32, f32)>,
        closed: bool,
        paint: Paint,
    },
    Arc {
        x: f32,
        y: f32,
        r: f32,
        start: f32,
        sweep: f32,
        color: IconColor,
        width: f32,
        alpha: f32,
    },
}

/// 描く単位（正規化座標の折れ線 + 塗りか線か）。
#[derive(Debug, Clone, PartialEq)]
pub struct Shape {
    pub points: Vec<(f32, f32)>,
    pub closed: bool,
    /// `Some(width)` なら線、`None` なら塗り。
    pub stroke_width: Option<f32>,
    pub color: IconColor,
    pub alpha: f32,
}

/// 名前付きの色の実体（テーマから取る）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IconPalette {
    pub accent: Hsla,
    pub info: Hsla,
    pub success: Hsla,
    pub warning: Hsla,
    pub error: Hsla,
    pub muted: Hsla,
}

impl Default for IconPalette {
    fn default() -> Self {
        Self::from_theme(&creo_ui_gpui::CreoTheme::default())
    }
}

impl IconPalette {
    #[must_use]
    pub fn from_theme(theme: &creo_ui_gpui::CreoTheme) -> Self {
        let c = |rgb| Hsla::from(creo_ui_gpui::to_rgba(rgb));
        Self {
            accent: c(theme.brand_primary),
            info: c(theme.semantic_info),
            success: c(theme.semantic_success),
            warning: c(theme.semantic_warning),
            error: c(theme.semantic_error),
            muted: c(theme.text_tertiary),
        }
    }

    /// 色の実体。最終の不透明度は `color.a × alpha × tint.a`（消灯・非選択の行で浮かないように、
    /// 必ず呼び出し元の `tint.a` を掛ける）。
    #[must_use]
    pub fn resolve(&self, color: IconColor, tint: Hsla, alpha: f32) -> Hsla {
        let mut base = match color {
            IconColor::Tint => Hsla { a: 1.0, ..tint },
            IconColor::Accent => self.accent,
            IconColor::Info => self.info,
            IconColor::Success => self.success,
            IconColor::Warning => self.warning,
            IconColor::Error => self.error,
            IconColor::Muted => self.muted,
            IconColor::Rgba([r, g, b, a]) => Hsla::from(gpui::Rgba { r, g, b, a }),
        };
        base.a = (base.a * alpha.clamp(0.0, 1.0) * tint.a.clamp(0.0, 1.0)).clamp(0.0, 1.0);
        base
    }
}

// ── calculations ─────────────────────────────────────────────────────────────────────────────

/// `bpm` の拍の中の位置（`0.0..1.0`）。壊れた値は `0.0`。
#[must_use]
pub fn beat_phase(elapsed_secs: f64, bpm: f32) -> f32 {
    if !elapsed_secs.is_finite() || !bpm.is_finite() || bpm <= 0.0 {
        return 0.0;
    }
    let p = (elapsed_secs * f64::from(bpm) / 60.0).rem_euclid(1.0) as f32;
    if p.is_finite() && p < 1.0 { p } else { 0.0 }
}

/// 色の名前 / `#RRGGBB` / `#RRGGBBAA`。知らない名前・壊れた hex は `None`。
#[must_use]
pub fn parse_color(s: &str) -> Option<IconColor> {
    let s = s.trim();
    if let Some(hex) = s.strip_prefix('#') {
        if !(hex.len() == 6 || hex.len() == 8) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let byte = |i: usize| {
            u8::from_str_radix(&hex[i..i + 2], 16)
                .ok()
                .map(|v| f32::from(v) / 255.0)
        };
        let a = if hex.len() == 8 { byte(6)? } else { 1.0 };
        return Some(IconColor::Rgba([byte(0)?, byte(2)?, byte(4)?, a]));
    }
    Some(match s.to_ascii_lowercase().as_str() {
        "tint" => IconColor::Tint,
        "accent" => IconColor::Accent,
        "info" => IconColor::Info,
        "success" => IconColor::Success,
        "warning" => IconColor::Warning,
        "error" => IconColor::Error,
        "muted" => IconColor::Muted,
        _ => return None,
    })
}

#[inline]
fn unit(v: f32) -> f32 {
    v.clamp(0.0, 1.0)
}

#[inline]
fn unit_pt((x, y): (f32, f32)) -> (f32, f32) {
    (unit(x), unit(y))
}

/// 円弧の折れ線（頂点は `0.0..=1.0` に収める）。
fn arc_points(x: f32, y: f32, r: f32, start: f32, sweep: f32) -> Vec<(f32, f32)> {
    let segments = ((sweep.abs() / TAU) * FULL_TURN_SEGMENTS)
        .ceil()
        .clamp(2.0, FULL_TURN_SEGMENTS) as usize;
    (0..=segments)
        .map(|i| {
            let a = start + sweep * (i as f32 / segments as f32);
            unit_pt((x + r * a.cos(), y + r * a.sin()))
        })
        .collect()
}

/// 塗り / 線の指定を描く単位に展開する（塗りが先、線が上）。
fn paint_shapes(points: Vec<(f32, f32)>, closed: bool, paint: Paint, out: &mut Vec<Shape>) {
    let fill = match (paint.fill, paint.stroke) {
        (None, None) => Some(IconColor::Tint),
        (f, _) => f,
    };
    if let Some(color) = fill.filter(|_| closed) {
        out.push(Shape {
            points: points.clone(),
            closed: true,
            stroke_width: None,
            color,
            alpha: paint.alpha,
        });
    }
    // 開いた poly は塗れないので、塗りの色で線を引く
    let stroke = paint.stroke.or(if closed { None } else { fill });
    if let Some(color) = stroke {
        out.push(Shape {
            points,
            closed,
            stroke_width: Some(paint.width),
            color,
            alpha: paint.alpha,
        });
    }
}

/// 図形を描く単位（正規化座標の折れ線）に展開する。
#[must_use]
pub fn primitive_shapes(p: &LuauPrimitive) -> Vec<Shape> {
    let mut out = Vec::new();
    match p {
        LuauPrimitive::Circle { x, y, r, paint } => {
            paint_shapes(arc_points(*x, *y, *r, 0.0, TAU), true, *paint, &mut out);
        }
        LuauPrimitive::Rect { x, y, w, h, paint } => {
            let (x0, y0, x1, y1) = (unit(*x), unit(*y), unit(x + w), unit(y + h));
            paint_shapes(
                vec![(x0, y0), (x1, y0), (x1, y1), (x0, y1)],
                true,
                *paint,
                &mut out,
            );
        }
        LuauPrimitive::Line {
            from,
            to,
            color,
            width,
            alpha,
        } => out.push(Shape {
            points: vec![unit_pt(*from), unit_pt(*to)],
            closed: false,
            stroke_width: Some(*width),
            color: *color,
            alpha: *alpha,
        }),
        LuauPrimitive::Poly {
            points,
            closed,
            paint,
        } => {
            paint_shapes(
                points.iter().copied().map(unit_pt).collect(),
                *closed,
                *paint,
                &mut out,
            );
        }
        LuauPrimitive::Arc {
            x,
            y,
            r,
            start,
            sweep,
            color,
            width,
            alpha,
        } => out.push(Shape {
            points: arc_points(*x, *y, *r, *start, *sweep),
            closed: false,
            stroke_width: Some(*width),
            color: *color,
            alpha: *alpha,
        }),
    }
    out
}

/// 戻り値の文字列（`kind` / 色）の長さの上限。`#RRGGBBAA` で 9 byte なので、前後の空白を見込んでも足りる。
/// これより長い文字列は UTF-8 の検査・trim・小文字化の前に捨てる（VM の予算の外で長さに比例して時間を食う）。
const MAX_TOKEN_BYTES: usize = 32;

/// 短い文字列だけを読む（長いものは中身を見ずに `None`）。
fn short_str(s: &mlua::LuaString) -> Option<String> {
    if s.as_bytes().len() > MAX_TOKEN_BYTES {
        return None;
    }
    s.to_str().ok().map(|s| s.to_string())
}

/// table の 1 つの欄。
enum Field<T> {
    Missing,
    Ok(T),
    /// 型違い・非有限・知らない色。その図形は描かない。
    Bad,
}

fn num_field(t: &Table, key: &str) -> Field<f32> {
    match t.raw_get::<Value>(key) {
        Ok(Value::Nil) => Field::Missing,
        Ok(Value::Integer(i)) => Field::Ok(i as f32),
        Ok(Value::Number(n)) if n.is_finite() && (n as f32).is_finite() => Field::Ok(n as f32),
        _ => Field::Bad,
    }
}

fn color_field(t: &Table, key: &str) -> Field<IconColor> {
    match t.raw_get::<Value>(key) {
        Ok(Value::Nil) | Ok(Value::Boolean(false)) => Field::Missing,
        Ok(Value::Boolean(true)) => Field::Ok(IconColor::Tint),
        Ok(Value::String(s)) => match short_str(&s).and_then(|s| parse_color(&s)) {
            Some(c) => Field::Ok(c),
            None => Field::Bad,
        },
        _ => Field::Bad,
    }
}

/// 必須の数。無い・壊れていれば `None`（その図形は描かない）。
fn required(t: &Table, key: &str) -> Option<f32> {
    match num_field(t, key) {
        Field::Ok(v) => Some(v),
        _ => None,
    }
}

/// 省略できる数。壊れていれば `Err`（その図形は描かない）。
fn optional(t: &Table, key: &str, default: f32) -> Result<f32, ()> {
    match num_field(t, key) {
        Field::Missing => Ok(default),
        Field::Ok(v) => Ok(v),
        Field::Bad => Err(()),
    }
}

fn optional_color(t: &Table, key: &str) -> Result<Option<IconColor>, ()> {
    match color_field(t, key) {
        Field::Missing => Ok(None),
        Field::Ok(c) => Ok(Some(c)),
        Field::Bad => Err(()),
    }
}

fn width_of(t: &Table) -> Result<f32, ()> {
    Ok(optional(t, "width", DEFAULT_WIDTH)?.clamp(MIN_WIDTH, MAX_WIDTH))
}

fn alpha_of(t: &Table) -> Result<f32, ()> {
    Ok(unit(optional(t, "alpha", 1.0)?))
}

fn paint_of(t: &Table) -> Result<Paint, ()> {
    Ok(Paint {
        fill: optional_color(t, "fill")?,
        stroke: optional_color(t, "stroke")?,
        width: width_of(t)?,
        alpha: alpha_of(t)?,
    })
}

/// 線だけの図形の色（`stroke` → `color` → tint）。
fn line_color_of(t: &Table) -> Result<IconColor, ()> {
    Ok(optional_color(t, "stroke")?
        .or(optional_color(t, "color")?)
        .unwrap_or(IconColor::Tint))
}

fn points_of(t: &Table) -> Option<Vec<(f32, f32)>> {
    let Ok(Value::Table(pts)) = t.raw_get::<Value>("points") else {
        return None;
    };
    let n = pts.raw_len();
    if !(2..=MAX_POLY_POINTS).contains(&n) {
        return None;
    }
    (1..=n)
        .map(|i| {
            let Ok(Value::Table(pt)) = pts.raw_get::<Value>(i) else {
                return None;
            };
            let coord = |k: usize| match pt.raw_get::<Value>(k) {
                Ok(Value::Integer(v)) => Some(v as f32),
                Ok(Value::Number(v)) if v.is_finite() => Some(v as f32),
                _ => None,
            };
            Some((coord(1)?, coord(2)?))
        })
        .collect()
}

/// 1 つの図形の table を読む。読めない・壊れている図形は `None`（描かない）。
fn primitive_from_table(t: &Table) -> Option<LuauPrimitive> {
    let Ok(Value::String(kind)) = t.raw_get::<Value>("kind") else {
        return None;
    };
    let kind = short_str(&kind)?.trim().to_ascii_lowercase();
    Some(match kind.as_str() {
        "circle" => LuauPrimitive::Circle {
            x: unit(required(t, "x")?),
            y: unit(required(t, "y")?),
            r: unit(required(t, "r")?),
            paint: paint_of(t).ok()?,
        },
        "rect" => LuauPrimitive::Rect {
            x: unit(required(t, "x")?),
            y: unit(required(t, "y")?),
            w: unit(required(t, "w")?),
            h: unit(required(t, "h")?),
            paint: paint_of(t).ok()?,
        },
        "line" => LuauPrimitive::Line {
            from: unit_pt((required(t, "x1")?, required(t, "y1")?)),
            to: unit_pt((required(t, "x2")?, required(t, "y2")?)),
            color: line_color_of(t).ok()?,
            width: width_of(t).ok()?,
            alpha: alpha_of(t).ok()?,
        },
        "poly" => LuauPrimitive::Poly {
            points: points_of(t)?.into_iter().map(unit_pt).collect(),
            closed: matches!(t.raw_get::<Value>("closed"), Ok(Value::Boolean(true))),
            paint: paint_of(t).ok()?,
        },
        "ring" | "arc" => {
            let start = optional(t, "start", 0.0).ok()?;
            let sweep = match (num_field(t, "sweep"), num_field(t, "end")) {
                (Field::Ok(s), _) => s,
                (Field::Missing, Field::Ok(e)) => e - start,
                (Field::Missing, Field::Missing) => TAU,
                _ => return None,
            };
            if !(start.is_finite() && sweep.is_finite()) {
                return None;
            }
            LuauPrimitive::Arc {
                x: unit(required(t, "x")?),
                y: unit(required(t, "y")?),
                r: unit(required(t, "r")?),
                start: start.rem_euclid(TAU),
                sweep: sweep.clamp(-TAU, TAU),
                color: line_color_of(t).ok()?,
                width: width_of(t).ok()?,
                alpha: alpha_of(t).ok()?,
            }
        }
        _ => return None,
    })
}

/// `render` の戻り値（図形の配列）を読む。先頭から [`MAX_LUAU_PRIMITIVES`] 件だけ見る。
fn primitives_from_table(list: &Table) -> Vec<LuauPrimitive> {
    let n = list.raw_len().min(MAX_LUAU_PRIMITIVES);
    (1..=n)
        .filter_map(|i| match list.raw_get::<Value>(i) {
            Ok(Value::Table(t)) => primitive_from_table(&t),
            _ => None,
        })
        .collect()
}

// ── actions ──────────────────────────────────────────────────────────────────────────────────

/// 予算が切れた理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Overrun {
    /// interrupt の回数（同じ入力なら毎回同じく切れる）。
    Steps,
    /// 壁時計（機械の混み具合で揺れる）。
    Time,
}

const TRIP_NONE: u8 = 0;
const TRIP_STEPS: u8 = 1;
const TRIP_TIME: u8 = 2;

/// 1 回の評価の予算（interrupt の回数と壁時計）。
///
/// 一度切れたら、その評価が終わるまで以後の interrupt はすべて失敗させる（sticky）。1 回だけ失敗させる形は
/// script が `pcall` で握りつぶして続けられる（Santa 1 巡目の実測で 1 回の評価が 13〜53 秒）。
/// 時計は interrupt のたびに見る（間引くと、間引いた回数 × 重い組み込み関数の時間だけ超える）。
struct Budget {
    steps: AtomicUsize,
    tripped: AtomicU8,
    started: Mutex<Instant>,
    /// 壁時計の上限（ns。本番は [`MAX_LUAU_WALL`]。テストで時間切れを決定的に起こすために差し替える）。
    wall_nanos: AtomicU64,
}

impl Budget {
    fn new() -> Self {
        Self {
            steps: AtomicUsize::new(0),
            tripped: AtomicU8::new(TRIP_NONE),
            started: Mutex::new(Instant::now()),
            wall_nanos: AtomicU64::new(MAX_LUAU_WALL.as_nanos() as u64),
        }
    }

    fn wall(&self) -> Duration {
        Duration::from_nanos(self.wall_nanos.load(Ordering::Relaxed))
    }

    /// 直前の評価が時間の上限を超えたか。interrupt で観測した理由に加えて、評価の後に実測した時間でも見る
    /// （interrupt の来ないまま実行エラーで終わった評価や、先に回数で切れた評価も取りこぼさない）。
    fn exceeded_wall(&self) -> bool {
        self.overrun() == Some(Overrun::Time)
            || self
                .started
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .elapsed()
                > self.wall()
    }

    fn reset(&self) {
        self.steps.store(0, Ordering::Relaxed);
        self.tripped.store(TRIP_NONE, Ordering::Relaxed);
        *self.started.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    /// 直前の評価で予算が切れていればその理由。
    fn overrun(&self) -> Option<Overrun> {
        match self.tripped.load(Ordering::Relaxed) {
            TRIP_STEPS => Some(Overrun::Steps),
            TRIP_TIME => Some(Overrun::Time),
            _ => None,
        }
    }

    fn tick(&self) -> mlua::Result<VmState> {
        let tripped = self.tripped.load(Ordering::Relaxed);
        if tripped == TRIP_NONE {
            let n = self.steps.fetch_add(1, Ordering::Relaxed);
            if n >= MAX_LUAU_STEPS {
                self.tripped.store(TRIP_STEPS, Ordering::Relaxed);
            } else if self
                .started
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .elapsed()
                > self.wall()
            {
                self.tripped.store(TRIP_TIME, Ordering::Relaxed);
            } else {
                return Ok(VmState::Continue);
            }
        }
        Err(mlua::Error::RuntimeError(match self.overrun() {
            Some(Overrun::Time) => format!("repo icon: 時間の上限（{:?}）を超えた", self.wall()),
            _ => format!("repo icon: interrupt の上限（{MAX_LUAU_STEPS}）を超えた"),
        }))
    }
}

/// base から消す関数（読み込み・環境の差し替え・出力・GC の操作）。
const REMOVED_GLOBALS: &[&str] = &[
    "require",
    "load",
    "loadstring",
    "dofile",
    "loadfile",
    "getfenv",
    "setfenv",
    "print",
    "collectgarbage",
    "io",
    "os",
    "package",
    "debug",
];

struct IconVm {
    lua: Lua,
    budget: Arc<Budget>,
    render: RegistryKey,
}

impl IconVm {
    fn compile(chunk_name: &str, source: &str) -> Result<Self, String> {
        if source.len() > MAX_LUAU_SCRIPT_BYTES {
            return Err(format!(
                "script が大きすぎる（{} bytes、上限 {MAX_LUAU_SCRIPT_BYTES}）",
                source.len()
            ));
        }
        let e = |e: mlua::Error| e.to_string();
        let lua = Lua::new_with(StdLib::MATH, LuaOptions::default()).map_err(e)?;
        lua.set_memory_limit(MAX_LUAU_MEMORY_BYTES).map_err(e)?;
        let globals = lua.globals();
        for name in REMOVED_GLOBALS {
            globals.raw_set(*name, Value::Nil).map_err(e)?;
        }
        lua.sandbox(true).map_err(e)?;

        let budget = Arc::new(Budget::new());
        let tick = Arc::clone(&budget);
        lua.set_interrupt(move |_| tick.tick());

        budget.reset();
        let returned: Value = lua
            .load(source)
            .set_name(chunk_name)
            .set_mode(mlua::prelude::LuaChunkMode::Text)
            .eval()
            .map_err(e)?;
        // `return function(ctx) … end` か、global の `function render(ctx) … end`
        let render = match returned {
            Value::Function(f) => f,
            _ => match lua.globals().get::<Value>("render").map_err(e)? {
                Value::Function(f) => f,
                _ => return Err("render(ctx) が無い".to_string()),
            },
        };
        let render = lua.create_registry_value(render).map_err(e)?;
        Ok(Self {
            lua,
            budget,
            render,
        })
    }

    fn ctx_table(&self, ctx: &LuauIconCtx, phase: f32) -> mlua::Result<Table> {
        let rhythm = self.lua.create_table()?;
        rhythm.raw_set("active", phase_active(ctx))?;
        rhythm.raw_set("phase", phase)?;
        rhythm.set_readonly(true);
        let t = self.lua.create_table()?;
        t.raw_set("state", ctx.state.as_str())?;
        t.raw_set("sub_count", ctx.sub_count)?;
        t.raw_set("active", ctx.active)?;
        t.raw_set("theme", if ctx.dark { "dark" } else { "light" })?;
        t.raw_set("rhythm", rhythm)?;
        t.set_readonly(true);
        Ok(t)
    }

    fn eval(&self, ctx: &LuauIconCtx, phase: f32) -> Result<Vec<LuauPrimitive>, EvalError> {
        let e = EvalError::from_lua;
        // 前の評価のごみで上限に当たらないよう、使用量が上限の半分を超えていたら先に回収する
        if self.lua.used_memory() > MAX_LUAU_MEMORY_BYTES / 2 {
            self.lua.gc_collect().ok();
        }
        self.budget.reset();
        let f: mlua::Function = self.lua.registry_value(&self.render).map_err(e)?;
        let ctx_table = self.ctx_table(ctx, phase).map_err(e)?;
        match f.call::<Value>(ctx_table).map_err(e)? {
            Value::Table(list) => Ok(primitives_from_table(&list)),
            Value::Nil => Ok(Vec::new()),
            other => Err(EvalError {
                message: format!(
                    "render は図形の配列を返す（{} が返った）",
                    other.type_name()
                ),
                memory: false,
            }),
        }
    }
}

/// 評価の失敗。
struct EvalError {
    message: String,
    /// メモリの上限に当たった（ごみの量で揺れるので、同じ入力でも次は通りうる）。
    memory: bool,
}

impl EvalError {
    fn from_lua(e: mlua::Error) -> Self {
        let memory = matches!(e, mlua::Error::MemoryError(_));
        Self {
            message: e.to_string(),
            memory,
        }
    }
}

fn phase_active(ctx: &LuauIconCtx) -> bool {
    ctx.key().phase.is_some()
}

struct ProgramState {
    vm: IconVm,
    frames: HashMap<CtxKey, Arc<[LuauPrimitive]>>,
    evals: u64,
    warned: bool,
    /// 状態ごと（拍の位相を除いた鍵）の直前の成功結果。VM 時間を使い切った窓の間に返す
    /// （別の状態・別の面の絵を混ぜない）。
    last_good: HashMap<CtxKey, Arc<[LuauPrimitive]>>,
    /// VM 時間を数えている窓の始まりと、その窓で使った時間。
    window_start: Instant,
    spent: Duration,
    /// 窓あたりの VM 時間の上限（本番は [`MAX_VM_TIME_PER_WINDOW`]。テストで差し替える）。
    rate_budget: Duration,
    /// 時間の超過を一度起こした。読み直される（新しい program になる）まで評価しない。
    stopped: bool,
}

/// 読み込み済みの Luau アイコン。[`super::repo_icon::ResolvedRepoIcon::Luau`] が `Arc` で持つ。
pub struct LuauIconProgram {
    name: String,
    state: Mutex<ProgramState>,
}

impl std::fmt::Debug for LuauIconProgram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LuauIconProgram({})", self.name)
    }
}

impl LuauIconProgram {
    /// VM を作って script を評価する（top level も予算の中で走る）。`render` が無ければ `Err`。
    pub fn compile(name: &str, source: &str) -> Result<Self, String> {
        let vm = IconVm::compile(&format!("@{name}"), source)?;
        Ok(Self {
            name: name.to_string(),
            state: Mutex::new(ProgramState {
                vm,
                frames: HashMap::new(),
                evals: 0,
                warned: false,
                last_good: HashMap::new(),
                window_start: Instant::now(),
                spent: Duration::ZERO,
                rate_budget: MAX_VM_TIME_PER_WINDOW,
                stopped: false,
            }),
        })
    }

    /// `ctx` の図形。同じ量子化状態ならキャッシュを返す（VM を回さない）。失敗は空（何も描かない）。
    ///
    /// - 実行エラー・戻り値の型・interrupt の回数の超過は、同じ入力なら同じく失敗するので空をその鍵に
    ///   キャッシュする
    /// - メモリの失敗はごみの量で揺れるのでキャッシュしない（次の描画でもう一度試す）
    /// - 時間の超過（評価の後に実測した時間で決める。`pcall` で握りつぶされて成功に見えるものや、interrupt が
    ///   来ずに観測できなかったものも含む）を一度起こしたら、読み直されるまで評価せず、どの鍵にも何も描かない
    /// - この program が [`RATE_WINDOW`] の間に VM で使った時間が上限を超えていたら、窓が終わるまで VM を
    ///   回さず、同じ状態（拍の位相を除いた鍵）の直前の成功結果を返す。その状態で成功していなければ空
    ///   （別の状態・別の面の絵を混ぜない）。キャッシュには入れないので、窓が明けたら評価し直す
    pub fn primitives(&self, ctx: &LuauIconCtx) -> Arc<[LuauPrimitive]> {
        let key = ctx.key();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.stopped {
            return Arc::from(Vec::new());
        }
        if let Some(hit) = st.frames.get(&key) {
            return Arc::clone(hit);
        }
        let now = Instant::now();
        if now.saturating_duration_since(st.window_start) >= RATE_WINDOW {
            st.window_start = now;
            st.spent = Duration::ZERO;
        }
        if st.spent > st.rate_budget {
            return st
                .last_good
                .get(&key.without_phase())
                .map_or_else(|| Arc::from(Vec::new()), Arc::clone);
        }
        // script には量子化した位相を渡す（同じ鍵なら必ず同じ入力 = キャッシュと一致する）
        let phase = key.phase.map_or(0.0, |q| f32::from(q) / 256.0);
        st.evals += 1;
        let result = st.vm.eval(ctx, phase);
        // 時間の超過（`pcall` で握りつぶされて成功に見えるもの、interrupt が来ずに観測できなかったもの、先に回数で
        // 切れたものも含む。評価の後の実測で決める）を一度起こしたら、読み直されるまで止める。1 回の評価の最悪は
        // VM の予算では止められない（interrupt の無い一直線のコード）ので、繰り返させない
        if st.vm.budget.exceeded_wall() {
            st.stopped = true;
            st.frames.clear();
            st.last_good.clear();
            tracing::warn!(
                "repo icon {}: 時間の上限（{:?}）を超えたので、書き換えて読み直されるまで描かない",
                self.name,
                MAX_LUAU_WALL
            );
            return Arc::from(Vec::new());
        }
        let prims: Arc<[LuauPrimitive]> = match result {
            Ok(v) => {
                st.spent += now.elapsed();
                let prims: Arc<[LuauPrimitive]> = v.into();
                if st.last_good.len() >= MAX_CACHED_FRAMES {
                    st.last_good.clear();
                }
                st.last_good.insert(key.without_phase(), Arc::clone(&prims));
                prims
            }
            Err(err) => {
                if !st.warned {
                    st.warned = true;
                    tracing::warn!("repo icon {}: {}", self.name, err.message);
                }
                // 上限で止まった後のごみを回収しておく（この時間も窓の VM 時間に数える）
                st.vm.lua.gc_collect().ok();
                st.spent += now.elapsed();
                // メモリの失敗はごみの量で揺れるので鍵にキャッシュしない（次の描画でもう一度試す）
                if err.memory {
                    return Arc::from(Vec::new());
                }
                Arc::from(Vec::new())
            }
        };
        if st.frames.len() >= MAX_CACHED_FRAMES {
            st.frames.clear();
        }
        st.frames.insert(key, Arc::clone(&prims));
        prims
    }

    /// 窓あたりの VM 時間の上限を差し替える（テスト用）。
    #[cfg(test)]
    fn set_rate_budget_for_test(&self, budget: Duration) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rate_budget = budget;
    }

    /// 壁時計の上限を差し替える（テストで時間切れを決定的に起こす）。
    #[cfg(test)]
    fn set_wall_for_test(&self, wall: Duration) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.vm
            .budget
            .wall_nanos
            .store(wall.as_nanos() as u64, Ordering::Relaxed);
    }

    /// VM を実際に回した回数（テストでキャッシュを確かめる）。
    #[cfg(test)]
    fn evals(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).evals
    }
}

// ── 描画 ─────────────────────────────────────────────────────────────────────────────────────

/// Luau アイコンを描いた要素。描く図形が無ければ `None`（見えない空白を作らず文字だけにする）。
///
/// `gpui::canvas` は timer もフレーム要求もしない。`overflow_hidden` の箱に入れ、図形が一辺 `size_px` の
/// 外に出ない（隣の文字やクリック領域に掛からない）ようにする。
#[must_use]
pub fn render_luau_icon(
    program: &LuauIconProgram,
    size_px: f32,
    tint: Hsla,
    ctx: &LuauIconCtx,
    palette: IconPalette,
) -> Option<AnyElement> {
    let prims = program.primitives(ctx);
    if prims.is_empty() {
        return None;
    }
    let size = logical_px(size_px);
    Some(
        div()
            .size(size)
            .flex_shrink_0()
            .overflow_hidden()
            .child(
                canvas(
                    |_, _, _| (),
                    move |bounds: Bounds<Pixels>, (), window, _cx| {
                        paint_primitives(window, bounds, &prims, tint, palette);
                    },
                )
                .size_full(),
            )
            .into_any_element(),
    )
}

fn paint_primitives(
    window: &mut gpui::Window,
    bounds: Bounds<Pixels>,
    prims: &[LuauPrimitive],
    tint: Hsla,
    palette: IconPalette,
) {
    let w = bounds.size.width.as_f32();
    let h = bounds.size.height.as_f32();
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let side = w.min(h);
    let to_px = |(x, y): (f32, f32)| {
        point(
            bounds.origin.x + logical_px(x * w),
            bounds.origin.y + logical_px(y * h),
        )
    };
    for shape in prims.iter().flat_map(primitive_shapes) {
        let color = palette.resolve(shape.color, tint, shape.alpha);
        if color.a <= 0.004 || shape.points.len() < 2 {
            continue;
        }
        let path = match shape.stroke_width {
            None => {
                if shape.points.len() < 3 {
                    continue;
                }
                let mut b = PathBuilder::fill();
                let pts: Vec<_> = shape.points.iter().copied().map(to_px).collect();
                b.add_polygon(&pts, true);
                b.build()
            }
            Some(width) => {
                let width_px = (width * side).max(0.5);
                let mut b = PathBuilder::stroke(logical_px(width_px)).with_style(
                    PathStyle::Stroke(StrokeOptions {
                        line_width: width_px,
                        line_cap: LineCap::Round,
                        ..Default::default()
                    }),
                );
                b.move_to(to_px(shape.points[0]));
                for &p in &shape.points[1..] {
                    b.line_to(to_px(p));
                }
                if shape.closed {
                    b.close();
                }
                b.build()
            }
        };
        if let Ok(path) = path {
            window.paint_path(path, color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> LuauIconCtx {
        LuauIconCtx {
            state: IconState::Working,
            sub_count: 3,
            active: true,
            dark: true,
            rhythm: IconRhythm {
                active: true,
                phase: 0.5,
            },
        }
    }

    fn eval(src: &str) -> Vec<LuauPrimitive> {
        LuauIconProgram::compile("t.luau", src)
            .expect("compile できる")
            .primitives(&ctx())
            .to_vec()
    }

    /// 評価が返るまでの時間（UI を止めないことの確認）。
    fn eval_timed(src: &str) -> (Option<LuauIconProgram>, Duration) {
        let t = Instant::now();
        let p = LuauIconProgram::compile("t.luau", src).ok();
        if let Some(p) = &p {
            let _ = p.primitives(&ctx());
        }
        (p, t.elapsed())
    }

    #[test]
    fn both_script_forms_are_accepted() {
        let global = eval(
            r#"function render(ctx) return { { kind = "circle", x = 0.5, y = 0.5, r = 0.4 } } end"#,
        );
        let returned = eval(
            r#"return function(ctx) return { { kind = "circle", x = 0.5, y = 0.5, r = 0.4 } } end"#,
        );
        assert_eq!(global.len(), 1);
        assert_eq!(global, returned);
        assert!(
            LuauIconProgram::compile("t.luau", "local x = 1").is_err(),
            "render が無い"
        );
        assert!(
            LuauIconProgram::compile("t.luau", "function render(").is_err(),
            "構文エラー"
        );
    }

    #[test]
    fn ctx_is_passed_and_read_only() {
        let src = r#"
function render(ctx)
  assert(ctx.state == "working")
  assert(ctx.sub_count == 3)
  assert(ctx.active == true)
  assert(ctx.theme == "dark")
  assert(ctx.rhythm.active == true)
  assert(ctx.rhythm.phase == 0.5)
  return { { kind = "rect", x = 0, y = 0, w = 1, h = 1 } }
end"#;
        assert_eq!(eval(src).len(), 1);
        // ctx を書き換えようとする script は失敗する（何も描かない）
        assert!(eval(r#"function render(ctx) ctx.state = "x"; return { { kind = "rect", x = 0, y = 0, w = 1, h = 1 } } end"#).is_empty());
        assert!(eval(r#"function render(ctx) ctx.rhythm.phase = 1; return { { kind = "rect", x = 0, y = 0, w = 1, h = 1 } } end"#).is_empty());
    }

    #[test]
    fn sandbox_denies_io_os_and_require() {
        let src = r#"
function render(ctx)
  assert(io == nil, "io")
  assert(os == nil, "os")
  assert(require == nil, "require")
  assert(package == nil, "package")
  assert(debug == nil, "debug")
  assert(load == nil and loadstring == nil and dofile == nil and loadfile == nil, "load")
  assert(getfenv == nil and setfenv == nil, "fenv")
  assert(math.sin ~= nil, "math は使える")
  return { { kind = "rect", x = 0, y = 0, w = 1, h = 1 } }
end"#;
        assert_eq!(eval(src).len(), 1);
        for bad in [
            r#"function render() io.open("/etc/passwd") return {} end"#,
            r#"function render() os.execute("true") return {} end"#,
            r#"function render() require("x") return {} end"#,
            r#"function render() math.floor = nil return {} end"#,
        ] {
            assert!(eval(&format!("{bad}\n")).is_empty(), "{bad}");
        }
    }

    #[test]
    fn infinite_loop_and_deep_recursion_are_cut_quickly() {
        for src in [
            "function render() while true do end end",
            "function render() local function f(n) return f(n + 1) + 1 end return f(0) end",
            // top level の無限ループは読み込みで止まる
            "while true do end\nfunction render() return {} end",
        ] {
            let (p, took) = eval_timed(src);
            if let Some(p) = p {
                assert!(p.primitives(&ctx()).is_empty(), "{src}");
            }
            assert!(took < Duration::from_millis(500), "{src}: {took:?}");
        }
    }

    /// Santa 1 巡目で見つかった穴: 時間の上限が 256 回ごとにしか見られず、1 回きりなので `pcall` で
    /// 握りつぶして続けられた（実測で 1 回の評価が 13〜53 秒）。上限は一度切れたら切れたまま。
    #[test]
    fn pcall_cannot_swallow_the_budget() {
        for src in [
            // 共通の接頭辞を持つ 256 KiB の文字列の比較（1 回は memcmp）を pcall の中で回し続ける
            "local s = 'x' for i = 1, 18 do s = s .. s end local a, b = s .. 'a', s .. 'b'\nfunction render() while true do pcall(function() while true do local _ = a < b end end) end end",
            "local s = 'x' for i = 1, 18 do s = s .. s end local a, b = s .. 'a', s .. 'b'\nfunction render() while true do xpcall(function() while true do local _ = a < b end end, function() while true do end end) end end",
            "function render() local function f() while true do pcall(f) end end f() end",
            "while true do pcall(function() while true do end end) end\nfunction render() return {} end",
        ] {
            let (p, took) = eval_timed(src);
            if let Some(p) = p {
                assert!(p.primitives(&ctx()).is_empty(), "{src}");
            }
            assert!(took < Duration::from_millis(150), "{src}: {took:?}");
        }
    }

    #[test]
    fn bytecode_is_never_loaded() {
        // 先頭が制御文字や bytecode の版番号に見える UTF-8 を、mlua の既定（自動判定）は bytecode として
        // 読む。Luau は bytecode を検証しないので、12 byte で process が落ちた（Santa 2 巡目）
        let src = "\u{6}\u{3}\u{7f}\u{7f}\u{7f}\u{7f}AAAA\u{1}\u{2}";
        // text として読めば構文エラーになる（bytecode として読むと未定義動作 = 落ちるか別のエラー）
        for bad in [src, "\u{6}\u{3}"] {
            match LuauIconProgram::compile("t.luau", bad) {
                Err(e) => assert!(e.contains("syntax error"), "{bad:?}: {e}"),
                Ok(_) => panic!("{bad:?} は読めない"),
            }
        }
    }

    #[test]
    fn only_math_is_loaded() {
        // string / table の組み込み関数には 1 回の呼び出しが interrupt を挟まずに長く走るもの（plain の
        // find は長さの積、比較関数なしの sort は長い文字列の memcmp の連続）があるので、math 以外は読み込まない。
        // 比較と連結（`==` / `..` / `#`）は使える
        let src = r#"
function render(ctx)
  assert(string == nil, "string")
  assert(table == nil, "table")
  assert(coroutine == nil and bit32 == nil and utf8 == nil and buffer == nil, "その他")
  assert(math.sin ~= nil, "math")
  assert(not pcall(function() return ("a"):rep(2) end), "文字列の method も無い")
  assert(ctx.state .. "" == "working")
  return { { kind = "rect", x = 0, y = 0, w = 1, h = 1 } }
end"#;
        assert_eq!(eval(src).len(), 1);
    }

    #[test]
    fn vm_time_per_second_is_capped_and_serves_the_last_good_frame() {
        // 上限まで回る評価・成功と失敗を交互に返す評価でも、1 秒あたりの VM 時間に上限がある。
        // 上限を 0 にして決定的にする: 1 回回したら、その窓の間は VM を回さず直前の成功結果を返す
        let p = LuauIconProgram::compile(
            "t.luau",
            r#"function render(ctx) return { { kind = "circle", x = 0.5, y = 0.5, r = ctx.rhythm.phase * 0.5 } } end"#,
        )
        .unwrap();
        p.set_rate_budget_for_test(Duration::ZERO);
        let mut c = ctx();
        let first = p.primitives(&c);
        assert_eq!(first.len(), 1);
        for i in 1..20u8 {
            c.rhythm.phase = f32::from(i) / 20.0;
            let got = p.primitives(&c);
            assert!(
                Arc::ptr_eq(&got, &first),
                "使い切ったら同じ状態の直前の成功結果"
            );
        }
        assert_eq!(p.evals(), 1, "使い切ったら VM を回さない");
        // 別の状態・別の面（active が違う）の絵は出さない（その状態で成功していなければ空）
        let mut other = c;
        other.state = IconState::Idle;
        assert!(p.primitives(&other).is_empty(), "別の状態");
        let mut other = c;
        other.active = false;
        assert!(p.primitives(&other).is_empty(), "別の面");
        assert_eq!(p.evals(), 1);

        // 実時間: 毎回上限まで回る script を新しい鍵で 40 回呼んでも、合計は窓の上限 + 1 回ぶんに収まる
        let heavy =
            LuauIconProgram::compile("t.luau", "function render() while true do end end").unwrap();
        let t = Instant::now();
        for i in 0..40u8 {
            c.rhythm.phase = f32::from(i) / 40.0;
            assert!(heavy.primitives(&c).is_empty());
        }
        assert!(
            t.elapsed() < Duration::from_millis(150),
            "{:?}",
            t.elapsed()
        );
        assert!(heavy.evals() < 40, "{}", heavy.evals());
    }

    #[test]
    fn memory_errors_are_not_cached_and_garbage_is_collected_under_pressure() {
        // 64 本 × 64 点の poly は契約の内側。評価のたびのごみで 2 MiB に当たらないよう、使用量が上限の
        // 半分を超えたら評価の前に回収する（Santa 3 巡目: 回収しないと約 25% の鍵が空になった）
        let p = LuauIconProgram::compile(
            "t.luau",
            r#"function render(ctx)
  local out = {}
  for i = 1, 64 do
    local pts = {}
    for j = 1, 64 do pts[j] = { j / 64, (i + ctx.rhythm.phase) / 65 } end
    out[i] = { kind = "poly", points = pts, closed = false, stroke = "accent" }
  end
  return out
end"#,
        )
        .unwrap();
        p.set_wall_for_test(Duration::from_secs(60));
        p.set_rate_budget_for_test(Duration::from_secs(600));
        let mut c = ctx();
        for n in 0..600u32 {
            c.sub_count = n;
            assert_eq!(p.primitives(&c).len(), 64, "{n} 回目");
        }

        // メモリの失敗はごみの量で揺れるので、同じ鍵でもキャッシュしない（次の描画でもう一度試す）
        let oom = LuauIconProgram::compile(
            "t.luau",
            "function render() local s = 'x' for i = 1, 40 do s = s .. s end return {} end",
        )
        .unwrap();
        oom.set_wall_for_test(Duration::from_secs(60));
        oom.set_rate_budget_for_test(Duration::from_secs(600));
        assert!(oom.primitives(&ctx()).is_empty());
        assert!(oom.primitives(&ctx()).is_empty());
        assert_eq!(oom.evals(), 2);
    }

    #[test]
    fn step_overruns_are_cached_and_a_time_overrun_stops_the_program() {
        let src = r#"function render(ctx)
  if ctx.state == "working" then while true do end end
  return { { kind = "rect", x = 0, y = 0, w = 1, h = 1 } }
end"#;
        let mut busy = ctx();
        busy.rhythm = IconRhythm::STILL;
        // 回数で切れる（壁時計を長くして決定的に）: 同じ鍵はキャッシュから空を返す
        let p = LuauIconProgram::compile("t.luau", src).unwrap();
        p.set_wall_for_test(Duration::from_secs(60));
        p.set_rate_budget_for_test(Duration::from_secs(60));
        assert!(p.primitives(&busy).is_empty());
        assert!(p.primitives(&busy).is_empty());
        assert_eq!(p.evals(), 1, "回数の超過は同じ鍵にキャッシュする");
        assert_eq!(p.primitives(&LuauIconCtx::default()).len(), 1);

        // 時間で切れる（壁時計を 0 に）: 機械の混み具合で揺れるので、同じ鍵でももう一度試す
        let slow = LuauIconProgram::compile("t.luau", src).unwrap();
        slow.set_rate_budget_for_test(Duration::from_secs(60));
        let idle = LuauIconCtx::default();
        assert_eq!(slow.primitives(&idle).len(), 1);
        slow.set_wall_for_test(Duration::ZERO);
        assert!(slow.primitives(&busy).is_empty());
        assert_eq!(slow.evals(), 2);
        // 時間の超過を一度起こしたら、読み直されるまで評価しない（成功していた鍵も描かない）。
        // 1 回の評価の最悪は VM の予算で止められない（interrupt の無い一直線のコード）ので、繰り返させない
        slow.set_wall_for_test(Duration::from_secs(60));
        assert!(slow.primitives(&busy).is_empty());
        assert!(slow.primitives(&idle).is_empty(), "成功していた鍵も止める");
        let mut other = idle;
        other.sub_count = 7;
        assert!(slow.primitives(&other).is_empty());
        assert_eq!(slow.evals(), 2, "止めた後は VM を回さない");
    }

    /// Santa 5 巡目: interrupt の来ないまま実行エラーで終わる評価（一直線のコードの末尾でエラー）や、先に回数で
    /// 切れた評価は、interrupt で時間の超過を観測できず止まらなかった。止めるかは評価の後に実測した時間で決める
    #[test]
    fn a_slow_evaluation_stops_the_program_even_without_an_interrupt() {
        // interrupt が 1 度も来ずに実行エラーで終わる（関数の入口では interrupt は来ない）
        let p =
            LuauIconProgram::compile("t.luau", "function render() local z = nil + 1 end").unwrap();
        p.set_rate_budget_for_test(Duration::from_secs(60));
        p.set_wall_for_test(Duration::ZERO);
        let mut c = ctx();
        assert!(p.primitives(&c).is_empty());
        c.rhythm.phase = 0.9;
        assert!(p.primitives(&c).is_empty());
        assert_eq!(
            p.evals(),
            1,
            "実測で上限を超えたら、interrupt が無くても止める"
        );
    }

    #[test]
    fn memory_limit_is_enforced() {
        for src in [
            "function render() local s = 'x' for i = 1, 40 do s = s .. s end return {} end",
            "function render() local t = {} for i = 1, 1e9 do t[i] = {i} end return t end",
            "function render() local t = {} for i = 1, 20 do t[i] = {} for j = 1, 1000 do t[i][j] = { j } end end return t end",
        ] {
            let (p, took) = eval_timed(src);
            assert!(
                p.expect("compile できる").primitives(&ctx()).is_empty(),
                "{src}"
            );
            assert!(took < Duration::from_millis(500), "{src}: {took:?}");
        }
        let big = format!(
            "function render() return {{}} end\n--{}",
            "x".repeat(MAX_LUAU_SCRIPT_BYTES)
        );
        assert!(
            LuauIconProgram::compile("t.luau", &big).is_err(),
            "サイズ上限"
        );
    }

    #[test]
    fn same_quantized_state_hits_the_cache() {
        let p = LuauIconProgram::compile(
            "t.luau",
            r#"function render(ctx) return { { kind = "circle", x = 0.5, y = 0.5, r = ctx.rhythm.phase * 0.5 } } end"#,
        )
        .unwrap();
        let mut c = ctx();
        let a = p.primitives(&c);
        let b = p.primitives(&c);
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(p.evals(), 1);
        // 1/256 未満の位相の差は同じ鍵
        c.rhythm.phase = 0.5 + 0.001;
        let _ = p.primitives(&c);
        assert_eq!(p.evals(), 1);
        c.rhythm.phase = 0.75;
        let _ = p.primitives(&c);
        assert_eq!(p.evals(), 2);
        // 拍が止まっていれば位相は無視（paused も止める）
        c.rhythm = IconRhythm::STILL;
        let _ = p.primitives(&c);
        c.rhythm = IconRhythm {
            active: false,
            phase: 0.3,
        };
        let _ = p.primitives(&c);
        assert_eq!(p.evals(), 3);
        c.state = IconState::Paused;
        c.rhythm = IconRhythm {
            active: true,
            phase: 0.1,
        };
        let _ = p.primitives(&c);
        c.rhythm.phase = 0.9;
        let _ = p.primitives(&c);
        assert_eq!(p.evals(), 4);
    }

    #[test]
    fn paused_script_sees_still_rhythm() {
        let src = r#"function render(ctx)
  assert(ctx.rhythm.active == false and ctx.rhythm.phase == 0)
  return { { kind = "rect", x = 0, y = 0, w = 1, h = 1 } }
end"#;
        let p = LuauIconProgram::compile("t.luau", src).unwrap();
        let mut c = ctx();
        c.state = IconState::Paused;
        assert_eq!(p.primitives(&c).len(), 1);
    }

    #[test]
    fn many_evaluations_do_not_exhaust_memory() {
        let p = LuauIconProgram::compile(
            "t.luau",
            r#"function render(ctx)
  local out = {}
  for i = 1, 32 do out[i] = { kind = "line", x1 = 0, y1 = i / 32, x2 = 1, y2 = ctx.rhythm.phase } end
  return out
end"#,
        )
        .unwrap();
        // 壁時計・VM 時間の上限で切れると、メモリの検査にならない（並列の test で揺れる）
        p.set_wall_for_test(Duration::from_secs(60));
        p.set_rate_budget_for_test(Duration::from_secs(600));
        let mut c = ctx();
        for n in 0..2_000u32 {
            c.sub_count = n;
            assert_eq!(p.primitives(&c).len(), 32, "{n} 回目");
        }
    }

    #[test]
    fn primitive_limits_and_non_finite_guards() {
        let many = eval(
            r#"function render() local t = {} for i = 1, 200 do t[i] = { kind = "circle", x = 0.5, y = 0.5, r = 0.1 } end return t end"#,
        );
        assert_eq!(many.len(), MAX_LUAU_PRIMITIVES);
        let got = eval(
            r#"function render() return {
  { kind = "circle", x = 0/0, y = 0.5, r = 0.1 },
  { kind = "circle", x = 0.5, y = 1/0, r = 0.1 },
  { kind = "circle", x = 0.5, y = 0.5, r = 0.1, width = 0/0 },
  { kind = "circle", x = 0.5, y = 0.5 },
  { kind = "circle", x = "a", y = 0.5, r = 0.1 },
  { kind = "circle", x = 0.5, y = 0.5, r = 0.1, fill = "no-such-color" },
  { kind = "star", x = 0.5, y = 0.5 },
  "not a table",
  { kind = "circle", x = 5, y = -3, r = 9, width = 99, alpha = 7 },
} end"#,
        );
        assert_eq!(
            got.len(),
            1,
            "壊れた図形は捨て、範囲外は clamp する: {got:?}"
        );
        let LuauPrimitive::Circle { x, y, r, paint } = got[0] else {
            panic!()
        };
        assert_eq!((x, y, r), (1.0, 0.0, 1.0));
        assert_eq!(paint.width, MAX_WIDTH);
        assert_eq!(paint.alpha, 1.0);

        let pts = |n: usize| {
            (0..n)
                .map(|i| format!("{{{}, 0.5}}", i as f32 / n as f32))
                .collect::<Vec<_>>()
                .join(",")
        };
        let ok = eval(&format!(
            r#"function render() return {{ {{ kind = "poly", points = {{ {} }}, closed = true }} }} end"#,
            pts(MAX_POLY_POINTS)
        ));
        assert_eq!(ok.len(), 1);
        let too_many = eval(&format!(
            r#"function render() return {{ {{ kind = "poly", points = {{ {} }} }} }} end"#,
            pts(MAX_POLY_POINTS + 1)
        ));
        assert!(too_many.is_empty());
        let nan_pt = eval(
            r#"function render() return { { kind = "poly", points = { {0, 0}, {0/0, 1}, {1, 1} } } } end"#,
        );
        assert!(nan_pt.is_empty());
    }

    #[test]
    fn long_strings_in_the_result_are_rejected_before_reading() {
        // 色・kind の文字列は短い（`#RRGGBBAA` で 9 byte）。長い文字列を UTF-8 検査・trim・小文字化すると
        // VM の予算の外で時間を食う（Santa 4 巡目: 1 MiB × 128 回で 1 回 57〜93ms）ので、読む前に捨てる
        let p = LuauIconProgram::compile(
            "t.luau",
            r#"
local pad = " "
for i = 1, 18 do pad = pad .. pad end
local color = pad .. "accent"
local kind = pad .. "circle"
function render()
  local out = {}
  for i = 1, 32 do out[#out + 1] = { kind = "circle", x = 0.5, y = 0.5, r = 0.1, fill = color, stroke = color } end
  for i = 1, 32 do out[#out + 1] = { kind = kind, x = 0.5, y = 0.5, r = 0.1 } end
  return out
end"#,
        )
        .unwrap();
        assert!(p.primitives(&ctx()).is_empty(), "長い文字列の図形は捨てる");
        // 前後の空白が少しあるだけの短い指定は通る
        assert_eq!(
            eval(r#"function render() return { { kind = " circle ", x = 0.5, y = 0.5, r = 0.1, fill = " Accent " } } end"#).len(),
            1
        );
    }

    #[test]
    fn metamethods_on_the_result_are_not_run() {
        // rawget で読むので __index は走らない（kind が無い図形として捨てる）
        let got = eval(
            r#"function render()
  local p = setmetatable({}, { __index = function() while true do end end })
  return { p, { kind = "rect", x = 0, y = 0, w = 1, h = 1 } }
end"#,
        );
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn all_kinds_and_colors_parse() {
        let got = eval(
            r##"function render() return {
  { kind = "circle", x = 0.5, y = 0.5, r = 0.4, fill = "accent", stroke = "muted", width = 0.1, alpha = 0.5 },
  { kind = "rect", x = 0.1, y = 0.1, w = 0.8, h = 0.8, stroke = "#ff000080" },
  { kind = "line", x1 = 0, y1 = 0, x2 = 1, y2 = 1, color = "warning" },
  { kind = "poly", points = { {0, 0}, {1, 0}, {0.5, 1} }, closed = true, fill = "#00ff00" },
  { kind = "ring", x = 0.5, y = 0.5, r = 0.3, start = 0, sweep = math.pi, stroke = "info" },
  { kind = "arc", x = 0.5, y = 0.5, r = 0.3, start = 0, ["end"] = math.pi / 2, color = "success" },
} end"##,
        );
        assert_eq!(got.len(), 6);
        assert!(matches!(
            got[0],
            LuauPrimitive::Circle { paint: Paint { fill: Some(IconColor::Accent), stroke: Some(IconColor::Muted), alpha, .. }, .. } if alpha == 0.5
        ));
        assert!(matches!(
            got[2],
            LuauPrimitive::Line {
                color: IconColor::Warning,
                ..
            }
        ));
        let LuauPrimitive::Arc { sweep, color, .. } = got[5] else {
            panic!()
        };
        assert!((sweep - std::f32::consts::FRAC_PI_2).abs() < 1e-5);
        assert_eq!(color, IconColor::Success);
    }

    #[test]
    fn colors_parse_and_resolve_with_tint_alpha() {
        assert_eq!(
            parse_color("#ff0000"),
            Some(IconColor::Rgba([1.0, 0.0, 0.0, 1.0]))
        );
        assert_eq!(
            parse_color("#00000080").map(|c| match c {
                IconColor::Rgba(v) => (v[3] * 255.0).round() as u8,
                _ => 0,
            }),
            Some(128)
        );
        assert_eq!(parse_color("Accent"), Some(IconColor::Accent));
        assert_eq!(parse_color("#fff"), None);
        assert_eq!(parse_color("#gg0000"), None);
        assert_eq!(parse_color("pink"), None);

        let palette = IconPalette::default();
        let tint = Hsla {
            h: 0.3,
            s: 0.5,
            l: 0.5,
            a: 0.5,
        };
        let c = palette.resolve(IconColor::Tint, tint, 1.0);
        assert_eq!((c.h, c.a), (0.3, 0.5), "tint の色、不透明度は tint.a");
        let c = palette.resolve(IconColor::Accent, tint, 0.5);
        assert!((c.a - 0.25).abs() < 1e-6, "最終 alpha に tint.a を掛ける");
        let c = palette.resolve(IconColor::Rgba([1.0, 0.0, 0.0, 0.5]), tint, 1.0);
        assert!((c.a - 0.25).abs() < 1e-6);
    }

    #[test]
    fn shapes_stay_inside_the_unit_square() {
        let circle = LuauPrimitive::Circle {
            x: 0.9,
            y: 0.5,
            r: 0.5,
            paint: Paint {
                fill: None,
                stroke: None,
                width: 0.1,
                alpha: 1.0,
            },
        };
        let shapes = primitive_shapes(&circle);
        assert_eq!(shapes.len(), 1, "色の指定が無ければ tint で塗る");
        assert_eq!(shapes[0].stroke_width, None);
        assert_eq!(shapes[0].color, IconColor::Tint);
        assert!(
            shapes[0]
                .points
                .iter()
                .all(|&(x, y)| (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y))
        );

        let both = LuauPrimitive::Rect {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
            paint: Paint {
                fill: Some(IconColor::Accent),
                stroke: Some(IconColor::Muted),
                width: 0.1,
                alpha: 1.0,
            },
        };
        let shapes = primitive_shapes(&both);
        assert_eq!(shapes.len(), 2, "塗りの上に線");
        assert_eq!(shapes[1].stroke_width, Some(0.1));

        let open = LuauPrimitive::Poly {
            points: vec![(0.0, 0.0), (1.0, 1.0), (0.0, 1.0)],
            closed: false,
            paint: Paint {
                fill: Some(IconColor::Info),
                stroke: None,
                width: 0.1,
                alpha: 1.0,
            },
        };
        let shapes = primitive_shapes(&open);
        assert_eq!(shapes.len(), 1);
        assert_eq!(shapes[0].stroke_width, Some(0.1), "開いた poly は線");
        assert_eq!(shapes[0].color, IconColor::Info);

        let half = LuauPrimitive::Arc {
            x: 0.5,
            y: 0.5,
            r: 0.4,
            start: 0.0,
            sweep: std::f32::consts::PI,
            color: IconColor::Tint,
            width: 0.1,
            alpha: 1.0,
        };
        let pts = &primitive_shapes(&half)[0].points;
        assert_eq!(pts.len(), 25, "半周 = 24 分割");
        let (lx, ly) = *pts.last().unwrap();
        assert!(
            (lx - 0.1).abs() < 1e-5 && (ly - 0.5).abs() < 1e-5,
            "時計回りに左端へ"
        );
        assert!(pts[12].1 > 0.85, "画面の下側を通る（y 下向き）");
    }

    #[test]
    fn beat_phase_wraps_and_guards() {
        assert_eq!(beat_phase(0.0, 60.0), 0.0);
        assert!((beat_phase(1.25, 60.0) - 0.25).abs() < 1e-6);
        assert!((beat_phase(0.75, 120.0) - 0.5).abs() < 1e-6);
        assert_eq!(beat_phase(f64::NAN, 60.0), 0.0);
        assert_eq!(beat_phase(1.0, 0.0), 0.0);
        assert_eq!(IconRhythm::sample(false, 1.25, 60.0), IconRhythm::STILL);
        assert!(IconRhythm::sample(true, 1.25, 60.0).active);
    }
}
