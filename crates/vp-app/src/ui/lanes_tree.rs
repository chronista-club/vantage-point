//! Lanes サイドバーの 3 段ネストツリー（`project > lead > sub-lane`）のガイド線と、
//! アクティブ Repo を Lside の見やすい位置へ滑らかに運ぶスクロール計算。
//!
//! - ガイド線は `canvas` の極細の丸エルボー線（地トーン）。稼働中の枝だけ、[`super::ambient_path`]
//!   のシングルスイープで親から子へ 1 本の淡い光が間合いを置いて通る
//! - 幾何（どこに幹を立て、どこで枝を折るか）は純粋関数 [`tree_guide_polylines`] に閉じ込め、
//!   描画（[`tree_guide_canvas`]）と分けてテストする
//! - スクロールの目標位置・イージングも純粋関数（[`focus_scroll_target`] / [`scroll_anim_offset`]）

use std::time::Duration;

use creo_ui_gpui::{CreoTheme, logical_px, to_rgba};
use gpui::{AnyElement, Bounds, IntoElement, ParentElement, Pixels, Rgba, Styled, canvas, div};

use super::ambient_path::{
    AmbientFlowActivity, AmbientPolyline, AmbientTuning, BRANCH_SWEEP, SweepSpec,
    ambient_elapsed_secs, paint_guide_line, paint_single_sweep, sweep_progress,
};

// ── 幾何の定数 ─────────────────────────────────────────────────────────────────────────────

/// 1 段ぶんのツリーガター幅。2 段で 32px（200px 最小幅でも本文の幅を残す）。
pub(crate) const TREE_LEVEL_GUTTER_PX: f32 = 16.0;
/// 第 1 段の幹の X（ガター内）。Project ヘッダーの `PresenceDot` 中心の真下
/// （ヘッダー行の左 padding 2px + dot 直径 6px の半分）。
pub(crate) const TREE_L1_TRUNK_X: f32 = PROJECT_HEADER_PAD_X_PX + PROJECT_DOT_DIAMETER_PX * 0.5;
/// 第 2 段の幹の X（第 2 段ガター内）。`lead` 行の `PresenceDot` 中心の真下。
pub(crate) const TREE_L2_TRUNK_X: f32 =
    LANE_ROW_BORDER_PX + LEAD_ROW_PAD_LEFT_PX + LEAD_DOT_DIAMETER_PX * 0.5;
/// 枝の終点 X（ガターの右端。そこから子の行の枠線 + padding ぶん空けて子の dot が来る）。
pub(crate) const TREE_BRANCH_END_X: f32 = TREE_LEVEL_GUTTER_PX;
/// `╰─` の角丸半径。
pub(crate) const TREE_CORNER_RADIUS_PX: f32 = 4.0;

/// Project ヘッダー行の高さ（操作ボタン 19px と同じ。ラベルもこの高さの縦中央に並べる）。
pub(crate) const PROJECT_HEADER_ROW_PX: f32 = 19.0;
/// Project ヘッダー行の左 padding。
pub(crate) const PROJECT_HEADER_PAD_X_PX: f32 = 2.0;
/// Project ヘッダーの `PresenceDot` 直径。
pub(crate) const PROJECT_DOT_DIAMETER_PX: f32 = 6.0;
/// lane 行の枠線幅（`border_1`）。
pub(crate) const LANE_ROW_BORDER_PX: f32 = 1.0;
/// `lead` 行の左 padding。
pub(crate) const LEAD_ROW_PAD_LEFT_PX: f32 = 3.0;
/// `sub-lane` 行の左 padding。
pub(crate) const SUB_ROW_PAD_LEFT_PX: f32 = 4.0;
/// `lead` 行の `PresenceDot` 直径。
pub(crate) const LEAD_DOT_DIAMETER_PX: f32 = 8.0;
/// `sub-lane` 行の `PresenceDot` 直径。
pub(crate) const SUB_DOT_DIAMETER_PX: f32 = 7.5;
/// lane 行のタイトル行の行高（dot はこの行の縦中央に並ぶ）。
pub(crate) const LANE_TITLE_LINE_PX: f32 = 16.0;
/// sub-lane 行を包む上下の余白。
pub(crate) const SUB_ROW_WRAP_PAD_Y_PX: f32 = 1.5;

/// この幅未満では lane 行の操作ボタン群をタイトルの下段へ回す（重なり・横溢れ防止）。
pub(crate) const FOCUS_ROW_COMPACT_BELOW_SIDEBAR_PX: f32 = 244.0;

