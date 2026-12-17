//! Lanes サイドバー 3 層（`1×8` / `PROCESSINGS`（Selected 展開）/ `PAUSED`）の calculation 群。
//!
//! 描画（`lanes_panel`）から切り離した純粋関数だけを置く:
//! - [`display_repo_name`]: Repo slug を決定論的に表示名へ（略語テーブルなし）
//! - `PROCESSINGS` の並び（ピン → needs_you → 熱対流）と、ホバー中の並び凍結
//! - `vp-rhythm` の半拍（既定 82.7 BPM ≈ 363ms、Live Editor の `rhythm.bpm` に連動）で席替えする
//!   FLIP グライドの補間（イージングは [`super::ambient_path::viscous_drag`]）
//! - 通電ネオン ON / スイッチ OFF（消灯ネオン管）の明度
//! - Selected カードの地トークン（`Tier` / `~dirty` / `↑↓` / `merged`）とセッションチップ

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::daemon_wire::{LaneSessionsWire, SubStatusWire};

// ── 表示名 ──────────────────────────────────────────────────────────────────────────────────

/// Repo slug を表示名にする（calculation）。
///
/// - 前後の空白を除いて空なら `""`
/// - 大文字か空白を含むなら、ユーザーが明示的に付けた名前としてそのまま返す
/// - `.` を含むなら（`anycreative.tech` 等）ドメイン名としてそのまま返す
/// - それ以外は `-` / `_` で分け、各語の先頭 1 文字だけを大文字にして空白で繋ぐ
#[must_use]
pub fn display_repo_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed
        .chars()
        .any(|c| c.is_uppercase() || c.is_whitespace())
        || trimmed.contains('.')
    {
        return trimmed.to_string();
    }
    trimmed
        .split(['-', '_'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect::<String>(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ── 熱対流（Warmth） ────────────────────────────────────────────────────────────────────────

/// 熱量の半減期（4 時間）。
pub const WARMTH_HALF_LIFE_MS: u64 = 4 * 60 * 60 * 1000;
/// コンソール入力のように連打される熱イベントをまとめる窓（この間の再加熱は無視する）。
pub const WARMTH_COALESCE_MS: u64 = 60 * 1000;

/// 熱イベントの種類。select_lane（チラ見）は熱イベントではないので、ここに無い。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeatKind {
    /// `PAUSED` からの起床
    Resume,
    /// チャットのプロンプト送信
    ChatSubmit,
    /// コンソールへの入力（キー入力ごとに来るので窓でまとめる）
    ConsoleInput,
    /// needs_you（awaiting_input / wire 未読）の発生
    NeedsYou,
}

impl HeatKind {
    /// 1 回の加熱量。
    #[must_use]
    pub const fn weight(self) -> f64 {
        match self {
            Self::Resume => 1.0,
            Self::ChatSubmit => 1.0,
            Self::ConsoleInput => 0.5,
            Self::NeedsYou => 0.75,
        }
    }

    /// 窓でまとめるか（連打される種類だけ）。
    #[must_use]
    pub const fn coalesces(self) -> bool {
        matches!(self, Self::ConsoleInput)
    }
}

/// `heat_score` を `last_heat_ms` から `now_ms` まで指数減衰させた値。
#[must_use]
pub fn decayed_heat(heat_score: f64, last_heat_ms: u64, now_ms: u64) -> f64 {
    if !heat_score.is_finite() || heat_score <= 0.0 {
        return 0.0;
    }
    let elapsed = now_ms.saturating_sub(last_heat_ms) as f64;
    heat_score * 0.5_f64.powf(elapsed / WARMTH_HALF_LIFE_MS as f64)
}

// ── PROCESSINGS の並び ──────────────────────────────────────────────────────────────────────

/// 並びを決めるための稼働 Repo 1 件ぶんの入力（data）。
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessingSortKey {
    pub path: String,
    /// その Repo が持つピンの最小番号（`1..=8`）。
    pub min_pin_slot: Option<usize>,
    /// その Repo のどれかの lane が needs_you。
    pub needs_you: bool,
    /// いまの熱量（減衰済み）。
    pub warmth: f64,
}

/// `PROCESSINGS` の Repo の並び（calculation）。
///
/// 1. ピンを持つ Repo が最上段（`min_pin_slot` 昇順）
/// 2. ピン無し（`#9+`）は needs_you の帯が先、帯の中は熱量の降順
/// 3. 同点は入力順（= `ordered_repos` の順）を保つ（安定ソート）
#[must_use]
pub fn order_processing_repos(keys: &[ProcessingSortKey]) -> Vec<String> {
    let mut indexed: Vec<(usize, &ProcessingSortKey)> = keys.iter().enumerate().collect();
    indexed.sort_by(|(ia, a), (ib, b)| {
        match (a.min_pin_slot, b.min_pin_slot) {
            (Some(pa), Some(pb)) => pa.cmp(&pb),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => b
                .needs_you
                .cmp(&a.needs_you)
                .then_with(|| b.warmth.total_cmp(&a.warmth)),
        }
        .then_with(|| ia.cmp(ib))
    });
    indexed.into_iter().map(|(_, k)| k.path.clone()).collect()
}

/// Repo 内の lane の並びの段（calculation）。ピン番号昇順 → lead → sub-lane（名前順）。
/// 返り値をそのまま sort key に使う。
#[must_use]
pub fn lane_order_key(pin: Option<usize>, is_sub: bool, name: &str) -> (u8, usize, String) {
    match pin {
        Some(n) => (0, n, String::new()),
        None => (if is_sub { 2 } else { 1 }, 0, name.to_string()),
    }
}

/// ホバー中に凍結した並びへ、最新の並びを当てる（calculation）。
/// 凍結時にあって今も稼働している Repo は凍結時の位置のまま、新しく現れた Repo は最新の順で末尾へ。
#[must_use]
pub fn apply_frozen_order(frozen: &[String], latest: &[String]) -> Vec<String> {
    let mut out: Vec<String> = frozen
        .iter()
        .filter(|p| latest.contains(p))
        .cloned()
        .collect();
    for p in latest {
        if !out.contains(p) {
            out.push(p.clone());
        }
    }
    out
}

// ── FLIP グライド（vp-rhythm 半拍） ─────────────────────────────────────────────────────────

/// 既定テンポでの席替えの長さ = `vp-rhythm` の半拍（60 / 82.7 / 2 ≈ 0.363s）。
pub const FLIP_GLIDE_DURATION: Duration = Duration::from_millis(363);

/// `bpm` の半拍（`60 / bpm / 2` 秒）。`bpm` は `vp-rhythm` の範囲に収め、非有限・0 以下は既定 82.7。
#[must_use]
pub fn flip_glide_duration_for_bpm(bpm: f32) -> Duration {
    let bpm = super::ambient_path::safe_bpm(bpm);
    Duration::from_secs_f32(60.0 / bpm / 2.0)
}
/// アニメーションの 1 コマ。
pub const FLIP_FRAME: Duration = Duration::from_millis(16);

/// 1 要素の席替え（data）。`from_dy` は「新しい位置から見た、動き始めの縦ずれ」。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlipTrack {
    pub from_dy: f32,
    pub started_at: Instant,
    /// 滑り切るまでの長さ（作った時点の半拍）。
    pub duration: Duration,
}

impl FlipTrack {
    /// 既定テンポの半拍（[`FLIP_GLIDE_DURATION`]）で滑る席替え。
    #[must_use]
    pub fn new(from_dy: f32, started_at: Instant) -> Self {
        Self {
            from_dy,
            started_at,
            duration: FLIP_GLIDE_DURATION,
        }
    }

    /// ライブの `bpm` の半拍（[`flip_glide_duration_for_bpm`]）で滑る席替え。
    #[must_use]
    pub fn with_bpm(from_dy: f32, started_at: Instant, bpm: f32) -> Self {
        Self {
            from_dy,
            started_at,
            duration: flip_glide_duration_for_bpm(bpm),
        }
    }

    /// `now` での縦ずれ（`from_dy → 0`）。終わっていれば `None`。
    #[must_use]
    pub fn offset_at(&self, now: Instant) -> Option<f32> {
        let elapsed = now.saturating_duration_since(self.started_at);
        if elapsed >= self.duration {
            return None;
        }
        let u = elapsed.as_secs_f32() / self.duration.as_secs_f32().max(1e-3);
        // 粘性イージング `1 - (1 - u)^2.15`（ツリーのスイープと同じ式）
        Some(self.from_dy * (1.0 - super::ambient_path::viscous_drag(u)))
    }
}

/// 前のコマで測った要素の縦位置（data）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeasuredRow {
    pub top: f32,
    pub height: f32,
}

