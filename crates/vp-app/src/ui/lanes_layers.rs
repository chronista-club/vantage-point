//! Lanes サイドバー 4 層（`4×2` / `CURRENT` / `PROCESSINGS` / `PAUSED`）の calculation 群。
//!
//! 描画（`lanes_panel`）から切り離した純粋関数だけを置く:
//! - [`display_repo_name`]: Repo slug を決定論的に表示名へ（略語テーブルなし）
//! - `PROCESSINGS` の並び（ピン → needs_you → 熱対流）と、ホバー中の並び凍結
//! - creo-rhythm の半拍（82.7 BPM ≈ 363ms）で席替えする FLIP グライドの補間
//! - 通電ネオン ON / スイッチ OFF（消灯ネオン管）の明度
//! - `CURRENT` の地トークン（`Tier` / `~dirty` / `↑↓` / `merged`）とセッションチップ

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

// ── FLIP グライド（creo-rhythm 半拍） ───────────────────────────────────────────────────────

/// creo-rhythm のテンポ。
pub const RHYTHM_BPM: f64 = 82.7;
/// 席替えの長さ = 半拍（60 / 82.7 / 2 ≈ 0.363s）。
pub const FLIP_GLIDE_DURATION: Duration = Duration::from_millis(363);
/// アニメーションの 1 コマ。
pub const FLIP_FRAME: Duration = Duration::from_millis(16);

/// 粘性イージング `1 - (1 - u)^2.15`（`u` は `0..=1` に収める）。
#[must_use]
pub fn viscous_ease(u: f32) -> f32 {
    let u = if u.is_finite() {
        u.clamp(0.0, 1.0)
    } else {
        1.0
    };
    1.0 - (1.0 - u).powf(2.15)
}

/// 1 要素の席替え（data）。`from_dy` は「新しい位置から見た、動き始めの縦ずれ」。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlipTrack {
    pub from_dy: f32,
    pub started_at: Instant,
}

impl FlipTrack {
    /// `now` での縦ずれ（`from_dy → 0`）。終わっていれば `None`。
    #[must_use]
    pub fn offset_at(&self, now: Instant) -> Option<f32> {
        let elapsed = now.saturating_duration_since(self.started_at);
        if elapsed >= FLIP_GLIDE_DURATION {
            return None;
        }
        let u = elapsed.as_secs_f32() / FLIP_GLIDE_DURATION.as_secs_f32();
        Some(self.from_dy * (1.0 - viscous_ease(u)))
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
/// ホバーで予熱したときのタイトルの不透明度。
pub const NEON_PREHEAT_TITLE_ALPHA: f32 = 0.92;
/// 通電中の行の左端の発光フィラメントの幅。
pub const NEON_FILAMENT_PX: f32 = 2.5;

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

// ── 4×2 の状態語 ────────────────────────────────────────────────────────────────────────────

/// `4×2` の 1 マスに出す状態語（calculation）。`off` は lane が見つからない（停止 / 未起動）。
#[must_use]
pub fn pin_slot_state_word(
    offline: bool,
    needs_you: bool,
    working: bool,
    status_text: &str,
) -> &'static str {
    if offline {
        "off"
    } else if needs_you {
        "you"
    } else if working {
        "working"
    } else if status_text == "ready" {
        "ready"
    } else {
        "idle"
    }
}

// ── CURRENT の地トークン ────────────────────────────────────────────────────────────────────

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
        })
        .collect()
}

// ── Repo の並び（daemon 順で上書きしない） ──────────────────────────────────────────────────

/// 保存済みの並びに daemon の Repo 一覧を当てる（calculation）。
/// 既存の順は保ち、消えた Repo は落とし、新しい Repo だけを daemon の順で末尾へ足す。
#[must_use]
pub fn merge_repo_order(existing: Option<&[String]>, daemon: &[String]) -> Vec<String> {
    let mut out: Vec<String> = existing
        .unwrap_or(&[])
        .iter()
        .filter(|p| daemon.contains(p))
        .cloned()
        .collect();
    for p in daemon {
        if !out.contains(p) {
            out.push(p.clone());
        }
    }
    out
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
        let mut lanes = vec![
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
    fn viscous_ease_runs_zero_to_one_monotonically() {
        assert_eq!(viscous_ease(0.0), 0.0);
        assert_eq!(viscous_ease(1.0), 1.0);
        assert_eq!(viscous_ease(2.0), 1.0);
        assert_eq!(viscous_ease(f32::NAN), 1.0);
        let mut prev = 0.0;
        for i in 1..=20 {
            let v = viscous_ease(i as f32 / 20.0);
            assert!(v >= prev, "monotonic at {i}");
            prev = v;
        }
        // 粘性: 前半で大きく進む
        assert!(viscous_ease(0.5) > 0.75);
    }

    #[test]
    fn flip_glide_is_half_beat_of_creo_rhythm() {
        let half_beat_ms = 60_000.0 / RHYTHM_BPM / 2.0;
        assert!((FLIP_GLIDE_DURATION.as_millis() as f64 - half_beat_ms).abs() < 1.0);
    }

    #[test]
    fn flip_track_glides_from_dy_to_zero_and_ends() {
        let t0 = Instant::now();
        let track = FlipTrack {
            from_dy: 40.0,
            started_at: t0,
        };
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
    fn pin_slot_state_word_prioritizes_off_you_working_ready_idle() {
        assert_eq!(pin_slot_state_word(true, true, true, "ready"), "off");
        assert_eq!(pin_slot_state_word(false, true, true, "ready"), "you");
        assert_eq!(pin_slot_state_word(false, false, true, "ready"), "working");
        assert_eq!(pin_slot_state_word(false, false, false, "ready"), "ready");
        assert_eq!(pin_slot_state_word(false, false, false, "idle"), "idle");
        assert_eq!(pin_slot_state_word(false, false, false, "stopped"), "idle");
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
                },
                SessionChip {
                    key: 2,
                    label: "#2 Console".into(),
                    selected: true,
                    running: true,
                },
            ]
        );
    }

    #[test]
    fn merge_repo_order_keeps_saved_order_and_appends_new_repos_only() {
        let saved = vec!["/b".to_string(), "/gone".into(), "/a".into()];
        let daemon = vec!["/a".to_string(), "/b".into(), "/c".into()];
        assert_eq!(
            merge_repo_order(Some(&saved), &daemon),
            vec!["/b", "/a", "/c"]
        );
        assert_eq!(merge_repo_order(None, &daemon), daemon);
    }
}