/// lane 行の上下 padding（Live Editor の card padding から決まる）。
#[must_use]
pub(crate) fn lane_row_pad_y(card_padding: f32) -> f32 {
    (card_padding * 0.45).clamp(3.0, 5.0)
}

/// lane 行の上端からタイトル行の dot 中心までの高さ。
#[must_use]
pub(crate) fn lane_row_dot_center_y(card_padding: f32) -> f32 {
    LANE_ROW_BORDER_PX + lane_row_pad_y(card_padding) + LANE_TITLE_LINE_PX * 0.5
}

/// 操作ボタン群をタイトル下段へ回すか。
#[must_use]
pub(crate) fn focus_row_is_compact(sidebar_width: f32) -> bool {
    sidebar_width < FOCUS_ROW_COMPACT_BELOW_SIDEBAR_PX
}

// ── ガイド線の幾何 ───────────────────────────────────────────────────────────────────────────

/// 1 本のガター（1 段ぶん）に描くガイド線の形。座標はガター内のローカル px。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum TreeGuide {
    /// 何も描かない（段のインデントだけ取る）。
    Spacer,
    /// `│` 上端から下端まで通る幹（後に兄弟が続く子のカードの横など）。
    Trunk { trunk_x: f32 },
    /// `├─` 幹が下へ続き、途中で右へ枝を出す。
    Tee {
        trunk_x: f32,
        branch_y: f32,
        end_x: f32,
    },
    /// `╰─` 最後の子。幹は枝で丸く折れて終わる。
    Elbow {
        trunk_x: f32,
        branch_y: f32,
        end_x: f32,
    },
    /// 親の dot の真下（`top_y`）から下端まで下ろす幹の生え際。
    Stub { trunk_x: f32, top_y: f32 },
}

impl TreeGuide {
    /// 子の位置（最後の子か）から `├─` / `╰─` を選ぶ。
    #[must_use]
    pub(crate) fn connector(is_last: bool, trunk_x: f32, branch_y: f32) -> Self {
        if is_last {
            Self::Elbow {
                trunk_x,
                branch_y,
                end_x: TREE_BRANCH_END_X,
            }
        } else {
            Self::Tee {
                trunk_x,
                branch_y,
                end_x: TREE_BRANCH_END_X,
            }
        }
    }

    /// 子のカードの横に置く継続ガター（後に兄弟が続くなら `│`、続かなければ空）。
    #[must_use]
    pub(crate) fn continuation(continues: bool, trunk_x: f32) -> Self {
        if continues {
            Self::Trunk { trunk_x }
        } else {
            Self::Spacer
        }
    }
}

/// 折れ線が幹か枝か（アクティブな子のハイライトは枝にだけ載せ、共有の幹は地トーンのまま）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuidePart {
    Trunk,
    Branch,
}

/// ガイド線を、親 → 子の向き（スイープが通る向き）の折れ線に展開する（高さ `height` のガター内）。
#[must_use]
pub(crate) fn tree_guide_polylines(
    guide: TreeGuide,
    height: f32,
) -> Vec<(AmbientPolyline, GuidePart)> {
    let h = height.max(0.0);
    match guide {
        TreeGuide::Spacer => Vec::new(),
        TreeGuide::Trunk { trunk_x } => {
            vec![(AmbientPolyline::vertical(trunk_x, 0.0, h), GuidePart::Trunk)]
        }
        TreeGuide::Tee {
            trunk_x,
            branch_y,
            end_x,
        } => {
            let y = branch_y.clamp(0.0, h);
            vec![
                (AmbientPolyline::vertical(trunk_x, 0.0, h), GuidePart::Trunk),
                (
                    AmbientPolyline::horizontal(y, trunk_x, end_x),
                    GuidePart::Branch,
                ),
            ]
        }
        TreeGuide::Elbow {
            trunk_x,
            branch_y,
            end_x,
        } => vec![(
            AmbientPolyline::rounded_elbow(
                trunk_x,
                0.0,
                branch_y.clamp(0.0, h),
                end_x,
                TREE_CORNER_RADIUS_PX,
            ),
            GuidePart::Branch,
        )],
        TreeGuide::Stub { trunk_x, top_y } => {
            if top_y >= h {
                Vec::new()
            } else {
                vec![(
                    AmbientPolyline::vertical(trunk_x, top_y.max(0.0), h),
                    GuidePart::Trunk,
                )]
            }
        }
    }
}

