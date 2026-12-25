//! Lanes サイドバーの稼働リストのツリー（`Repo（Lead）> sub-lane > Subagent`）のガイド線と、
//! 幾何の定数。World パネルのツリーもガイド線を共有する。
//!
//! - ガイド線は `canvas` の極細の丸エルボー線（地トーン）。稼働中・応答待ちの枝だけ、
//!   [`super::ambient_path`] のシングルスイープで親から子へ 1 本の淡い光が拍の間合いを置いて通る
//!   （応答待ち = `needs_you` は引力で子へ加速し、視線を誘導する）
//! - 幾何（どこに幹を立て、どこで枝を折るか）は純粋関数 [`tree_guide_polylines`] に閉じ込め、
//!   描画（[`tree_guide_canvas`]）と分けてテストする

use creo_ui_gpui::{CreoTheme, logical_px, to_rgba};
use gpui::{AnyElement, Bounds, IntoElement, ParentElement, Pixels, Rgba, Styled, canvas, div};

use super::ambient_path::{
    AmbientFlowActivity, AmbientPolyline, AmbientTuning, SweepSpec, ambient_elapsed_secs,
    paint_guide_line, paint_single_sweep, rhythm_sweep_progress,
};

// ── 幾何の定数 ─────────────────────────────────────────────────────────────────────────────

/// 1 段ぶんのツリーガター幅。2 段で 32px（200px 最小幅でも本文の幅を残す）。
pub(crate) const TREE_LEVEL_GUTTER_PX: f32 = 16.0;
/// 1 段ぶんのガター（[`TREE_LEVEL_GUTTER_PX`]）の中での幹の X。
pub(crate) const TREE_L2_TRUNK_X: f32 = LANE_ROW_PAD_LEFT_PX + LEAD_DOT_DIAMETER_PX * 0.5;
/// `╰─` の角丸半径。
pub(crate) const TREE_CORNER_RADIUS_PX: f32 = 4.0;