/// 並びが変わったときの、各要素の動き始めのずれを求める（calculation）。
///
/// - 新しい位置は、先頭の要素の旧 top を基点に、新しい順で旧 height と `gap` を積んで決める
///   （並び替えでは高さは変わらない）
/// - 旧位置は「旧 top + 走っている途中のずれ」= いま見えている位置。途中で並びが反転しても
///   見えている位置から滑り直すので、跳ばない
/// - 測れていない要素（新しく現れた等）と、ずれが 0.5px 未満の要素は動かさない
#[must_use]
pub fn compute_flip_starts(
    prev_order: &[String],
    measured: &HashMap<String, MeasuredRow>,
    current_offsets: &HashMap<String, f32>,
    new_order: &[String],
    gap: f32,
) -> HashMap<String, f32> {
    let mut out = HashMap::new();
    let Some(base) = prev_order
        .iter()
        .find_map(|k| measured.get(k).map(|m| m.top))
    else {
        return out;
    };
    let mut cursor = base;
    for key in new_order {
        let Some(m) = measured.get(key) else {
            continue;
        };
        let new_top = cursor;
        cursor += m.height + gap;
        let visible_old = m.top + current_offsets.get(key).copied().unwrap_or(0.0);
        let dy = visible_old - new_top;
        if dy.is_finite() && dy.abs() >= 0.5 {
            out.insert(key.clone(), dy);
        }
    }
    out
}

// ── 視界外の Selected だけ見える位置へ（Q3） ─────────────────────────────────────────────

/// 縦の範囲（data）。`top <= bottom` の window 座標。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VSpan {
    pub top: f32,
    pub bottom: f32,
}

/// Selected カードの「見えていれば十分」とみなす上端からの高さ（root 行 1 本ぶん）。
pub const REVEAL_HEAD_PX: f32 = 28.0;

/// focus が切り替わったとき、Selected カードを見える位置へ寄せるスクロール量を求める（calculation）。
///
/// - `viewport`: スクロール領域の範囲、`item`: スクロール前の座標での Selected カードの範囲
///   （GPUI の `ScrollHandle::bounds_for_item` と同じ座標系）
/// - `offset_y`: いまのスクロール量（下へ進むほど負）、`max_offset_y`: スクロールできる量（正）
/// - カードの見出し（上端から [`REVEAL_HEAD_PX`]）が見えていれば `None`（スクロール位置を動かさない）
/// - 上に外れていれば上端を合わせる。下に外れていれば、収まるカードは下端を合わせ、
///   viewport より高いカードは上端を合わせる（見出しを消さない）
/// - 結果は `[-max_offset_y, 0]` に収め、動きが 0.5px 未満なら `None`
#[must_use]
pub fn reveal_scroll_offset(
    viewport: VSpan,
    item: VSpan,
    offset_y: f32,
    max_offset_y: f32,
) -> Option<f32> {
    let vp_h = viewport.bottom - viewport.top;
    if !vp_h.is_finite()
        || vp_h <= 0.0
        || !item.top.is_finite()
        || !item.bottom.is_finite()
        || !offset_y.is_finite()
        || !max_offset_y.is_finite()
    {
        return None;
    }
    let item_h = (item.bottom - item.top).max(0.0);
    let vis_top = item.top + offset_y;
    let head = item_h.min(REVEAL_HEAD_PX);
    if vis_top >= viewport.top && vis_top + head <= viewport.bottom {
        return None;
    }
    let align_top = viewport.top - item.top;
    let target = if vis_top < viewport.top {
        align_top
    } else {
        // 収まるなら下端合わせ（動きが小さい）、収まらないなら上端合わせ
        (viewport.bottom - item.bottom).max(align_top)
    };
    let target = target.clamp(-max_offset_y.max(0.0), 0.0);
    ((target - offset_y).abs() >= 0.5).then_some(target)
}

// ── 通電ネオン ON / スイッチ OFF ────────────────────────────────────────────────────────────

/// lane の発光状態（calculation の結果）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NeonState {
    /// 選択中の 1 lane。通電して光る。
    On,
    /// 非選択。器具（ガラス管）は見えるが消灯。`pilot` なら小さなパイロット球だけ灯す。
    Off { pilot: bool },
}

/// 非選択 lane のタイトルの不透明度。
pub const NEON_OFF_TITLE_ALPHA: f32 = 0.78;
/// 非選択 lane の地メタ・アイコンの不透明度。
pub const NEON_OFF_META_ALPHA: f32 = 0.52;
/// 非選択 lane の通常の PresenceDot・バッジの不透明度。
pub const NEON_OFF_DOT_ALPHA: f32 = 0.48;
/// 消灯ガラス管の輪郭の不透明度（`surface_border_subtle` に掛ける）。
pub const NEON_OFF_OUTLINE_ALPHA: f32 = 0.45;
/// 消灯ガラス管の暗面の不透明度（`surface_bg_subtle` に掛ける）。
pub const NEON_OFF_FILL_ALPHA: f32 = 0.28;
/// 通電中の lane の `PresenceDot` を囲む外周リング（`◉`、`brand_primary`）の張り出し。
/// dot の外側に暗い隙間を挟んで 1px のリングを描く（8px dot なら外径 13px）。
/// リングは dot の箱に重ねるだけで、行のレイアウト（幅・高さ・幹の X）は変えない。
pub const DOT_SELECTION_RING_OUTSET_PX: f32 = 2.5;