/// ツリーのガイド線の太さ（静かで上品な極細線）。
pub(crate) const TREE_GUIDE_WIDTH_PX: f32 = 1.15;

/// ガイド線の色と状態。
#[derive(Debug, Clone, Copy)]
pub(crate) struct TreeGuideStyle {
    /// 静止しているガイド線の色。
    pub(crate) line_color: Rgba,
    /// ガイド線の濃さ。
    pub(crate) line_alpha: f32,
    /// 稼働中に通るスイープの光の色。
    pub(crate) sweep_color: Rgba,
    pub(crate) activity: AmbientFlowActivity,
    pub(crate) tuning: AmbientTuning,
    /// スイープの通過時刻のずらし（秒）。
    pub(crate) phase_secs: f32,
}

impl TreeGuideStyle {
    /// 枝の状態から色と動きを決める。アクティブな枝は `brand_primary` の線、それ以外は地トーンの
    /// 極細線。稼働中の枝だけ、親から子へ 1 本の淡い光が間合いを置いて通る。
    #[must_use]
    pub(crate) fn for_branch(
        theme: &CreoTheme,
        tuning: AmbientTuning,
        is_active: bool,
        is_working: bool,
        phase_secs: f32,
    ) -> Self {
        let (line_color, line_alpha) = if is_active {
            (to_rgba(theme.brand_primary), 0.85)
        } else {
            (to_rgba(theme.text_tertiary), tuning.guide_opacity)
        };
        Self {
            line_color,
            line_alpha,
            sweep_color: to_rgba(theme.brand_primary),
            activity: branch_activity(is_active, is_working),
            tuning,
            phase_secs,
        }
    }
}

/// 稼働中（`is_lane_working`）は `Active`、選択中は `Focused`、それ以外は `Calm`。
#[must_use]
pub(crate) fn branch_activity(is_active: bool, is_working: bool) -> AmbientFlowActivity {
    if is_working {
        AmbientFlowActivity::Active
    } else if is_active {
        AmbientFlowActivity::Focused
    } else {
        AmbientFlowActivity::Calm
    }
}

/// 幹と枝の描き分け（幹 = 兄弟で共有する線、枝 = この行の子へ伸びる線）。
#[derive(Debug, Clone, Copy)]
pub(crate) struct TreeGuideStyles {
    pub(crate) trunk: TreeGuideStyle,
    pub(crate) branch: TreeGuideStyle,
}

impl TreeGuideStyles {
    /// 幹も枝も同じ描き方。
    #[must_use]
    pub(crate) fn uniform(style: TreeGuideStyle) -> Self {
        Self {
            trunk: style,
            branch: style,
        }
    }

    /// その部分の描き方。
    #[must_use]
    pub(crate) fn for_part(&self, part: GuidePart) -> TreeGuideStyle {
        match part {
            GuidePart::Trunk => self.trunk,
            GuidePart::Branch => self.branch,
        }
    }
}

/// ガイド線を描く `canvas`（親の大きさいっぱい。呼び出し側で幅・位置を決める）。
/// 線は常に静止して描き、稼働中の部分にだけシングルスイープを重ねる。次のフレームを要求するのは
/// そのときだけ。
pub(crate) fn tree_guide_canvas(
    guide: TreeGuide,
    styles: TreeGuideStyles,
) -> gpui::Canvas<Bounds<Pixels>> {
    canvas(
        |bounds, _window, _cx| bounds,
        move |bounds: Bounds<Pixels>, _, window, _cx| {
            let height = bounds.size.height.as_f32();
            let polylines = tree_guide_polylines(guide, height);
            if polylines.is_empty() {
                return;
            }
            let elapsed = ambient_elapsed_secs();
            let mut animating = false;
            for (poly, part) in &polylines {
                let style = styles.for_part(*part);
                paint_guide_line(
                    window,
                    bounds.origin,
                    poly,
                    style.line_color,
                    TREE_GUIDE_WIDTH_PX,
                    style.line_alpha,
                );
                if !style.activity.animates(style.tuning) {
                    continue;
                }
                animating = true;
                if let Some(progress) = sweep_progress(
                    elapsed,
                    BRANCH_SWEEP,
                    style.tuning.speed_mult,
                    style.phase_secs,
                ) {
                    paint_single_sweep(
                        window,
                        bounds.origin,
                        poly,
                        SweepSpec {
                            color: style.sweep_color,
                            width_px: 1.5,
                            // 尾は枝の長さの約 75%
                            tail_len_px: (poly.total_len() * 0.75).clamp(4.0, 40.0),
                            opacity: style.tuning.sweep_opacity,
                        },
                        progress,
                    );
                }
            }
            if animating {
                window.request_animation_frame();
            }
        },
    )
}