/// lane 行の左 padding。
pub(crate) const LANE_ROW_PAD_LEFT_PX: f32 = 4.0;
/// 控えめな lane 行（選択中の 1 行目も同じ）の高さ。選んでも 1 行目の位置と大きさは動かない。
pub(crate) const LANE_ROW_HEIGHT_PX: f32 = 27.0;
/// 行頭の `#N` を置く幅。
pub(crate) const PIN_SLOT_WIDTH_PX: f32 = 17.0;
/// 枝の終点から sub-lane 行の左端までの、幹から見た長さ。
pub(crate) const TREE_BRANCH_LEN_PX: f32 = 10.0;
/// Subagent の子枝 1 行の上端から、見出し行の縦中央まで（枝を折る位置）。
pub(crate) const SUBAGENT_BRANCH_Y_PX: f32 = 9.0;
/// `lead` 行の `PresenceDot` 直径。
pub(crate) const LEAD_DOT_DIAMETER_PX: f32 = 8.0;
/// `PresenceDot` とタイトル（Lead は Repo アイコン）の間隔。
pub(crate) const DOT_TITLE_GAP_PX: f32 = 6.0;
/// `sub-lane` 行の `PresenceDot` 直径。
pub(crate) const SUB_DOT_DIAMETER_PX: f32 = 7.5;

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
    /// 子の位置（最後の子か）と枝終点 `end_x` から `├─` / `╰─` を選ぶ。
    #[must_use]
    pub(crate) fn connector_to(is_last: bool, trunk_x: f32, branch_y: f32, end_x: f32) -> Self {
        if is_last {
            Self::Elbow {
                trunk_x,
                branch_y,
                end_x,
            }
        } else {
            Self::Tee {
                trunk_x,
                branch_y,
                end_x,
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

/// ツリーのガイド線の太さ（1px の極細線）。
pub(crate) const TREE_GUIDE_WIDTH_PX: f32 = 1.0;

/// ガイド線の色と状態。
#[derive(Debug, Clone, Copy)]
pub(crate) struct TreeGuideStyle {
    /// 静止しているガイド線の色。
    pub(crate) line_color: Rgba,
    /// ガイド線の濃さ。
    pub(crate) line_alpha: f32,
    /// 稼働中・応答待ちに通るスイープの光の色（`needs_you` でも色は変えず、重力だけで誘導する）。
    pub(crate) sweep_color: Rgba,
    pub(crate) activity: AmbientFlowActivity,
    pub(crate) tuning: AmbientTuning,
    /// スイープの遅れ（拍）。正なら親より遅れて通り、親 → 子へ光が伝わる。
    pub(crate) delay_beats: f32,
}

impl TreeGuideStyle {
    /// 枝の状態から色と動きを決める。アクティブな枝は `brand_primary` の線、それ以外は地トーンの
    /// 極細線。稼働中・応答待ちの枝だけ、親から子へ 1 本の淡い光が拍の間合いを置いて通る。
    #[must_use]
    pub(crate) fn for_branch(
        theme: &CreoTheme,
        tuning: AmbientTuning,
        flags: BranchFlags,
        delay_beats: f32,
    ) -> Self {
        let BranchFlags {
            is_active,
            is_working,
            is_needs_you,
        } = flags;
        let (line_color, line_alpha) = if is_active {
            (to_rgba(theme.brand_primary), 0.85)
        } else {
            (to_rgba(theme.text_tertiary), tuning.guide_opacity)
        };
        Self {
            line_color,
            line_alpha,
            sweep_color: to_rgba(theme.brand_primary),
            activity: branch_activity(is_active, is_working, is_needs_you),
            tuning,
            delay_beats,
        }
    }
}

/// 枝の状態（選択中・稼働中・応答待ち）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct BranchFlags {
    pub(crate) is_active: bool,
    pub(crate) is_working: bool,
    pub(crate) is_needs_you: bool,
}

/// 応答待ち（`is_lane_needs_you`）は `NeedsYou`、稼働中（`is_lane_working`）は `Active`、
/// 選択中は `Focused`、それ以外は `Calm`。
#[must_use]
pub(crate) fn branch_activity(
    is_active: bool,
    is_working: bool,
    is_needs_you: bool,
) -> AmbientFlowActivity {
    if is_needs_you {
        AmbientFlowActivity::NeedsYou
    } else if is_working {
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
/// 線は常に静止して描き、稼働中・応答待ちの部分にだけシングルスイープを重ねる（向きは `vp-rhythm`、
/// 遅れは拍、進み方は状態の重力）。次のフレームを要求するのはそのときだけ。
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
                let delay_secs = style.delay_beats * style.tuning.beat_secs();
                if let Some(progress) = rhythm_sweep_progress(
                    elapsed,
                    style.tuning.branch_timing(),
                    delay_secs,
                    style.activity.effective_gravity(style.tuning.gravity),
                ) {
                    let oriented = poly.oriented(style.tuning.dir_x, style.tuning.dir_y);
                    paint_single_sweep(
                        window,
                        bounds.origin,
                        &oriented,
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

/// 幅付きの 1 段ぶんガター（行の高さいっぱい）。
pub(crate) fn render_sized_tree_gutter(
    gutter_spec: SizedTreeGuide,
    styles: TreeGuideStyles,
) -> AnyElement {
    let gutter = div()
        .w(logical_px(gutter_spec.width_px))
        .flex_shrink_0()
        .relative();
    if matches!(gutter_spec.guide, TreeGuide::Spacer) {
        return gutter.into_any_element();
    }
    gutter
        .child(
            tree_guide_canvas(gutter_spec.guide, styles)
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

/// 幅付きの 1 段ガター。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SizedTreeGuide {
    pub(crate) width_px: f32,
    pub(crate) guide: TreeGuide,
}

/// 稼働リストの横の幾何（calculation の結果）。Lead がピンを持つ Repo が 1 つでもあれば、全 Repo の行の
/// 行頭に `#N` の列を空けて `PresenceDot` と幹の X を揃える。1 つも無ければ列ごと詰める。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct LiveTreeLayout {
    /// Repo の行（Lead の 1 行 / 見出し行）の `#N` 列の幅。
    pub(crate) lead_pin_w: f32,
}

impl LiveTreeLayout {
    #[must_use]
    pub(crate) const fn new(any_lead_pinned: bool) -> Self {
        Self {
            lead_pin_w: if any_lead_pinned {
                PIN_SLOT_WIDTH_PX
            } else {
                0.0
            },
        }
    }

    /// sub-lane を吊るす幹の X = Repo の行の `PresenceDot` の中心。
    #[must_use]
    pub(crate) fn trunk_x(self) -> f32 {
        LANE_ROW_PAD_LEFT_PX + self.lead_pin_w + LEAD_DOT_DIAMETER_PX * 0.5
    }

    /// sub-lane 行の左に置くガターの幅。
    #[must_use]
    pub(crate) fn sub_gutter_w(self) -> f32 {
        self.trunk_x() + TREE_BRANCH_LEN_PX
    }

    /// Repo の行のタイトル側の文字頭 X（選択中の詳細行もここに揃える）。
    #[must_use]
    pub(crate) fn lead_text_x(self) -> f32 {
        LANE_ROW_PAD_LEFT_PX + self.lead_pin_w + LEAD_DOT_DIAMETER_PX + DOT_TITLE_GAP_PX
    }

    /// sub-lane 行へ伸ばす枝（途中の子は `├─`、最後の子は `╰─`）。
    #[must_use]
    pub(crate) fn sub_connector(self, is_last: bool) -> SizedTreeGuide {
        self.level_one(TreeGuide::connector_to(
            is_last,
            self.trunk_x(),
            LANE_ROW_HEIGHT_PX * 0.5,
            self.sub_gutter_w(),
        ))
    }

    /// sub-lane 行の下に続く付属の行（Subagent・フォーム）の左に置くガター。後に兄弟が続くなら `│`。
    #[must_use]
    pub(crate) fn continuation(self, continues: bool) -> SizedTreeGuide {
        self.level_one(TreeGuide::continuation(continues, self.trunk_x()))
    }

    /// Repo の行を兼ねる Lead の Subagent の枝（子枝の Lead は [`sub_subagent_connector`] を使う）。
    #[must_use]
    pub(crate) fn lead_subagent_connector(self, continues: bool) -> SizedTreeGuide {
        self.level_one(TreeGuide::connector_to(
            !continues,
            self.trunk_x(),
            SUBAGENT_BRANCH_Y_PX,
            self.sub_gutter_w(),
        ))
    }

    fn level_one(self, guide: TreeGuide) -> SizedTreeGuide {
        SizedTreeGuide {
            width_px: self.sub_gutter_w(),
            guide,
        }
    }
}

/// sub-lane 行の中での `PresenceDot` の中心 X（行の左端から）。
#[must_use]
pub(crate) fn sub_dot_center_x(pinned: bool) -> f32 {
    sub_text_x(pinned) - DOT_TITLE_GAP_PX - SUB_DOT_DIAMETER_PX * 0.5
}

/// sub-lane 行の中でのタイトルの文字頭 X（行の左端から）。
#[must_use]
pub(crate) fn sub_text_x(pinned: bool) -> f32 {
    let pin_w = if pinned { PIN_SLOT_WIDTH_PX } else { 0.0 };
    LANE_ROW_PAD_LEFT_PX + pin_w + SUB_DOT_DIAMETER_PX + DOT_TITLE_GAP_PX
}

/// 子枝の lane（Lead / sub-lane）の Subagent の枝（その行の左端から始まる 2 段目のガター）。
#[must_use]
pub(crate) fn sub_subagent_connector(pinned: bool, continues: bool) -> SizedTreeGuide {
    let trunk_x = sub_dot_center_x(pinned);
    let width_px = trunk_x + TREE_BRANCH_LEN_PX;
    SizedTreeGuide {
        width_px,
        guide: TreeGuide::connector_to(!continues, trunk_x, SUBAGENT_BRANCH_Y_PX, width_px),
    }
}

/// 1 行コンパクト行（稼働リスト / Paused）の図アイコンサイズ。
#[must_use]
pub(crate) fn compact_figure_repo_icon_px(repo_icon_size: f32) -> f32 {
    use super::editor_host::DEFAULT_SIDEBAR_REPO_ICON_SIZE_PX;
    use super::repo_icon::REPO_ICON_FIGURE_PX;
    let base = if repo_icon_size.is_finite() {
        repo_icon_size
    } else {
        DEFAULT_SIDEBAR_REPO_ICON_SIZE_PX
    };
    (base * 0.65).round().clamp(REPO_ICON_FIGURE_PX, 20.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    #[test]
    fn live_tree_trunk_runs_under_the_lead_dot_with_and_without_the_pin_column() {
        let bare = LiveTreeLayout::new(false);
        let pinned = LiveTreeLayout::new(true);
        assert!(approx(bare.trunk_x(), 8.0));
        assert!(approx(pinned.trunk_x(), bare.trunk_x() + PIN_SLOT_WIDTH_PX));
        for layout in [bare, pinned] {
            // 幹 = dot の中心、枝は必ず幹より右で終わり、文字頭は dot の右
            assert!(layout.sub_gutter_w() > layout.trunk_x() + TREE_CORNER_RADIUS_PX);
            assert!(approx(
                layout.lead_text_x(),
                layout.trunk_x() + LEAD_DOT_DIAMETER_PX * 0.5 + DOT_TITLE_GAP_PX
            ));
        }
        // World パネルと共有する 1 段ガターの幹も、幅の中に収まる
        const { assert!(TREE_L2_TRUNK_X + TREE_CORNER_RADIUS_PX < TREE_LEVEL_GUTTER_PX) };
    }

    #[test]
    fn live_tree_uses_tee_for_middle_and_elbow_for_last_sub_lane() {
        let layout = LiveTreeLayout::new(false);
        let mid = layout.sub_connector(false);
        let last = layout.sub_connector(true);
        let y = LANE_ROW_HEIGHT_PX * 0.5;
        assert_eq!(
            mid.guide,
            TreeGuide::Tee {
                trunk_x: layout.trunk_x(),
                branch_y: y,
                end_x: layout.sub_gutter_w(),
            }
        );
        assert_eq!(
            last.guide,
            TreeGuide::Elbow {
                trunk_x: layout.trunk_x(),
                branch_y: y,
                end_x: layout.sub_gutter_w(),
            }
        );
        assert_eq!(
            layout.continuation(true).guide,
            TreeGuide::Trunk {
                trunk_x: layout.trunk_x()
            }
        );
        assert_eq!(layout.continuation(false).guide, TreeGuide::Spacer);
        // 後に Subagent が続く間は幹を途切れさせない
        assert!(matches!(
            layout.lead_subagent_connector(true).guide,
            TreeGuide::Tee { .. }
        ));
        assert!(matches!(
            layout.lead_subagent_connector(false).guide,
            TreeGuide::Elbow { .. }
        ));
    }

    #[test]
    fn sub_lane_pin_shifts_dot_text_and_subagent_trunk_together() {
        for pinned in [false, true] {
            let shift = if pinned { PIN_SLOT_WIDTH_PX } else { 0.0 };
            assert!(approx(
                sub_dot_center_x(pinned),
                LANE_ROW_PAD_LEFT_PX + shift + SUB_DOT_DIAMETER_PX * 0.5
            ));
            let sa = sub_subagent_connector(pinned, false);
            assert!(matches!(
                sa.guide,
                TreeGuide::Elbow { trunk_x, .. } if approx(trunk_x, sub_dot_center_x(pinned))
            ));
        }
    }

    #[test]
    fn connector_picks_tee_for_middle_children_and_elbow_for_last() {
        assert!(matches!(
            TreeGuide::connector_to(false, 8.0, 12.0, TREE_LEVEL_GUTTER_PX),
            TreeGuide::Tee { .. }
        ));
        assert!(matches!(
            TreeGuide::connector_to(true, 8.0, 12.0, TREE_LEVEL_GUTTER_PX),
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
        let tee = tree_guide_polylines(
            TreeGuide::connector_to(false, 8.0, 12.0, TREE_LEVEL_GUTTER_PX),
            40.0,
        );
        assert_eq!(tee.len(), 2);
        assert_eq!(tee[0].0.points(), &[(8.0, 0.0), (8.0, 40.0)]);
        assert_eq!(
            tee[1].0.points(),
            &[(8.0, 12.0), (TREE_LEVEL_GUTTER_PX, 12.0)]
        );
        // ハイライトは枝だけに載り、兄弟で共有する幹には載らない
        assert_eq!((tee[0].1, tee[1].1), (GuidePart::Trunk, GuidePart::Branch));

        // `╰─` は上端から折れて右端で終わる（下端まで行かない）
        let elbow = tree_guide_polylines(
            TreeGuide::connector_to(true, 5.0, 12.0, TREE_LEVEL_GUTTER_PX),
            40.0,
        );
        assert_eq!(elbow.len(), 1);
        assert_eq!(elbow[0].1, GuidePart::Branch);
        let start = elbow[0].0.sample_at(0.0).unwrap();
        let end = elbow[0].0.sample_at(elbow[0].0.total_len()).unwrap();
        assert!(approx(start.0, 5.0) && approx(start.1, 0.0));
        assert!(approx(end.0, TREE_LEVEL_GUTTER_PX) && approx(end.1, 12.0));

        // 枝の Y が行の高さを超えても行の中に収める
        let clamped = tree_guide_polylines(
            TreeGuide::connector_to(false, 8.0, 99.0, TREE_LEVEL_GUTTER_PX),
            20.0,
        );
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
    fn branch_activity_prefers_needs_you_then_working_then_selected() {
        assert_eq!(
            branch_activity(false, false, true),
            AmbientFlowActivity::NeedsYou
        );
        assert_eq!(
            branch_activity(true, true, true),
            AmbientFlowActivity::NeedsYou
        );
        assert_eq!(
            branch_activity(false, true, false),
            AmbientFlowActivity::Active
        );
        assert_eq!(
            branch_activity(true, true, false),
            AmbientFlowActivity::Active
        );
        assert_eq!(
            branch_activity(true, false, false),
            AmbientFlowActivity::Focused
        );
        assert_eq!(
            branch_activity(false, false, false),
            AmbientFlowActivity::Calm
        );
    }

    #[test]
    fn default_tree_polylines_already_flow_right_and_down() {
        // 既定の向き（右・下）では、幾何の描き順をそのまま流れる（反転しない）
        use super::super::ambient_path::{HorizontalFlow, VerticalFlow};
        let guides = [
            TreeGuide::Trunk { trunk_x: 5.0 },
            TreeGuide::Tee {
                trunk_x: 5.0,
                branch_y: 12.0,
                end_x: TREE_LEVEL_GUTTER_PX,
            },
            TreeGuide::Elbow {
                trunk_x: 5.0,
                branch_y: 12.0,
                end_x: TREE_LEVEL_GUTTER_PX,
            },
            TreeGuide::Stub {
                trunk_x: TREE_L2_TRUNK_X,
                top_y: 4.0,
            },
        ];
        let mut checked = 0;
        for guide in guides {
            for (poly, _) in tree_guide_polylines(guide, 30.0) {
                let o = poly.oriented(HorizontalFlow::Right, VerticalFlow::Down);
                assert_eq!(o.points(), poly.points(), "{guide:?}");
                checked += 1;
            }
        }
        assert!(checked >= 4);
    }

    // mem_1Ci6gTED4r5JnMDivWCFAA: 縦マスター基準線（Keyline）連動ジオメトリ
    #[test]
    fn compact_repo_icon_size_scales_and_stays_inside_the_quiet_row() {
        for raw in [14.0, 26.0, 29.0, 36.0, f32::NAN] {
            let px = compact_figure_repo_icon_px(raw);
            assert!((13.5..=20.0).contains(&px), "raw={raw}: px={px}");
            assert!(px < LANE_ROW_HEIGHT_PX);
        }
        assert!(approx(compact_figure_repo_icon_px(26.0), 17.0));
    }
}