/// 外周リングの外径（calculation）。
#[must_use]
pub fn dot_selection_ring_diameter(dot_diameter_px: f32) -> f32 {
    dot_diameter_px + DOT_SELECTION_RING_OUTSET_PX * 2.0
}

/// dot の真下から子へ下ろす縦幹の生え際を、何 px 下げるか（calculation）。
/// 通電中はリングの下端から生やし、内側の暗い隙間を幹が貫かないようにする。
#[must_use]
pub const fn dot_ring_stub_drop(neon: NeonState) -> f32 {
    if neon.is_on() {
        DOT_SELECTION_RING_OUTSET_PX
    } else {
        0.0
    }
}

/// lane の発光状態を決める（calculation）。選択中の 1 lane だけ `On`。非選択でも
/// needs_you か wire 未読があればパイロット球を灯す。
#[must_use]
pub const fn lane_neon(is_active: bool, needs_you: bool, wire_unread: usize) -> NeonState {
    if is_active {
        NeonState::On
    } else {
        NeonState::Off {
            pilot: needs_you || wire_unread > 0,
        }
    }
}

impl NeonState {
    #[must_use]
    pub const fn is_on(self) -> bool {
        matches!(self, Self::On)
    }

    /// PresenceDot / `you`・`W{n}` バッジの不透明度。通電中とパイロット球は 1.0。
    #[must_use]
    pub const fn signal_alpha(self) -> f32 {
        match self {
            Self::On | Self::Off { pilot: true } => 1.0,
            Self::Off { pilot: false } => NEON_OFF_DOT_ALPHA,
        }
    }

    /// タイトルの不透明度。
    #[must_use]
    pub const fn title_alpha(self) -> f32 {
        match self {
            Self::On => 1.0,
            Self::Off { .. } => NEON_OFF_TITLE_ALPHA,
        }
    }

    /// 地メタ・アイコンの不透明度。
    #[must_use]
    pub const fn meta_alpha(self) -> f32 {
        match self {
            Self::On => 1.0,
            Self::Off { .. } => NEON_OFF_META_ALPHA,
        }
    }
}

// ── 子の状態・数のグルーピングドット ─────────────────────────────────────────────────────

/// 子ドット 1 粒の色の種類（data）。宣言順 = 重要度順（`Ord` で並べると `NeedsYou` が先頭）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChildDotTone {
    /// needs_you か wire 未読がある（最優先）。
    NeedsYou,
    /// 稼働中。
    Working,
    /// 待機中。
    Idle,
}

/// 子ドットの標準の上限。超えた分は `+n` で添える。
pub const CHILD_DOTS_MAX: usize = 5;

/// sub-lane 1 本のドットの色を決める（calculation）。needs_you / wire 未読が working より先。
#[must_use]
pub const fn child_dot_tone(needs_you: bool, wire_unread: usize, working: bool) -> ChildDotTone {
    if needs_you || wire_unread > 0 {
        ChildDotTone::NeedsYou
    } else if working {
        ChildDotTone::Working
    } else {
        ChildDotTone::Idle
    }
}

/// 親の行に並べる子の状態・数の集計（data）。sub-lane のカプセルと稼働中 Subagent のカプセルの 2 群。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChildDotsSummary {
    /// sub-lane ごとのドット。重要度順（NeedsYou → Working → Idle）にソート済み。
    pub sub_lanes: Vec<ChildDotTone>,
    /// 稼働中の Subagent の数。
    pub running_subagents: usize,
}

impl ChildDotsSummary {
    /// sub-lane のドットを重要度順に並べて集計を作る（calculation）。
    #[must_use]
    pub fn new(mut sub_lanes: Vec<ChildDotTone>, running_subagents: usize) -> Self {
        sub_lanes.sort();
        Self {
            sub_lanes,
            running_subagents,
        }
    }

    /// 両方 0 件なら何も描かない。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sub_lanes.is_empty() && self.running_subagents == 0
    }
}

/// 先頭 `max_dots` 個と、溢れた個数を返す（calculation）。
#[must_use]
pub fn visible_dots_and_overflow<T>(items: &[T], max_dots: usize) -> (&[T], usize) {
    let shown = items.len().min(max_dots);
    (&items[..shown], items.len() - shown)
}

/// 総数を「描く粒の数」と「溢れた数」に分ける（calculation）。
#[must_use]
pub const fn capped_count_and_overflow(total: usize, max_dots: usize) -> (usize, usize) {
    let shown = if total < max_dots { total } else { max_dots };
    (shown, total - shown)
}

/// 地ワンライナーの明度（data）。`body` は now・地メタ・区切り、`word` は状態語。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TailAlpha {
    pub body: f32,
    pub word: f32,
}

impl TailAlpha {
    /// 何も落とさない（通電中と同じ）。
    pub const FULL: Self = Self {
        body: 1.0,
        word: 1.0,
    };
}

/// 地ワンライナーの明度を決める（calculation）。消灯中は地を落とすが、パイロット球の lane の
/// `you` だけは明度 1.0 で灯す。
#[must_use]
pub fn tail_alpha(neon: NeonState, status_text: &str) -> TailAlpha {
    let body = neon.meta_alpha();
    let word = if status_text == "you" {
        neon.signal_alpha()
    } else {
        body
    };
    TailAlpha { body, word }
}

/// コンソールへの書き込みのうち、見ているだけの操作（alt-screen のホイールが送る矢印キー、
/// 画面クリアの `0x0c`）か（calculation）。これは熱イベントにしない。
#[must_use]
pub fn is_passive_console_bytes(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return true;
    }
    let mut rest = bytes;
    while !rest.is_empty() {
        if rest[0] == 0x0c {
            rest = &rest[1..];
            continue;
        }
        match rest {
            [0x1b, b'[' | b'O', b'A' | b'B', tail @ ..] => rest = tail,
            _ => return false,
        }
    }
    true
}

// ── 1×8 ストリップとフォーカス帯 ───────────────────────────────────────────────────────────

/// 1×8 ストリップで、選択中でもホバー中でもないセルの Repo アイコンの不透明度。
pub const PIN_ICON_DIM_ALPHA: f32 = 0.72;

/// ストリップ直下の 1 行フォーカス帯に何を出すか（data）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinReadout {
    /// ピンが 1 つも無く、ホバーも無い。帯ごと出さない（高さを使わない）。
    Hidden,
    /// ピンはあるが、ホバーも選択中のピンも無い。控えめな操作ガイドを出す。
    Guide,
    /// ピン留め済みのスロット。`hovered` はホバー由来か（false なら選択中のピン由来）。
    Pinned { slot: usize, hovered: bool },
    /// ホバー中の空き枠。「アクティブ Lane をピン留め」の案内を出す。
    EmptySlot { slot: usize },
}