/// 1 段ぶんのガター（幅 [`TREE_LEVEL_GUTTER_PX`]、行の高さいっぱい）。
pub(crate) fn render_tree_gutter(guide: TreeGuide, styles: TreeGuideStyles) -> AnyElement {
    let gutter = div()
        .w(logical_px(TREE_LEVEL_GUTTER_PX))
        .flex_shrink_0()
        .relative();
    if matches!(guide, TreeGuide::Spacer) {
        return gutter.into_any_element();
    }
    gutter
        .child(
            tree_guide_canvas(guide, styles)
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
        )
        .into_any_element()
}

/// 親の dot の真下から下端まで下ろす幹の生え際を、親の行に重ねて置く（`relative` な親の中で使う）。
pub(crate) fn render_tree_stub_overlay(
    left_px: f32,
    trunk_x: f32,
    top_y: f32,
    style: TreeGuideStyle,
) -> AnyElement {
    tree_guide_canvas(
        TreeGuide::Stub { trunk_x, top_y },
        TreeGuideStyles::uniform(style),
    )
    .absolute()
    .top_0()
    .bottom_0()
    .left(logical_px(left_px))
    .w(logical_px(TREE_LEVEL_GUTTER_PX))
    .into_any_element()
}

// ── lane 行の段と、行・カードの横に並べるガター ─────────────────────────────────────────────

/// アクティブ Repo ツリーの中での lane の位置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FocusLaneRole {
    /// 第 1 段の `lead`（Project の唯一の子）。
    Lead { has_subs: bool, tree_expanded: bool },
    /// 第 2 段の `sub-lane`（`lead` の子）。
    Sub { is_last: bool },
    /// `lead` が無い異常ケースの `sub-lane`。Project の直下（第 1 段）に吊るす。
    OrphanSub { is_last: bool },
}

/// lane 行と、その下に開くインライン Wire / LocalUrls カードの左に並べるガター（左 → 右）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FocusLaneGuides {
    /// lane 行の左。最後の要素がこの行へ枝を出す接続ガター。
    pub(crate) row: Vec<TreeGuide>,
    /// インラインカードの左。後に兄弟が続くなら幹を途切れさせない。
    pub(crate) cards: Vec<TreeGuide>,
    /// `lead` の dot の真下から第 2 段の幹を下ろすか（`Some(top_y)` = 行内の生え際の Y）。
    pub(crate) child_stub_top: Option<f32>,
}

/// lane の段と、行内の dot 中心の高さからガターを決める。
#[must_use]
pub(crate) fn focus_lane_guides(role: FocusLaneRole, row_dot_center_y: f32) -> FocusLaneGuides {
    match role {
        FocusLaneRole::Lead {
            has_subs,
            tree_expanded,
        } => {
            let opens_children = has_subs && tree_expanded;
            FocusLaneGuides {
                row: vec![TreeGuide::connector(
                    true,
                    TREE_L1_TRUNK_X,
                    row_dot_center_y,
                )],
                cards: vec![
                    TreeGuide::Spacer,
                    TreeGuide::continuation(opens_children, TREE_L2_TRUNK_X),
                ],
                child_stub_top: opens_children
                    .then_some(row_dot_center_y + LEAD_DOT_DIAMETER_PX * 0.5 + 1.0),
            }
        }
        FocusLaneRole::Sub { is_last } => FocusLaneGuides {
            row: vec![
                TreeGuide::Spacer,
                TreeGuide::connector(
                    is_last,
                    TREE_L2_TRUNK_X,
                    SUB_ROW_WRAP_PAD_Y_PX + row_dot_center_y,
                ),
            ],
            cards: vec![
                TreeGuide::Spacer,
                TreeGuide::continuation(!is_last, TREE_L2_TRUNK_X),
            ],
            child_stub_top: None,
        },
        FocusLaneRole::OrphanSub { is_last } => FocusLaneGuides {
            row: vec![TreeGuide::connector(
                is_last,
                TREE_L1_TRUNK_X,
                SUB_ROW_WRAP_PAD_Y_PX + row_dot_center_y,
            )],
            cards: vec![TreeGuide::continuation(!is_last, TREE_L1_TRUNK_X)],
            child_stub_top: None,
        },
    }
}