/// フォーカス帯の対象を決める（calculation）。ホバー中のスロットが最優先、無ければ選択中のピン。
/// `filled[i]` はスロット `i` がピン留め済みか。範囲外の `hovered` / `active` は無視する。
#[must_use]
pub fn resolve_pin_readout(
    hovered: Option<usize>,
    active: Option<usize>,
    filled: &[bool],
) -> PinReadout {
    let is_filled = |slot: usize| filled.get(slot).copied().unwrap_or(false);
    if let Some(slot) = hovered.filter(|slot| *slot < filled.len()) {
        return if is_filled(slot) {
            PinReadout::Pinned {
                slot,
                hovered: true,
            }
        } else {
            PinReadout::EmptySlot { slot }
        };
    }
    if let Some(slot) = active.filter(|slot| is_filled(*slot)) {
        return PinReadout::Pinned {
            slot,
            hovered: false,
        };
    }
    if filled.iter().any(|f| *f) {
        PinReadout::Guide
    } else {
        PinReadout::Hidden
    }
}

/// セルの `on_hover` を受けてホバー中のスロットを更新する（calculation）。入った時はそのスロット、
/// 出た時は「今ホバー中として持っているのが自分」の時だけ外す（隣のセルへの移動で、先に来た
/// 隣の enter を後から来た自分の leave が消さないように）。
#[must_use]
pub fn next_hovered_pin_slot(current: Option<usize>, slot: usize, entered: bool) -> Option<usize> {
    if entered {
        Some(slot)
    } else if current == Some(slot) {
        None
    } else {
        current
    }
}

/// フォーカス帯の状態語（calculation）: `offline` → `you` → `run` → `ready` → `idle` の優先順。
/// ストリップのセルは文字を持たないので、帯では短い 5 語に揃える（稼働の種類は出さない）。
#[must_use]
pub fn pin_readout_word(
    offline: bool,
    needs_you: bool,
    working: bool,
    status_text: &str,
) -> &'static str {
    if offline {
        "offline"
    } else if needs_you || status_text == "you" {
        "you"
    } else if working {
        "run"
    } else if status_text == "ready" {
        "ready"
    } else {
        "idle"
    }
}

/// 1×8 セルの外枠が表す状態（data）。色はテーマのトークンへ描画側で写す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinBorderTone {
    /// 応答待ち: `semantic_error`（赤）。
    NeedsYou,
    /// 稼働中: `semantic_info`（青）。
    Working,
    /// 完了報告済み: `semantic_success`（緑）。
    Ready,
    /// 待機・選択中: `surface_border`。
    ActiveIdle,
    /// 待機・非選択: `surface_border_subtle`（消灯の輪郭）。
    InactiveIdle,
    /// lane が見つからない: `surface_border_subtle`（セルごと `opacity(0.45)`）。
    Offline,
}

/// 外枠の状態を決める（calculation）。優先順: `offline` → `needs_you` → `working` → `ready` →
/// 待機（選択中 / 非選択）。`ready` は `status_text == "ready"`。
#[must_use]
pub fn pin_deck_cell_border_tone(
    offline: bool,
    needs_you: bool,
    working: bool,
    status_text: &str,
    active: bool,
) -> PinBorderTone {
    if offline {
        PinBorderTone::Offline
    } else if needs_you || status_text == "you" {
        PinBorderTone::NeedsYou
    } else if working {
        PinBorderTone::Working
    } else if status_text == "ready" {
        PinBorderTone::Ready
    } else if active {
        PinBorderTone::ActiveIdle
    } else {
        PinBorderTone::InactiveIdle
    }
}

/// 外枠の不透明度（calculation）。応答待ちは選択に関わらず 1.0、稼働中は選択 1.0 / 非選択 0.65、
/// ready は 0.85 / 0.55、待機の非選択は消灯の輪郭（[`NEON_OFF_OUTLINE_ALPHA`]）。
#[must_use]
pub fn pin_border_tone_alpha(tone: PinBorderTone, active: bool) -> f32 {
    match (tone, active) {
        (PinBorderTone::Working, false) => 0.65,
        (PinBorderTone::Ready, true) => 0.85,
        (PinBorderTone::Ready, false) => 0.55,
        (PinBorderTone::InactiveIdle, _) => NEON_OFF_OUTLINE_ALPHA,
        _ => 1.0,
    }
}

/// セルの Repo アイコンの不透明度（calculation）。選択中・ホバー中は 1.0、それ以外は控えめ。
#[must_use]
pub fn pin_icon_alpha(emphasized: bool) -> f32 {
    if emphasized { 1.0 } else { PIN_ICON_DIM_ALPHA }
}

/// アイコンを持たない Repo のモノグラム（calculation）。表示名の最初の英数字（Unicode の文字・数字）を
/// 大文字で 1 文字。無ければ `#`。
#[must_use]
pub fn pin_monogram(display_name: &str) -> String {
    display_name
        .chars()
        .find(|c| c.is_alphanumeric())
        .map_or_else(|| "#".to_string(), |c| c.to_uppercase().collect())
}

// ── Selected カードの地トークン ─────────────────────────────────────────────────────────────

/// `SubStatusWire` を地のコンパクトトークンにする（calculation）。
/// 並び: `Tier X` → `~dirty` → `↑ahead` → `↓behind` → `merged`（0 や欠けは出さない）。
#[must_use]
pub fn sub_status_tokens(sub: &SubStatusWire) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(tier) = sub
        .diff_tier
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        out.push(format!("Tier {tier}"));
    }
    if sub.dirty_count > 0 {
        out.push(format!("~{}", sub.dirty_count));
    }
    if sub.ahead > 0 {
        out.push(format!("↑{}", sub.ahead));
    }
    if sub.behind > 0 {
        out.push(format!("↓{}", sub.behind));
    }
    if sub.is_merged {
        out.push("merged".to_string());
    }
    out
}

/// セッションチップ 1 つ（data）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionChip {
    pub key: u32,
    pub label: String,
    pub selected: bool,
    pub running: bool,
    /// lane の root（Lead）session か。チップ先頭に地側の `Compass` を添える。
    pub is_root: bool,
}