/// Project ヘッダーの dot の真下から第 1 段の幹を下ろし始める高さ。ラベル行は通常時も
/// 削除確認中も [`PROJECT_HEADER_ROW_PX`] の高さで、dot はその縦中央に来る。
#[must_use]
pub(crate) fn project_header_stub_top() -> f32 {
    PROJECT_HEADER_ROW_PX * 0.5 + PROJECT_DOT_DIAMETER_PX * 0.5 + 1.0
}

// ── スクロール ──────────────────────────────────────────────────────────────────────────────

/// アクティブ Repo のツリーカードを置く、ビューポート上端からの余白。
pub(crate) const FOCUS_SCROLL_MARGIN_PX: f32 = 28.0;
/// スムーズスクロールの長さ。
pub(crate) const FOCUS_SCROLL_DURATION: Duration = Duration::from_millis(220);
/// アニメーションの 1 コマ。
pub(crate) const FOCUS_SCROLL_FRAME: Duration = Duration::from_millis(16);
/// 新規マウント直後で item の bounds がまだ無いとき、計り直す最大回数。
pub(crate) const FOCUS_SCROLL_MEASURE_RETRIES: usize = 6;

/// スクロール目標の決め方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScrollAim {
    /// 開始時。item が既に完全に見えていれば動かさない。
    Start,
    /// アニメーション中の追い直し。新しい bounds（reveal のスライドが落ち着いた位置）へ向け直す。
    Retarget,
}

/// アクティブ Repo の item をどこまでスクロールするか（GPUI の offset は下へ行くほど負）。
///
/// - `item_top`: スクロール 0 のときの、ビューポート上端から item 上端までの距離
/// - `ScrollAim::Start` で item が既にビューポートに完全に収まっているなら `None`（不要に揺らさない）
/// - そうでなければ item 上端が `margin` の位置に来る offset を `[-max_offset_y, 0]` に収めて返す
#[must_use]
pub(crate) fn focus_scroll_target(
    aim: ScrollAim,
    item_top: f32,
    item_height: f32,
    viewport_height: f32,
    current_offset_y: f32,
    max_offset_y: f32,
    margin: f32,
) -> Option<f32> {
    if !(item_top.is_finite()
        && item_height.is_finite()
        && viewport_height.is_finite()
        && current_offset_y.is_finite())
    {
        return None;
    }
    let max = max_offset_y.max(0.0);
    let target = (-(item_top - margin)).clamp(-max, 0.0);
    if aim == ScrollAim::Retarget {
        return Some(target);
    }
    let visible_top = item_top + current_offset_y;
    let visible_bottom = visible_top + item_height.max(0.0);
    if visible_top >= 0.0 && visible_bottom <= viewport_height {
        return None;
    }
    if (target - current_offset_y).abs() < 0.5 {
        return None;
    }
    Some(target)
}

/// アニメーション中に offset が自分の置いた値から動いていたら、ユーザーがスクロールしている。
/// そのときはアニメーションを止めて、ユーザーの操作を上書きしない。
#[must_use]
pub(crate) fn user_scrolled_during_anim(last_set_y: f32, observed_y: f32) -> bool {
    (observed_y - last_set_y).abs() > 1.0
}

/// cubic ease-out（`t` は `0..=1` に収める）。
#[must_use]
pub(crate) fn ease_out_cubic(t: f32) -> f32 {
    let t = if t.is_finite() {
        t.clamp(0.0, 1.0)
    } else {
        1.0
    };
    1.0 - (1.0 - t).powi(3)
}

/// `from` → `to` の補間値と、終わったかどうか。
#[must_use]
pub(crate) fn scroll_anim_offset(
    from: f32,
    to: f32,
    elapsed: Duration,
    duration: Duration,
) -> (f32, bool) {
    if duration.is_zero() || elapsed >= duration {
        return (to, true);
    }
    let t = elapsed.as_secs_f32() / duration.as_secs_f32();
    (from + (to - from) * ease_out_cubic(t), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    /// ツリーの段（depth）に応じたガター合計幅。
    fn tree_indent_px(depth: usize) -> f32 {
        TREE_LEVEL_GUTTER_PX * depth as f32
    }

    #[test]
    fn trunk_x_constants_align_under_parent_presence_dots() {
        // 第 1 段の幹 = Project ヘッダーの dot 中心（padding 2 + 6/2）
        assert!(approx(TREE_L1_TRUNK_X, 5.0));
        // 第 2 段の幹（絶対 X = 第 1 段ガター + 第 2 段ガター内の X）= lead 行の dot 中心
        let lead_dot_center_abs =
            TREE_LEVEL_GUTTER_PX + LANE_ROW_BORDER_PX + LEAD_ROW_PAD_LEFT_PX + 4.0;
        assert!(approx(
            TREE_LEVEL_GUTTER_PX + TREE_L2_TRUNK_X,
            lead_dot_center_abs
        ));
        // 幹は自分のガターの中に収まり、枝は幹より右で終わる
        for trunk in [TREE_L1_TRUNK_X, TREE_L2_TRUNK_X] {
            assert!(trunk > 0.0 && trunk < TREE_LEVEL_GUTTER_PX);
            assert!(TREE_BRANCH_END_X > trunk + TREE_CORNER_RADIUS_PX);
        }
    }

    #[test]
    fn two_levels_of_gutter_stay_compact_at_minimum_sidebar_width() {
        // 2 段の合計は 28〜32px
        let two = tree_indent_px(2);
        assert!((28.0..=32.0).contains(&two), "two-level gutter = {two}");
        // 200px（最小幅）では操作ボタン群を下段へ回す
        assert!(focus_row_is_compact(200.0));
        assert!(focus_row_is_compact(243.9));
        assert!(!focus_row_is_compact(244.0));
        assert!(!focus_row_is_compact(320.0));
    }

    #[test]
    fn lane_row_dot_center_follows_card_padding_clamp() {
        assert!(approx(lane_row_dot_center_y(0.0), 1.0 + 3.0 + 8.0));
        assert!(approx(lane_row_dot_center_y(8.0), 1.0 + 3.6 + 8.0));
        assert!(approx(lane_row_dot_center_y(100.0), 1.0 + 5.0 + 8.0));
    }

    #[test]
    fn connector_picks_tee_for_middle_children_and_elbow_for_last() {
        assert!(matches!(
            TreeGuide::connector(false, 8.0, 12.0),
            TreeGuide::Tee { .. }
        ));
        assert!(matches!(
            TreeGuide::connector(true, 8.0, 12.0),
            TreeGuide::Elbow { .. }
        ));
        assert_eq!(
            TreeGuide::continuation(true, 8.0),
            TreeGuide::Trunk { trunk_x: 8.0 }
        );
        assert_eq!(TreeGuide::continuation(false, 8.0), TreeGuide::Spacer);
    }

    #[test]
    fn tree_guide_polylines_flow_parent_to_child() {
        assert!(tree_guide_polylines(TreeGuide::Spacer, 30.0).is_empty());

        // `│` は上端 → 下端
        let trunk = tree_guide_polylines(TreeGuide::Trunk { trunk_x: 8.0 }, 30.0);
        assert_eq!(trunk.len(), 1);
        assert_eq!(trunk[0].0.points(), &[(8.0, 0.0), (8.0, 30.0)]);
        assert_eq!(trunk[0].1, GuidePart::Trunk);

        // `├─` は幹（上 → 下）と枝（幹 → 右）
        let tee = tree_guide_polylines(TreeGuide::connector(false, 8.0, 12.0), 40.0);
        assert_eq!(tee.len(), 2);
        assert_eq!(tee[0].0.points(), &[(8.0, 0.0), (8.0, 40.0)]);
        assert_eq!(tee[1].0.points(), &[(8.0, 12.0), (TREE_BRANCH_END_X, 12.0)]);
        // ハイライトは枝だけに載り、兄弟で共有する幹には載らない
        assert_eq!((tee[0].1, tee[1].1), (GuidePart::Trunk, GuidePart::Branch));

        // `╰─` は上端から折れて右端で終わる（下端まで行かない）
        let elbow = tree_guide_polylines(TreeGuide::connector(true, 5.0, 12.0), 40.0);
        assert_eq!(elbow.len(), 1);
        assert_eq!(elbow[0].1, GuidePart::Branch);
        let start = elbow[0].0.sample_at(0.0).unwrap();
        let end = elbow[0].0.sample_at(elbow[0].0.total_len()).unwrap();
        assert!(approx(start.0, 5.0) && approx(start.1, 0.0));
        assert!(approx(end.0, TREE_BRANCH_END_X) && approx(end.1, 12.0));

        // 枝の Y が行の高さを超えても行の中に収める
        let clamped = tree_guide_polylines(TreeGuide::connector(false, 8.0, 99.0), 20.0);
        assert!(approx(clamped[1].0.points()[0].1, 20.0));

        // 生え際は dot の真下から下端まで。dot が行より下なら描かない
        let stub = tree_guide_polylines(
            TreeGuide::Stub {
                trunk_x: 5.0,
                top_y: 10.0,
            },
            25.0,
        );
        assert_eq!(stub[0].0.points(), &[(5.0, 10.0), (5.0, 25.0)]);
        assert!(
            tree_guide_polylines(
                TreeGuide::Stub {
                    trunk_x: 5.0,
                    top_y: 30.0
                },
                25.0
            )
            .is_empty()
        );
    }

    #[test]
    fn lead_without_sub_lanes_still_connects_project_to_lead_with_elbow() {
        let g = focus_lane_guides(
            FocusLaneRole::Lead {
                has_subs: false,
                tree_expanded: true,
            },
            12.0,
        );
        // `● project` ➔ `╰─ ● ★ lead` は sub-lane が 0 本でも必ず引く
        assert_eq!(
            g.row,
            vec![TreeGuide::Elbow {
                trunk_x: TREE_L1_TRUNK_X,
                branch_y: 12.0,
                end_x: TREE_BRANCH_END_X
            }]
        );
        assert_eq!(g.child_stub_top, None);
        assert_eq!(g.cards, vec![TreeGuide::Spacer, TreeGuide::Spacer]);
    }

    #[test]
    fn lead_with_expanded_subs_drops_second_trunk_through_its_inline_cards() {
        let g = focus_lane_guides(
            FocusLaneRole::Lead {
                has_subs: true,
                tree_expanded: true,
            },
            12.0,
        );
        assert_eq!(g.child_stub_top, Some(12.0 + 4.0 + 1.0));
        assert_eq!(
            g.cards,
            vec![
                TreeGuide::Spacer,
                TreeGuide::Trunk {
                    trunk_x: TREE_L2_TRUNK_X
                }
            ]
        );
        // 折りたたみ中は第 2 段の幹を出さない
        let collapsed = focus_lane_guides(
            FocusLaneRole::Lead {
                has_subs: true,
                tree_expanded: false,
            },
            12.0,
        );
        assert_eq!(collapsed.child_stub_top, None);
        assert_eq!(collapsed.cards[1], TreeGuide::Spacer);
    }

    #[test]
    fn sub_lanes_hang_at_second_level_and_keep_trunk_for_following_siblings() {
        let mid = focus_lane_guides(FocusLaneRole::Sub { is_last: false }, 12.0);
        assert_eq!(mid.row.len(), 2);
        assert_eq!(mid.row[0], TreeGuide::Spacer);
        assert_eq!(
            mid.row[1],
            TreeGuide::Tee {
                trunk_x: TREE_L2_TRUNK_X,
                branch_y: SUB_ROW_WRAP_PAD_Y_PX + 12.0,
                end_x: TREE_BRANCH_END_X
            }
        );
        assert_eq!(
            mid.cards[1],
            TreeGuide::Trunk {
                trunk_x: TREE_L2_TRUNK_X
            }
        );

        let last = focus_lane_guides(FocusLaneRole::Sub { is_last: true }, 12.0);
        assert!(matches!(last.row[1], TreeGuide::Elbow { .. }));
        assert_eq!(last.cards[1], TreeGuide::Spacer);
        // 2 段ぶんのガター（行の左の合計幅）
        assert!(approx(tree_indent_px(mid.row.len()), 32.0));
    }

    #[test]
    fn orphan_sub_lanes_fall_back_to_first_level_branches() {
        let mid = focus_lane_guides(FocusLaneRole::OrphanSub { is_last: false }, 12.0);
        assert_eq!(mid.row.len(), 1);
        assert!(matches!(
            mid.row[0],
            TreeGuide::Tee { trunk_x, .. } if approx(trunk_x, TREE_L1_TRUNK_X)
        ));
        assert_eq!(
            mid.cards,
            vec![TreeGuide::Trunk {
                trunk_x: TREE_L1_TRUNK_X
            }]
        );
        let last = focus_lane_guides(FocusLaneRole::OrphanSub { is_last: true }, 12.0);
        assert!(matches!(last.row[0], TreeGuide::Elbow { .. }));
        assert_eq!(last.cards, vec![TreeGuide::Spacer]);
    }

    #[test]
    fn project_header_stub_starts_just_below_project_dot() {
        assert!(approx(project_header_stub_top(), 9.5 + 3.0 + 1.0));
    }

    #[test]
    fn branch_activity_prefers_working_then_selected() {
        assert_eq!(branch_activity(false, true), AmbientFlowActivity::Active);
        assert_eq!(branch_activity(true, true), AmbientFlowActivity::Active);
        assert_eq!(branch_activity(true, false), AmbientFlowActivity::Focused);
        assert_eq!(branch_activity(false, false), AmbientFlowActivity::Calm);
    }

    #[test]
    fn focus_scroll_target_keeps_visible_items_still_and_clamps_to_scroll_range() {
        // 完全に見えている → 揺らさない
        assert_eq!(
            focus_scroll_target(ScrollAim::Start, 100.0, 80.0, 400.0, 0.0, 600.0, 28.0),
            None
        );
        // 下にはみ出している → 上端が 28px の位置へ
        assert_eq!(
            focus_scroll_target(ScrollAim::Start, 500.0, 120.0, 400.0, 0.0, 600.0, 28.0),
            Some(-472.0)
        );
        // 上に隠れている（スクロール済み）→ 上へ戻す
        assert_eq!(
            focus_scroll_target(ScrollAim::Start, 100.0, 80.0, 400.0, -300.0, 600.0, 28.0),
            Some(-72.0)
        );
        // 先頭付近は 0 より上へ行かない
        assert_eq!(
            focus_scroll_target(ScrollAim::Start, 10.0, 80.0, 400.0, -300.0, 600.0, 28.0),
            Some(0.0)
        );
        // 末尾付近は max_offset で止める
        assert_eq!(
            focus_scroll_target(ScrollAim::Start, 900.0, 300.0, 400.0, 0.0, 800.0, 28.0),
            Some(-800.0)
        );
        // ビューポートより背の高いカードも上端を合わせる
        assert_eq!(
            focus_scroll_target(ScrollAim::Start, 200.0, 900.0, 400.0, 0.0, 1000.0, 28.0),
            Some(-172.0)
        );
        // 既に目標位置にいる / 値が壊れている → 何もしない
        assert_eq!(
            focus_scroll_target(ScrollAim::Start, 500.0, 900.0, 400.0, -472.0, 1000.0, 28.0),
            None
        );
        assert_eq!(
            focus_scroll_target(ScrollAim::Start, f32::NAN, 80.0, 400.0, 0.0, 600.0, 28.0),
            None
        );
        // 追い直しは見えていても・目標にいても目標を返す（reveal のスライド分を吸収する）
        assert_eq!(
            focus_scroll_target(ScrollAim::Retarget, 100.0, 80.0, 400.0, 0.0, 600.0, 28.0),
            Some(-72.0)
        );
        assert_eq!(
            focus_scroll_target(
                ScrollAim::Retarget,
                500.0,
                900.0,
                400.0,
                -472.0,
                1000.0,
                28.0
            ),
            Some(-472.0)
        );
        assert_eq!(
            focus_scroll_target(ScrollAim::Retarget, f32::NAN, 80.0, 400.0, 0.0, 600.0, 28.0),
            None
        );
    }

    #[test]
    fn user_scroll_during_animation_is_detected_beyond_one_pixel() {
        assert!(!user_scrolled_during_anim(-100.0, -100.0));
        assert!(!user_scrolled_during_anim(-100.0, -100.8));
        assert!(user_scrolled_during_anim(-100.0, -140.0));
        assert!(user_scrolled_during_anim(-100.0, -60.0));
    }

    #[test]
    fn ease_out_cubic_and_interpolation_reach_target_monotonically() {
        assert!(approx(ease_out_cubic(0.0), 0.0));
        assert!(approx(ease_out_cubic(1.0), 1.0));
        assert!(approx(ease_out_cubic(0.5), 0.875));
        assert!(approx(ease_out_cubic(-1.0), 0.0));
        assert!(approx(ease_out_cubic(2.0), 1.0));
        assert!(approx(ease_out_cubic(f32::NAN), 1.0));

        let d = FOCUS_SCROLL_DURATION;
        assert!((Duration::from_millis(200)..=Duration::from_millis(240)).contains(&d));
        let mut prev = 0.0_f32;
        for ms in (0..=240).step_by(16) {
            let (y, done) = scroll_anim_offset(0.0, -100.0, Duration::from_millis(ms), d);
            assert!(y <= prev + 1e-4, "must move monotonically toward target");
            assert_eq!(done, Duration::from_millis(ms) >= d);
            prev = y;
        }
        assert_eq!(scroll_anim_offset(0.0, -100.0, d, d), (-100.0, true));
        assert_eq!(
            scroll_anim_offset(0.0, -100.0, Duration::ZERO, Duration::ZERO),
            (-100.0, true)
        );
    }
}