/// lane のセッションが 2 つ以上あるときだけ、チップ列を作る（calculation）。
/// `tui` は `Console`、それ以外は `Chat`。`selected` は UI で focus 中の session。
#[must_use]
pub fn session_chips(reg: Option<&LaneSessionsWire>, ui_focused: u32) -> Vec<SessionChip> {
    let Some(reg) = reg else {
        return Vec::new();
    };
    if reg.sessions.len() < 2 {
        return Vec::new();
    }
    reg.sessions
        .iter()
        .map(|s| SessionChip {
            key: s.key,
            label: format!(
                "#{} {}",
                s.key,
                if s.mode == "tui" { "Console" } else { "Chat" }
            ),
            selected: s.key == ui_focused,
            running: s.progress.as_ref().is_some_and(|p| p.phase == "working"),
            is_root: s.key == reg.root,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon_wire::LaneSessionEntryWire;

    #[test]
    fn display_repo_name_title_cases_slugs_and_keeps_user_names_and_domains() {
        assert_eq!(display_repo_name("vantage-point"), "Vantage Point");
        assert_eq!(display_repo_name("creo-ui"), "Creo Ui");
        assert_eq!(display_repo_name("creo-id-admin"), "Creo Id Admin");
        assert_eq!(display_repo_name("lnx"), "Lnx");
        assert_eq!(display_repo_name("8-control"), "8 Control");
        assert_eq!(display_repo_name("snake_case_repo"), "Snake Case Repo");
        assert_eq!(display_repo_name("anycreative.tech"), "anycreative.tech");
        assert_eq!(display_repo_name("chronista.club"), "chronista.club");
        assert_eq!(display_repo_name("My Repo"), "My Repo");
        assert_eq!(display_repo_name("myRepo"), "myRepo");
        assert_eq!(display_repo_name("  creo-ui  "), "Creo Ui");
        assert_eq!(display_repo_name("--a__b-"), "A B");
        assert_eq!(display_repo_name("   "), "");
        assert_eq!(display_repo_name(""), "");
    }

    #[test]
    fn decayed_heat_halves_every_four_hours_and_rejects_bad_scores() {
        assert!((decayed_heat(2.0, 0, 0) - 2.0).abs() < 1e-9);
        assert!((decayed_heat(2.0, 0, WARMTH_HALF_LIFE_MS) - 1.0).abs() < 1e-9);
        assert!((decayed_heat(2.0, 0, 2 * WARMTH_HALF_LIFE_MS) - 0.5).abs() < 1e-9);
        // 時計が戻っても増えない
        assert!((decayed_heat(2.0, 1000, 0) - 2.0).abs() < 1e-9);
        assert_eq!(decayed_heat(f64::NAN, 0, 0), 0.0);
        assert_eq!(decayed_heat(-1.0, 0, 0), 0.0);
    }

    fn key(path: &str, pin: Option<usize>, needs_you: bool, warmth: f64) -> ProcessingSortKey {
        ProcessingSortKey {
            path: path.into(),
            min_pin_slot: pin,
            needs_you,
            warmth,
        }
    }

    #[test]
    fn processing_order_puts_pins_first_then_needs_you_band_then_warmth() {
        let keys = vec![
            key("/cold", None, false, 0.1),
            key("/pin3", Some(3), false, 0.0),
            key("/hot", None, false, 5.0),
            key("/asking", None, true, 0.0),
            key("/pin1", Some(1), false, 0.0),
            key("/warm", None, false, 1.0),
        ];
        assert_eq!(
            order_processing_repos(&keys),
            vec!["/pin1", "/pin3", "/asking", "/hot", "/warm", "/cold"]
        );
    }

    #[test]
    fn processing_order_is_stable_for_ties() {
        let keys = vec![
            key("/b", None, false, 0.0),
            key("/a", None, false, 0.0),
            key("/c", None, true, 1.0),
            key("/d", None, true, 1.0),
        ];
        assert_eq!(order_processing_repos(&keys), vec!["/c", "/d", "/b", "/a"]);
    }

    #[test]
    fn lane_order_key_sorts_pins_then_lead_then_subs_by_name() {
        let mut lanes = [
            ("zeta", true, None),
            ("lead", false, None),
            ("alpha", true, None),
            ("pinned-sub", true, Some(5)),
            ("pinned-other", true, Some(2)),
        ];
        lanes.sort_by_key(|(name, is_sub, pin)| lane_order_key(*pin, *is_sub, name));
        let names: Vec<&str> = lanes.iter().map(|(n, _, _)| *n).collect();
        assert_eq!(
            names,
            vec!["pinned-other", "pinned-sub", "lead", "alpha", "zeta"]
        );
    }

    #[test]
    fn frozen_order_keeps_positions_drops_gone_and_appends_new() {
        let frozen = vec!["/a".to_string(), "/b".into(), "/c".into()];
        let latest = vec!["/new".to_string(), "/c".into(), "/a".into()];
        assert_eq!(
            apply_frozen_order(&frozen, &latest),
            vec!["/a", "/c", "/new"]
        );
        assert_eq!(apply_frozen_order(&[], &latest), latest);
    }

    #[test]
    fn flip_glide_is_half_beat_of_vp_rhythm() {
        let half_beat_ms = 60_000.0 / super::super::ambient_path::RHYTHM_BPM / 2.0;
        assert!((FLIP_GLIDE_DURATION.as_millis() as f64 - half_beat_ms).abs() < 1.0);
        // 既定 82.7 BPM の半拍は定数と一致する
        let live = flip_glide_duration_for_bpm(82.7);
        assert!((live.as_secs_f64() * 1000.0 - half_beat_ms).abs() < 1.0);
    }

    #[test]
    fn flip_glide_follows_live_bpm_and_guards_broken_values() {
        assert!((flip_glide_duration_for_bpm(120.0).as_secs_f32() - 0.25).abs() < 1e-4);
        assert!((flip_glide_duration_for_bpm(60.0).as_secs_f32() - 0.5).abs() < 1e-4);
        let default = flip_glide_duration_for_bpm(82.7);
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.0, -5.0] {
            assert_eq!(flip_glide_duration_for_bpm(bad), default, "bpm={bad}");
        }
        // 範囲外は 30..=240 BPM に収める（半拍 1.0s .. 0.125s）
        assert!((flip_glide_duration_for_bpm(1.0).as_secs_f32() - 1.0).abs() < 1e-4);
        assert!((flip_glide_duration_for_bpm(9_999.0).as_secs_f32() - 0.125).abs() < 1e-4);
    }

    #[test]
    fn flip_track_with_bpm_uses_its_own_duration() {
        let t0 = Instant::now();
        let fast = FlipTrack::with_bpm(40.0, t0, 120.0);
        assert_eq!(fast.duration, flip_glide_duration_for_bpm(120.0));
        assert!(fast.offset_at(t0 + Duration::from_millis(200)).is_some());
        assert_eq!(fast.offset_at(t0 + Duration::from_millis(250)), None);
        let compat = FlipTrack::new(40.0, t0);
        assert_eq!(compat.duration, FLIP_GLIDE_DURATION);
    }

    #[test]
    fn flip_track_glides_from_dy_to_zero_and_ends() {
        let t0 = Instant::now();
        let track = FlipTrack::new(40.0, t0);
        assert_eq!(track.offset_at(t0), Some(40.0));
        let mid = track
            .offset_at(t0 + FLIP_GLIDE_DURATION / 2)
            .expect("still running");
        assert!(mid > 0.0 && mid < 40.0);
        assert_eq!(track.offset_at(t0 + FLIP_GLIDE_DURATION), None);
    }

    fn measured(rows: &[(&str, f32, f32)]) -> HashMap<String, MeasuredRow> {
        rows.iter()
            .map(|(k, top, height)| {
                (
                    (*k).to_string(),
                    MeasuredRow {
                        top: *top,
                        height: *height,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn flip_starts_swap_two_rows_by_their_heights() {
        // a(高さ 20) と b(高さ 30) が gap 2 で縦並び → b, a に入れ替え
        let prev = vec!["a".to_string(), "b".into()];
        let m = measured(&[("a", 100.0, 20.0), ("b", 122.0, 30.0)]);
        let next = vec!["b".to_string(), "a".into()];
        let starts = compute_flip_starts(&prev, &m, &HashMap::new(), &next, 2.0);
        // b: 新 top 100、旧 122 → +22 から滑る
        assert!((starts["b"] - 22.0).abs() < 1e-4);
        // a: 新 top 100 + 30 + 2 = 132、旧 100 → -32 から滑る
        assert!((starts["a"] + 32.0).abs() < 1e-4);
    }

    #[test]
    fn flip_starts_resume_from_visible_position_and_skip_unmeasured() {
        let prev = vec!["a".to_string(), "b".into()];
        let m = measured(&[("a", 100.0, 20.0), ("b", 122.0, 30.0)]);
        // a は途中で +10 ずれて見えている（反転の途中）
        let offsets: HashMap<String, f32> = [("a".to_string(), 10.0)].into_iter().collect();
        let next = vec!["new".to_string(), "a".into(), "b".into()];
        let starts = compute_flip_starts(&prev, &m, &offsets, &next, 2.0);
        // new は測れていないので動かさない（基点にも数えない）
        assert!(!starts.contains_key("new"));
        // a: 新 top 100、見えている位置 110 → +10 から滑り直す
        assert!((starts["a"] - 10.0).abs() < 1e-4);
        // b: 位置が変わらないので動かさない
        assert!(!starts.contains_key("b"));
        // 何も測れていなければ空
        assert!(compute_flip_starts(&prev, &HashMap::new(), &offsets, &next, 2.0).is_empty());
    }

    #[test]
    fn dot_selection_ring_stays_inside_row_padding_and_keeps_trunk_x() {
        use crate::ui::lanes_tree::{
            LANE_ROW_BORDER_PX, LEAD_DOT_DIAMETER_PX, LEAD_ROW_PAD_LEFT_PX, SUB_ROW_PAD_LEFT_PX,
            TREE_L2_TRUNK_X,
        };
        // リングは行の左 padding の内側に収まる（枠線に食い込まない）
        const { assert!(DOT_SELECTION_RING_OUTSET_PX < LEAD_ROW_PAD_LEFT_PX) };
        const { assert!(DOT_SELECTION_RING_OUTSET_PX < SUB_ROW_PAD_LEFT_PX) };
        // 8px dot なら外径 13px（内側に暗い隙間 + 1px のリング）
        assert_eq!(dot_selection_ring_diameter(LEAD_DOT_DIAMETER_PX), 13.0);
        // 第 2 段の幹 X は dot の中心のまま（リングはレイアウトを動かさない）
        assert_eq!(
            TREE_L2_TRUNK_X,
            LANE_ROW_BORDER_PX + LEAD_ROW_PAD_LEFT_PX + LEAD_DOT_DIAMETER_PX * 0.5
        );
    }

    #[test]
    fn tree_stub_drops_below_the_ring_only_when_neon_is_on() {
        assert_eq!(
            dot_ring_stub_drop(NeonState::On),
            DOT_SELECTION_RING_OUTSET_PX
        );
        assert_eq!(dot_ring_stub_drop(NeonState::Off { pilot: false }), 0.0);
        assert_eq!(dot_ring_stub_drop(NeonState::Off { pilot: true }), 0.0);
    }

    #[test]
    fn neon_lights_only_the_selected_lane_and_pilots_needs_you_or_wire() {
        assert_eq!(lane_neon(true, true, 3), NeonState::On);
        assert_eq!(lane_neon(false, false, 0), NeonState::Off { pilot: false });
        assert_eq!(lane_neon(false, true, 0), NeonState::Off { pilot: true });
        assert_eq!(lane_neon(false, false, 2), NeonState::Off { pilot: true });

        assert_eq!(NeonState::On.signal_alpha(), 1.0);
        assert_eq!(NeonState::Off { pilot: true }.signal_alpha(), 1.0);
        assert_eq!(
            NeonState::Off { pilot: false }.signal_alpha(),
            NEON_OFF_DOT_ALPHA
        );
        // パイロット球でも本体（タイトル・地）は消灯のまま
        assert_eq!(
            NeonState::Off { pilot: true }.title_alpha(),
            NEON_OFF_TITLE_ALPHA
        );
        assert_eq!(
            NeonState::Off { pilot: true }.meta_alpha(),
            NEON_OFF_META_ALPHA
        );
        assert_eq!(NeonState::On.title_alpha(), 1.0);
    }

    #[test]
    fn tail_alpha_keeps_pilot_you_lit_and_dims_the_rest_when_off() {
        let on = tail_alpha(NeonState::On, "you");
        assert_eq!(on, TailAlpha::FULL);
        let pilot_you = tail_alpha(NeonState::Off { pilot: true }, "you");
        assert_eq!(pilot_you.word, 1.0);
        assert_eq!(pilot_you.body, NEON_OFF_META_ALPHA);
        // パイロットでも you 以外の状態語は地と同じ明度
        let pilot_working = tail_alpha(NeonState::Off { pilot: true }, "working");
        assert_eq!(pilot_working.word, NEON_OFF_META_ALPHA);
        // パイロットでない you（wire 未読も awaiting も無い）は消灯の dot と同じ
        let dark_you = tail_alpha(NeonState::Off { pilot: false }, "you");
        assert_eq!(dark_you.word, NEON_OFF_DOT_ALPHA);
    }

    #[test]
    fn passive_console_bytes_are_wheel_arrows_and_clear_only() {
        assert!(is_passive_console_bytes(b"\x1b[A\x1b[A\x1b[A"));
        assert!(is_passive_console_bytes(b"\x1bOB\x1bOB"));
        assert!(is_passive_console_bytes(&[0x0c]));
        assert!(is_passive_console_bytes(b""));
        assert!(!is_passive_console_bytes(b"ls\r"));
        assert!(!is_passive_console_bytes(b"\x1b[A\r"));
        assert!(!is_passive_console_bytes(b"\x1b[C"));
        assert!(!is_passive_console_bytes(b"\x1b["));
    }

    #[test]
    fn pin_readout_prefers_hovered_slot_over_active_pin() {
        let filled = [true, false, true, false, false, false, false, false];
        assert_eq!(
            resolve_pin_readout(Some(2), Some(0), &filled),
            PinReadout::Pinned {
                slot: 2,
                hovered: true
            }
        );
        // ホバーが空き枠なら、選択中のピンがあっても空き枠の案内
        assert_eq!(
            resolve_pin_readout(Some(1), Some(0), &filled),
            PinReadout::EmptySlot { slot: 1 }
        );
    }

    #[test]
    fn pin_readout_falls_back_to_active_pin_then_guide_then_hidden() {
        let filled = [true, false, true, false, false, false, false, false];
        assert_eq!(
            resolve_pin_readout(None, Some(2), &filled),
            PinReadout::Pinned {
                slot: 2,
                hovered: false
            }
        );
        // 選択中が空き枠を指していても（ありえないが）ピン扱いしない
        assert_eq!(
            resolve_pin_readout(None, Some(1), &filled),
            PinReadout::Guide
        );
        assert_eq!(resolve_pin_readout(None, None, &filled), PinReadout::Guide);
        let none = [false; 8];
        assert_eq!(resolve_pin_readout(None, None, &none), PinReadout::Hidden);
        // ピンが無くても空き枠のホバーは案内を出す
        assert_eq!(
            resolve_pin_readout(Some(4), None, &none),
            PinReadout::EmptySlot { slot: 4 }
        );
        // 範囲外は無視
        assert_eq!(
            resolve_pin_readout(Some(9), Some(9), &filled),
            PinReadout::Guide
        );
    }

    #[test]
    fn hovered_pin_slot_leave_only_clears_its_own_slot() {
        assert_eq!(next_hovered_pin_slot(None, 3, true), Some(3));
        assert_eq!(next_hovered_pin_slot(Some(2), 3, true), Some(3));
        assert_eq!(next_hovered_pin_slot(Some(3), 3, false), None);
        // 隣（3）の enter が先に来た後の、自分（2）の leave は 3 を消さない
        assert_eq!(next_hovered_pin_slot(Some(3), 2, false), Some(3));
        assert_eq!(next_hovered_pin_slot(None, 2, false), None);
    }

    #[test]
    fn pin_readout_word_uses_five_words_in_priority_order() {
        assert_eq!(pin_readout_word(true, true, true, "you"), "offline");
        assert_eq!(pin_readout_word(false, true, true, "ready"), "you");
        assert_eq!(pin_readout_word(false, false, false, "you"), "you");
        assert_eq!(pin_readout_word(false, false, true, "testing"), "run");
        assert_eq!(pin_readout_word(false, false, true, "ready"), "run");
        assert_eq!(pin_readout_word(false, false, false, "ready"), "ready");
        assert_eq!(pin_readout_word(false, false, false, "stopped"), "idle");
    }

    #[test]
    fn pin_border_tone_priority_is_offline_you_working_ready_idle() {
        use PinBorderTone as T;
        assert_eq!(
            pin_deck_cell_border_tone(true, true, true, "ready", true),
            T::Offline
        );
        assert_eq!(
            pin_deck_cell_border_tone(false, true, true, "ready", false),
            T::NeedsYou
        );
        assert_eq!(
            pin_deck_cell_border_tone(false, false, false, "you", false),
            T::NeedsYou
        );
        assert_eq!(
            pin_deck_cell_border_tone(false, false, true, "ready", true),
            T::Working
        );
        assert_eq!(
            pin_deck_cell_border_tone(false, false, false, "ready", false),
            T::Ready
        );
        assert_eq!(
            pin_deck_cell_border_tone(false, false, false, "idle", true),
            T::ActiveIdle
        );
        assert_eq!(
            pin_deck_cell_border_tone(false, false, false, "idle", false),
            T::InactiveIdle
        );
    }

    #[test]
    fn pin_border_alpha_keeps_needs_you_bright_and_dims_inactive_states() {
        use PinBorderTone as T;
        let eq = |a: f32, b: f32| (a - b).abs() < f32::EPSILON;
        assert!(eq(pin_border_tone_alpha(T::NeedsYou, false), 1.0));
        assert!(eq(pin_border_tone_alpha(T::NeedsYou, true), 1.0));
        assert!(eq(pin_border_tone_alpha(T::Working, true), 1.0));
        assert!(eq(pin_border_tone_alpha(T::Working, false), 0.65));
        assert!(eq(pin_border_tone_alpha(T::Ready, true), 0.85));
        assert!(eq(pin_border_tone_alpha(T::Ready, false), 0.55));
        assert!(eq(pin_border_tone_alpha(T::ActiveIdle, true), 1.0));
        assert!(eq(
            pin_border_tone_alpha(T::InactiveIdle, false),
            NEON_OFF_OUTLINE_ALPHA
        ));
        assert!(eq(pin_border_tone_alpha(T::Offline, false), 1.0));
    }

    #[test]
    fn pin_icon_alpha_dims_only_unemphasized_cells() {
        assert!((pin_icon_alpha(true) - 1.0).abs() < f32::EPSILON);
        assert!((pin_icon_alpha(false) - PIN_ICON_DIM_ALPHA).abs() < f32::EPSILON);
    }

    #[test]
    fn pin_monogram_takes_first_alphanumeric_uppercased() {
        assert_eq!(pin_monogram("Vantage Point"), "V");
        assert_eq!(pin_monogram("  creo-memories"), "C");
        assert_eq!(pin_monogram(".dotfiles"), "D");
        assert_eq!(pin_monogram("日本語"), "日");
        assert_eq!(pin_monogram("42-lab"), "4");
        assert_eq!(pin_monogram(""), "#");
        assert_eq!(pin_monogram(" -_ "), "#");
    }

    #[test]
    fn sub_status_tokens_show_only_nonzero_signals_in_order() {
        let sub = SubStatusWire {
            branch: Some("wip/x".into()),
            dirty_count: 3,
            ahead: 2,
            behind: 1,
            has_upstream: true,
            last_commit: String::new(),
            is_merged: true,
            diff_tier: Some("B".into()),
            tier_reasons: vec![],
        };
        assert_eq!(
            sub_status_tokens(&sub),
            vec!["Tier B", "~3", "↑2", "↓1", "merged"]
        );
        let quiet = SubStatusWire {
            branch: None,
            dirty_count: 0,
            ahead: 0,
            behind: 0,
            has_upstream: false,
            last_commit: String::new(),
            is_merged: false,
            diff_tier: Some("  ".into()),
            tier_reasons: vec![],
        };
        assert!(sub_status_tokens(&quiet).is_empty());
    }

    fn session(key: u32, mode: &str, working: bool) -> LaneSessionEntryWire {
        serde_json::from_value(serde_json::json!({
            "key": key,
            "mode": mode,
            "progress": if working {
                serde_json::json!({ "phase": "working" })
            } else {
                serde_json::Value::Null
            },
        }))
        .expect("session entry")
    }

    #[test]
    fn session_chips_appear_only_for_two_or_more_sessions() {
        let single = LaneSessionsWire {
            root: 1,
            focused: 1,
            sessions: vec![session(1, "gui", false)],
        };
        assert!(session_chips(Some(&single), 1).is_empty());
        assert!(session_chips(None, 1).is_empty());

        let multi = LaneSessionsWire {
            root: 1,
            focused: 1,
            sessions: vec![session(1, "gui", false), session(2, "tui", true)],
        };
        let chips = session_chips(Some(&multi), 2);
        assert_eq!(
            chips,
            vec![
                SessionChip {
                    key: 1,
                    label: "#1 Chat".into(),
                    selected: false,
                    running: false,
                    is_root: true,
                },
                SessionChip {
                    key: 2,
                    label: "#2 Console".into(),
                    selected: true,
                    running: true,
                    is_root: false,
                },
            ]
        );

        // Lead に昇格した後は、昇格先のチップが Lead（Compass の印）になる
        let promoted = LaneSessionsWire { root: 2, ..multi };
        let roots: Vec<bool> = session_chips(Some(&promoted), 1)
            .iter()
            .map(|c| c.is_root)
            .collect();
        assert_eq!(roots, vec![false, true]);
    }

    // ── 子の状態・数のグルーピングドット ──

    #[test]
    fn child_dot_tone_prefers_needs_you_over_working() {
        assert_eq!(child_dot_tone(true, 0, true), ChildDotTone::NeedsYou);
        assert_eq!(child_dot_tone(false, 2, false), ChildDotTone::NeedsYou);
        assert_eq!(child_dot_tone(false, 0, true), ChildDotTone::Working);
        assert_eq!(child_dot_tone(false, 0, false), ChildDotTone::Idle);
    }

    #[test]
    fn child_dots_summary_sorts_by_importance() {
        let summary = ChildDotsSummary::new(
            vec![
                ChildDotTone::Idle,
                ChildDotTone::Working,
                ChildDotTone::NeedsYou,
                ChildDotTone::Idle,
                ChildDotTone::NeedsYou,
            ],
            3,
        );
        assert_eq!(
            summary.sub_lanes,
            vec![
                ChildDotTone::NeedsYou,
                ChildDotTone::NeedsYou,
                ChildDotTone::Working,
                ChildDotTone::Idle,
                ChildDotTone::Idle,
            ]
        );
        assert_eq!(summary.running_subagents, 3);
    }

    #[test]
    fn child_dots_summary_is_empty_only_when_both_zero() {
        assert!(ChildDotsSummary::default().is_empty());
        assert!(ChildDotsSummary::new(Vec::new(), 0).is_empty());
        assert!(!ChildDotsSummary::new(vec![ChildDotTone::Idle], 0).is_empty());
        assert!(!ChildDotsSummary::new(Vec::new(), 1).is_empty());
    }

    #[test]
    fn visible_dots_cap_and_overflow() {
        let items = [1, 2, 3, 4, 5, 6, 7];
        assert_eq!(
            visible_dots_and_overflow(&items, CHILD_DOTS_MAX),
            (&items[..5], 2)
        );
        assert_eq!(
            visible_dots_and_overflow(&items[..5], CHILD_DOTS_MAX),
            (&items[..5], 0)
        );
        let empty: [i32; 0] = [];
        assert_eq!(
            visible_dots_and_overflow(&empty, CHILD_DOTS_MAX),
            (&empty[..], 0)
        );
    }

    #[test]
    fn capped_count_cap_and_overflow() {
        assert_eq!(capped_count_and_overflow(0, CHILD_DOTS_MAX), (0, 0));
        assert_eq!(capped_count_and_overflow(5, CHILD_DOTS_MAX), (5, 0));
        assert_eq!(capped_count_and_overflow(6, CHILD_DOTS_MAX), (5, 1));
    }

    // ── 視界外の Selected だけ見える位置へ（Q3） ──

    const VP: VSpan = VSpan {
        top: 100.0,
        bottom: 400.0,
    };

    #[test]
    fn reveal_keeps_offset_when_selected_head_is_already_visible() {
        // 全体が見えている
        let item = VSpan {
            top: 150.0,
            bottom: 250.0,
        };
        assert_eq!(reveal_scroll_offset(VP, item, 0.0, 1000.0), None);
        // 下端がはみ出していても、見出し（上端から REVEAL_HEAD_PX）が見えていれば動かさない
        let tall = VSpan {
            top: 300.0,
            bottom: 700.0,
        };
        assert_eq!(reveal_scroll_offset(VP, tall, 0.0, 1000.0), None);
        // スクロール済みの位置でも、見えていれば動かさない
        let scrolled = VSpan {
            top: 600.0,
            bottom: 650.0,
        };
        assert_eq!(reveal_scroll_offset(VP, scrolled, -400.0, 1000.0), None);
    }

    #[test]
    fn reveal_scrolls_up_to_align_top_when_selected_is_above_viewport() {
        // offset -300 で item の見えている上端は 0（viewport の上 100 より上）
        let item = VSpan {
            top: 300.0,
            bottom: 360.0,
        };
        assert_eq!(reveal_scroll_offset(VP, item, -300.0, 1000.0), Some(-200.0));
    }

    #[test]
    fn reveal_scrolls_down_minimally_to_show_whole_card_below_viewport() {
        // 見出しが viewport の下に出ている。収まるカードは下端を viewport の下端に合わせる
        let item = VSpan {
            top: 500.0,
            bottom: 600.0,
        };
        assert_eq!(reveal_scroll_offset(VP, item, 0.0, 1000.0), Some(-200.0));
    }

    #[test]
    fn reveal_aligns_top_when_card_is_taller_than_viewport() {
        // viewport より高いカードは上端を合わせる（下端合わせだと見出しが上に消える）
        let item = VSpan {
            top: 500.0,
            bottom: 1000.0,
        };
        assert_eq!(reveal_scroll_offset(VP, item, 0.0, 1000.0), Some(-400.0));
    }

    #[test]
    fn reveal_clamps_to_scrollable_range() {
        let item = VSpan {
            top: 500.0,
            bottom: 600.0,
        };
        // スクロールできる量が 50 しかない
        assert_eq!(reveal_scroll_offset(VP, item, 0.0, 50.0), Some(-50.0));
        // 既に限界まで寄っていれば動かさない
        assert_eq!(reveal_scroll_offset(VP, item, -50.0, 50.0), None);
        // 上方向も 0 を超えない
        let above = VSpan {
            top: 90.0,
            bottom: 120.0,
        };
        assert_eq!(reveal_scroll_offset(VP, above, -100.0, 1000.0), Some(0.0));
    }

    #[test]
    fn reveal_ignores_non_finite_or_empty_viewport() {
        let item = VSpan {
            top: 500.0,
            bottom: 600.0,
        };
        let empty = VSpan {
            top: 100.0,
            bottom: 100.0,
        };
        assert_eq!(reveal_scroll_offset(empty, item, 0.0, 1000.0), None);
        assert_eq!(reveal_scroll_offset(VP, item, f32::NAN, 1000.0), None);
        assert_eq!(
            reveal_scroll_offset(
                VP,
                VSpan {
                    top: f32::NAN,
                    bottom: 200.0
                },
                -100.0,
                1000.0
            ),
            None
        );
        assert_eq!(
            reveal_scroll_offset(
                VP,
                VSpan {
                    top: 500.0,
                    bottom: f32::NAN
                },
                0.0,
                1000.0
            ),
            None
        );
        assert_eq!(
            reveal_scroll_offset(
                VP,
                VSpan {
                    top: f32::INFINITY,
                    bottom: f32::INFINITY
                },
                0.0,
                1000.0
            ),
            None
        );
    }
}
