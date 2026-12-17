//! Lanes サイドバーの 3 段ネストツリー（`project > lead > sub-lane`）のガイド線と、
//! 幾何の定数。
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
/// 第 1 段の幹の X（ガター内）。Project ヘッダーの `PresenceDot` 中心の真下
/// （ヘッダー行の左 padding 2px + dot 直径 6px の半分）。
pub(crate) const TREE_L1_TRUNK_X: f32 = PROJECT_HEADER_PAD_X_PX + PROJECT_DOT_DIAMETER_PX * 0.5;
/// 第 2 段の幹の X（第 2 段ガター内）。`lead` 行の `PresenceDot` 中心の真下。
pub(crate) const TREE_L2_TRUNK_X: f32 =
    LANE_ROW_BORDER_PX + LEAD_ROW_PAD_LEFT_PX + LEAD_DOT_DIAMETER_PX * 0.5;
/// `╰─` の角丸半径。
pub(crate) const TREE_CORNER_RADIUS_PX: f32 = 4.0;

/// Project ヘッダー行の高さ（操作ボタン 19px と同じ。ラベルもこの高さの縦中央に並べる）。
pub(crate) const PROJECT_HEADER_ROW_PX: f32 = 19.0;
/// Project ヘッダー行の左 padding。
pub(crate) const PROJECT_HEADER_PAD_X_PX: f32 = 2.0;
/// Project ヘッダーの `PresenceDot` 直径。
pub(crate) const PROJECT_DOT_DIAMETER_PX: f32 = 6.0;
/// Project ヘッダーの `PresenceDot` と `RepoIcon` の間隔。
pub(crate) const PROJECT_DOT_ICON_GAP_PX: f32 = 5.0;
/// Project ヘッダーの `RepoIcon` とタイトル右カラム（縦マスター基準線）の間隔。
pub(crate) const PROJECT_ICON_TITLE_GAP_PX: f32 = 7.0;
/// Project ヘッダー 2 段構成（タイトル行 + 操作バー）の最小高さ。
pub(crate) const PROJECT_HEADER_MIN_HEIGHT_PX: f32 = 40.0;
/// lane 行の枠線幅（`border_1`）。
pub(crate) const LANE_ROW_BORDER_PX: f32 = 1.0;
/// `lead` 行の左 padding。
pub(crate) const LEAD_ROW_PAD_LEFT_PX: f32 = 3.0;
/// `sub-lane` 行の左 padding。
pub(crate) const SUB_ROW_PAD_LEFT_PX: f32 = 4.0;
/// `lead` 行の `PresenceDot` 直径。
pub(crate) const LEAD_DOT_DIAMETER_PX: f32 = 8.0;
/// `lead` 行の `PresenceDot` とタイトル文字頭の間隔（`8.0 + 6.0 = 14.0`）。
pub(crate) const LEAD_DOT_TITLE_GAP_PX: f32 = 6.0;
/// `lead` カード内部（padding の内側）での全テキスト行の左インデント（`14.0px`）。
pub(crate) const LEAD_CONTENT_INDENT_PX: f32 = LEAD_DOT_DIAMETER_PX + LEAD_DOT_TITLE_GAP_PX;
/// `lead` カード枠の左外縁からタイトル・status・meta 文字頭までの合計オフセット（`1.0 + 3.0 + 14.0 = 18.0px`）。
pub(crate) const LEAD_TEXT_OFFSET_PX: f32 =
    LANE_ROW_BORDER_PX + LEAD_ROW_PAD_LEFT_PX + LEAD_CONTENT_INDENT_PX;
/// アイコン無し時も含めた縦マスター基準線 X の最小値（`16.0 + 18.0 = 34.0px`）。
pub(crate) const MIN_FOCUS_KEYLINE_X_PX: f32 = TREE_LEVEL_GUTTER_PX + LEAD_TEXT_OFFSET_PX;
/// Selected カード外周の左右余白合計（一覧 px 8 + カード枠 2 + content_col pl 4 + pr 6 = 20px）。
pub(crate) const FOCUS_CARD_OUTER_CHROME_PX: f32 = 20.0;
/// 最小サイドバー幅（200px）でも確保する基準線右側の最小本文幅。
pub(crate) const FOCUS_MIN_BODY_WIDTH_PX: f32 = 120.0;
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

/// ツリーのガイド線の太さ（静かで上品な極細線）。
pub(crate) const TREE_GUIDE_WIDTH_PX: f32 = 1.15;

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

/// Project ヘッダー左カラムの高さ（2 段右カラムと調和しつつ大きなアイコンも収める）。
#[must_use]
pub(crate) fn project_header_left_height(icon_px: f32) -> f32 {
    let safe = if icon_px.is_finite() {
        icon_px.max(0.0)
    } else {
        0.0
    };
    safe.max(PROJECT_HEADER_MIN_HEIGHT_PX)
}

/// アイコンサイズに応じた Project ヘッダー `PresenceDot` 真下の幹開始 Y。
#[must_use]
pub(crate) fn project_header_stub_top_for_icon(icon_px: f32) -> f32 {
    project_header_left_height(icon_px) * 0.5 + PROJECT_DOT_DIAMETER_PX * 0.5 + 1.0
}

/// Selected カードの縦マスター基準線（Keyline）と第 1 段・第 2 段ガター幅の純粋計算結果。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct FocusTreeLayout {
    pub(crate) icon_px: f32,
    pub(crate) header_left_h: f32,
    pub(crate) header_stub_top_y: f32,
    pub(crate) keyline_x: f32,
    pub(crate) l1_gutter_w: f32,
    pub(crate) l2_gutter_w: f32,
}

impl FocusTreeLayout {
    #[must_use]
    pub(crate) fn compute(raw_icon_px: f32, has_icon: bool, sidebar_width: f32) -> Self {
        use super::editor_host::{
            DEFAULT_SIDEBAR_REPO_ICON_SIZE_PX, DEFAULT_SIDEBAR_WIDTH_PX,
            SIDEBAR_REPO_ICON_SIZE_MAX, SIDEBAR_REPO_ICON_SIZE_MIN, SIDEBAR_WIDTH_MIN,
        };
        let min_icon = SIDEBAR_REPO_ICON_SIZE_MIN as f32;
        let max_icon = SIDEBAR_REPO_ICON_SIZE_MAX as f32;
        let base_icon = if raw_icon_px.is_finite() {
            raw_icon_px.clamp(min_icon, max_icon)
        } else {
            DEFAULT_SIDEBAR_REPO_ICON_SIZE_PX
        };
        let safe_sidebar = if sidebar_width.is_finite() {
            sidebar_width.max(SIDEBAR_WIDTH_MIN as f32)
        } else {
            DEFAULT_SIDEBAR_WIDTH_PX
        };
        let fixed_left_gaps = PROJECT_HEADER_PAD_X_PX
            + PROJECT_DOT_DIAMETER_PX
            + PROJECT_DOT_ICON_GAP_PX
            + PROJECT_ICON_TITLE_GAP_PX;
        let max_keyline_x = (safe_sidebar - FOCUS_CARD_OUTER_CHROME_PX - FOCUS_MIN_BODY_WIDTH_PX)
            .max(MIN_FOCUS_KEYLINE_X_PX);

        let (icon_px, keyline_x) = if has_icon {
            let max_allowed_icon = (max_keyline_x - fixed_left_gaps).max(min_icon);
            let icon = base_icon.min(max_allowed_icon);
            (icon, fixed_left_gaps + icon)
        } else {
            (0.0, MIN_FOCUS_KEYLINE_X_PX)
        };
        let l1_gutter_w = (keyline_x - LEAD_TEXT_OFFSET_PX).max(TREE_LEVEL_GUTTER_PX);
        let l2_gutter_w = (keyline_x - l1_gutter_w).max(TREE_LEVEL_GUTTER_PX);
        let header_left_h = project_header_left_height(icon_px);
        let header_stub_top_y = project_header_stub_top_for_icon(icon_px);

        Self {
            icon_px,
            header_left_h,
            header_stub_top_y,
            keyline_x,
            l1_gutter_w,
            l2_gutter_w,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn lead_dot_center_x(self) -> f32 {
        self.l1_gutter_w + TREE_L2_TRUNK_X
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn lead_text_start_x(self) -> f32 {
        self.l1_gutter_w + LEAD_TEXT_OFFSET_PX
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn l2_trunk_abs_x(self) -> f32 {
        self.l1_gutter_w + TREE_L2_TRUNK_X
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn sub_card_left_x(self) -> f32 {
        self.l1_gutter_w + self.l2_gutter_w
    }
}

/// 幅付きの 1 段ガター。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SizedTreeGuide {
    pub(crate) width_px: f32,
    pub(crate) guide: TreeGuide,
}

/// 幅付きガターの組（lane 行・インラインカード・子 stub）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SizedFocusLaneGuides {
    pub(crate) row: Vec<SizedTreeGuide>,
    pub(crate) cards: Vec<SizedTreeGuide>,
    pub(crate) child_stub_top: Option<f32>,
}

#[must_use]
pub(crate) fn focus_lane_guides_for_layout(
    role: FocusLaneRole,
    row_dot_center_y: f32,
    layout: FocusTreeLayout,
) -> SizedFocusLaneGuides {
    match role {
        FocusLaneRole::Lead {
            has_subs,
            tree_expanded,
        } => {
            let opens_children = has_subs && tree_expanded;
            SizedFocusLaneGuides {
                row: vec![SizedTreeGuide {
                    width_px: layout.l1_gutter_w,
                    guide: TreeGuide::connector_to(
                        true,
                        TREE_L1_TRUNK_X,
                        row_dot_center_y,
                        layout.l1_gutter_w,
                    ),
                }],
                cards: vec![
                    SizedTreeGuide {
                        width_px: layout.l1_gutter_w,
                        guide: TreeGuide::Spacer,
                    },
                    SizedTreeGuide {
                        width_px: layout.l2_gutter_w,
                        guide: TreeGuide::continuation(opens_children, TREE_L2_TRUNK_X),
                    },
                ],
                child_stub_top: opens_children
                    .then_some(row_dot_center_y + LEAD_DOT_DIAMETER_PX * 0.5 + 1.0),
            }
        }
        FocusLaneRole::Sub { is_last } => SizedFocusLaneGuides {
            row: vec![
                SizedTreeGuide {
                    width_px: layout.l1_gutter_w,
                    guide: TreeGuide::Spacer,
                },
                SizedTreeGuide {
                    width_px: layout.l2_gutter_w,
                    guide: TreeGuide::connector_to(
                        is_last,
                        TREE_L2_TRUNK_X,
                        SUB_ROW_WRAP_PAD_Y_PX + row_dot_center_y,
                        layout.l2_gutter_w,
                    ),
                },
            ],
            cards: vec![
                SizedTreeGuide {
                    width_px: layout.l1_gutter_w,
                    guide: TreeGuide::Spacer,
                },
                SizedTreeGuide {
                    width_px: layout.l2_gutter_w,
                    guide: TreeGuide::continuation(!is_last, TREE_L2_TRUNK_X),
                },
            ],
            child_stub_top: None,
        },
        FocusLaneRole::OrphanSub { is_last } => SizedFocusLaneGuides {
            row: vec![SizedTreeGuide {
                width_px: layout.l1_gutter_w,
                guide: TreeGuide::connector_to(
                    is_last,
                    TREE_L1_TRUNK_X,
                    SUB_ROW_WRAP_PAD_Y_PX + row_dot_center_y,
                    layout.l1_gutter_w,
                ),
            }],
            cards: vec![SizedTreeGuide {
                width_px: layout.l1_gutter_w,
                guide: TreeGuide::continuation(!is_last, TREE_L1_TRUNK_X),
            }],
            child_stub_top: None,
        },
    }
}

/// 稼働中の Subagent 子枝の左に並べる幅付きガター列。
#[must_use]
pub(crate) fn subagent_row_guides(
    role: FocusLaneRole,
    lane_guides: &SizedFocusLaneGuides,
    continues: bool,
    branch_y: f32,
    sub_dot_x: f32,
    layout: FocusTreeLayout,
) -> Vec<SizedTreeGuide> {
    let mut gutters = lane_guides.cards.clone();
    if matches!(role, FocusLaneRole::Lead { .. }) {
        gutters.pop();
        gutters.push(SizedTreeGuide {
            width_px: layout.l2_gutter_w,
            guide: TreeGuide::connector_to(
                !continues,
                TREE_L2_TRUNK_X,
                branch_y,
                layout.l2_gutter_w,
            ),
        });
    } else {
        gutters.push(SizedTreeGuide {
            width_px: TREE_LEVEL_GUTTER_PX,
            guide: TreeGuide::connector_to(!continues, sub_dot_x, branch_y, TREE_LEVEL_GUTTER_PX),
        });
    }
    gutters
}

/// `keyline_x` によるガター拡幅を加味して、lane 行の操作ボタン群を下段へ回すか判定する。
#[must_use]
pub(crate) fn focus_row_is_compact_for_keyline(sidebar_width: f32, keyline_x: f32) -> bool {
    let extra_indent = (keyline_x - TREE_LEVEL_GUTTER_PX * 2.0).max(0.0);
    focus_row_is_compact(sidebar_width - extra_indent)
}

/// 非 Focus 1 行コンパクト行（PROCESSINGS flat root / starting / PAUSED）の図アイコンサイズ。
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

/// 非 Focus 1 行コンパクト行（PROCESSINGS flat sub-lane）の地アイコンサイズ。
#[must_use]
pub(crate) fn compact_ground_repo_icon_px(repo_icon_size: f32) -> f32 {
    use super::editor_host::DEFAULT_SIDEBAR_REPO_ICON_SIZE_PX;
    use super::repo_icon::REPO_ICON_GROUND_PX;
    let base = if repo_icon_size.is_finite() {
        repo_icon_size
    } else {
        DEFAULT_SIDEBAR_REPO_ICON_SIZE_PX
    };
    (base * 0.5).round().clamp(REPO_ICON_GROUND_PX, 15.0)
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
            assert!(TREE_LEVEL_GUTTER_PX > trunk + TREE_CORNER_RADIUS_PX);
        }
    }

    #[test]
    fn two_levels_of_gutter_stay_compact_at_minimum_sidebar_width() {
        // 最小ガター 2 段の基準は 28〜32px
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
    fn lead_without_sub_lanes_still_connects_project_to_lead_with_elbow() {
        let layout = FocusTreeLayout::compute(26.0, true, 304.0);
        let g = focus_lane_guides_for_layout(
            FocusLaneRole::Lead {
                has_subs: false,
                tree_expanded: true,
            },
            12.0,
            layout,
        );
        // `● project` ➔ `╰─ ● lead` は sub-lane が 0 本でも必ず引く
        assert_eq!(
            g.row,
            vec![SizedTreeGuide {
                width_px: layout.l1_gutter_w,
                guide: TreeGuide::Elbow {
                    trunk_x: TREE_L1_TRUNK_X,
                    branch_y: 12.0,
                    end_x: layout.l1_gutter_w,
                },
            }]
        );
        assert_eq!(g.child_stub_top, None);
        assert_eq!(
            g.cards,
            vec![
                SizedTreeGuide {
                    width_px: layout.l1_gutter_w,
                    guide: TreeGuide::Spacer,
                },
                SizedTreeGuide {
                    width_px: layout.l2_gutter_w,
                    guide: TreeGuide::Spacer,
                },
            ]
        );
    }

    #[test]
    fn lead_with_expanded_subs_drops_second_trunk_through_its_inline_cards() {
        let layout = FocusTreeLayout::compute(26.0, true, 304.0);
        let g = focus_lane_guides_for_layout(
            FocusLaneRole::Lead {
                has_subs: true,
                tree_expanded: true,
            },
            12.0,
            layout,
        );
        assert_eq!(g.child_stub_top, Some(12.0 + 4.0 + 1.0));
        assert_eq!(
            g.cards,
            vec![
                SizedTreeGuide {
                    width_px: layout.l1_gutter_w,
                    guide: TreeGuide::Spacer,
                },
                SizedTreeGuide {
                    width_px: layout.l2_gutter_w,
                    guide: TreeGuide::Trunk {
                        trunk_x: TREE_L2_TRUNK_X,
                    },
                },
            ]
        );
        // 折りたたみ中は第 2 段の幹を出さない
        let collapsed = focus_lane_guides_for_layout(
            FocusLaneRole::Lead {
                has_subs: true,
                tree_expanded: false,
            },
            12.0,
            layout,
        );
        assert_eq!(collapsed.child_stub_top, None);
        assert_eq!(collapsed.cards[1].guide, TreeGuide::Spacer);
    }

    #[test]
    fn sub_lanes_hang_at_second_level_and_keep_trunk_for_following_siblings() {
        let layout = FocusTreeLayout::compute(26.0, true, 304.0);
        let mid = focus_lane_guides_for_layout(FocusLaneRole::Sub { is_last: false }, 12.0, layout);
        assert_eq!(mid.row.len(), 2);
        assert_eq!(mid.row[0].guide, TreeGuide::Spacer);
        assert_eq!(
            mid.row[1],
            SizedTreeGuide {
                width_px: layout.l2_gutter_w,
                guide: TreeGuide::Tee {
                    trunk_x: TREE_L2_TRUNK_X,
                    branch_y: SUB_ROW_WRAP_PAD_Y_PX + 12.0,
                    end_x: layout.l2_gutter_w,
                },
            }
        );
        assert_eq!(
            mid.cards[1].guide,
            TreeGuide::Trunk {
                trunk_x: TREE_L2_TRUNK_X
            }
        );

        let last = focus_lane_guides_for_layout(FocusLaneRole::Sub { is_last: true }, 12.0, layout);
        assert!(matches!(last.row[1].guide, TreeGuide::Elbow { .. }));
        assert_eq!(last.cards[1].guide, TreeGuide::Spacer);
        // 2 段ぶんのガター合計幅が keyline_x にピタッと揃う
        assert!(approx(
            mid.row[0].width_px + mid.row[1].width_px,
            layout.keyline_x
        ));
    }

    #[test]
    fn orphan_sub_lanes_fall_back_to_first_level_branches() {
        let layout = FocusTreeLayout::compute(26.0, true, 304.0);
        let mid =
            focus_lane_guides_for_layout(FocusLaneRole::OrphanSub { is_last: false }, 12.0, layout);
        assert_eq!(mid.row.len(), 1);
        assert!(matches!(
            mid.row[0].guide,
            TreeGuide::Tee { trunk_x, .. } if approx(trunk_x, TREE_L1_TRUNK_X)
        ));
        assert_eq!(
            mid.cards,
            vec![SizedTreeGuide {
                width_px: layout.l1_gutter_w,
                guide: TreeGuide::Trunk {
                    trunk_x: TREE_L1_TRUNK_X,
                },
            }]
        );
        let last =
            focus_lane_guides_for_layout(FocusLaneRole::OrphanSub { is_last: true }, 12.0, layout);
        assert!(matches!(last.row[0].guide, TreeGuide::Elbow { .. }));
        assert_eq!(last.cards[0].guide, TreeGuide::Spacer);
    }

    #[test]
    fn project_header_stub_starts_just_below_project_dot() {
        assert!(approx(
            project_header_stub_top_for_icon(26.0),
            20.0 + 3.0 + 1.0
        ));
        assert!(approx(
            project_header_stub_top_for_icon(36.0),
            20.0 + 3.0 + 1.0
        ));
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
            TreeGuide::Trunk {
                trunk_x: TREE_L1_TRUNK_X,
            },
            TreeGuide::Tee {
                trunk_x: TREE_L1_TRUNK_X,
                branch_y: 12.0,
                end_x: TREE_LEVEL_GUTTER_PX,
            },
            TreeGuide::Elbow {
                trunk_x: TREE_L1_TRUNK_X,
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
    fn focus_tree_layout_aligns_keyline_lead_text_l2_trunk_and_sub_card_across_icon_sizes() {
        for (icon_px, expected_keyline, expected_l1) in [
            (14.0, 34.0, 16.0),
            (26.0, 46.0, 28.0),
            (29.0, 49.0, 31.0),
            (36.0, 56.0, 38.0),
        ] {
            let layout = FocusTreeLayout::compute(icon_px, true, 304.0);
            assert!(approx(layout.icon_px, icon_px), "icon_px={icon_px}");
            assert!(
                approx(layout.keyline_x, expected_keyline),
                "icon_px={icon_px}: keyline_x={}",
                layout.keyline_x
            );
            assert!(
                approx(layout.l1_gutter_w, expected_l1),
                "icon_px={icon_px}: l1={}",
                layout.l1_gutter_w
            );
            assert!(
                approx(layout.l2_gutter_w, 18.0),
                "icon_px={icon_px}: l2={}",
                layout.l2_gutter_w
            );
            // Repo 名・操作バー・Lead 全テキスト頭・Sub-lane カード枠左端がすべて keyline_x に一致
            assert!(approx(layout.lead_text_start_x(), layout.keyline_x));
            assert!(approx(layout.sub_card_left_x(), layout.keyline_x));
            // 第 2 段の幹の絶対 X が Lead ◎ 中心の真下にピタッと一致
            assert!(approx(layout.l2_trunk_abs_x(), layout.lead_dot_center_x()));
            assert!(approx(layout.lead_dot_center_x(), layout.keyline_x - 10.0));
            // 第 1 段の幹は常に Project ● 中心 (5.0) で角丸ぶん以上の横枝余地を持つ
            assert!(layout.l1_gutter_w > TREE_L1_TRUNK_X + TREE_CORNER_RADIUS_PX);
            assert!(layout.l2_gutter_w > TREE_L2_TRUNK_X + TREE_CORNER_RADIUS_PX);
            // ヘッダー stub は左カラム縦中央の dot (半径 3) の 1px 下から始まる
            assert!(approx(
                layout.header_stub_top_y,
                layout.header_left_h * 0.5 + 3.0 + 1.0
            ));
        }

        // アイコン無しフォールバックでも縦マスター基準線が崩れず最小ガター 16px を維持
        let no_icon = FocusTreeLayout::compute(26.0, false, 304.0);
        assert!(approx(no_icon.icon_px, 0.0));
        assert!(approx(no_icon.keyline_x, MIN_FOCUS_KEYLINE_X_PX));
        assert!(approx(no_icon.l1_gutter_w, TREE_LEVEL_GUTTER_PX));
        assert!(approx(no_icon.l2_gutter_w, 18.0));
        assert!(approx(no_icon.lead_text_start_x(), no_icon.keyline_x));
        assert!(approx(no_icon.sub_card_left_x(), no_icon.keyline_x));
        assert!(approx(
            no_icon.l2_trunk_abs_x(),
            no_icon.lead_dot_center_x()
        ));

        // 最小サイドバー幅 200px でも本文幅 FOCUS_MIN_BODY_WIDTH_PX 以上が残る
        let at_200 = FocusTreeLayout::compute(36.0, true, 200.0);
        let remaining_body = 200.0 - FOCUS_CARD_OUTER_CHROME_PX - at_200.keyline_x;
        assert!(
            remaining_body >= FOCUS_MIN_BODY_WIDTH_PX,
            "remaining_body={remaining_body}"
        );
        assert!(approx(at_200.lead_text_start_x(), at_200.keyline_x));
        assert!(approx(at_200.sub_card_left_x(), at_200.keyline_x));
        assert!(focus_row_is_compact_for_keyline(200.0, at_200.keyline_x));
        assert!(!focus_row_is_compact_for_keyline(304.0, at_200.keyline_x));
    }

    #[test]
    fn sized_guides_and_subagent_branches_align_trunks_and_endpoints_with_keyline() {
        let layout = FocusTreeLayout::compute(29.0, true, 304.0);
        // Lead 行: 幅 l1_gutter_w (31px)、枝終点 31px
        let lead_guides = focus_lane_guides_for_layout(
            FocusLaneRole::Lead {
                has_subs: true,
                tree_expanded: true,
            },
            12.0,
            layout,
        );
        assert_eq!(
            lead_guides.row,
            vec![SizedTreeGuide {
                width_px: 31.0,
                guide: TreeGuide::Elbow {
                    trunk_x: TREE_L1_TRUNK_X,
                    branch_y: 12.0,
                    end_x: 31.0,
                },
            }]
        );
        assert_eq!(
            lead_guides.cards,
            vec![
                SizedTreeGuide {
                    width_px: 31.0,
                    guide: TreeGuide::Spacer,
                },
                SizedTreeGuide {
                    width_px: 18.0,
                    guide: TreeGuide::Trunk {
                        trunk_x: TREE_L2_TRUNK_X,
                    },
                },
            ]
        );

        // Lead の Subagent 子枝: 幹の絶対 X = 31 + 8 = 39 == Lead ◎ 中心、右端 = 49 == keyline_x
        let lead_sa = subagent_row_guides(
            FocusLaneRole::Lead {
                has_subs: true,
                tree_expanded: true,
            },
            &lead_guides,
            true,
            9.0,
            8.75,
            layout,
        );
        assert_eq!(lead_sa.len(), 2);
        assert!(approx(
            lead_sa[0].width_px + TREE_L2_TRUNK_X,
            layout.lead_dot_center_x()
        ));
        assert!(approx(
            lead_sa[0].width_px + lead_sa[1].width_px,
            layout.keyline_x
        ));
        assert_eq!(
            lead_sa[1].guide,
            TreeGuide::Tee {
                trunk_x: TREE_L2_TRUNK_X,
                branch_y: 9.0,
                end_x: 18.0,
            }
        );

        // Sub-lane 行: 左ガター合計 31 + 18 = 49 == keyline_x
        let sub_guides =
            focus_lane_guides_for_layout(FocusLaneRole::Sub { is_last: false }, 12.0, layout);
        assert_eq!(sub_guides.row.len(), 2);
        assert!(approx(
            sub_guides.row[0].width_px + sub_guides.row[1].width_px,
            layout.keyline_x
        ));
        assert_eq!(
            sub_guides.row[1].guide,
            TreeGuide::Tee {
                trunk_x: TREE_L2_TRUNK_X,
                branch_y: SUB_ROW_WRAP_PAD_Y_PX + 12.0,
                end_x: 18.0,
            }
        );

        // Sub-lane の Subagent 子枝: 幹の絶対 X = keyline_x + sub_dot_x (8.75)
        let sub_dot_x = 8.75;
        let sub_sa = subagent_row_guides(
            FocusLaneRole::Sub { is_last: false },
            &sub_guides,
            false,
            9.0,
            sub_dot_x,
            layout,
        );
        assert_eq!(sub_sa.len(), 3);
        let prefix_w = sub_sa[0].width_px + sub_sa[1].width_px;
        assert!(approx(prefix_w, layout.keyline_x));
        assert_eq!(
            sub_sa[2],
            SizedTreeGuide {
                width_px: TREE_LEVEL_GUTTER_PX,
                guide: TreeGuide::Elbow {
                    trunk_x: sub_dot_x,
                    branch_y: 9.0,
                    end_x: TREE_LEVEL_GUTTER_PX,
                },
            }
        );
    }

    #[test]
    fn compact_repo_icon_sizes_scale_proportionally_and_preserve_figure_ground_hierarchy() {
        for raw in [14.0, 26.0, 29.0, 36.0] {
            let focus_px = FocusTreeLayout::compute(raw, true, 304.0).icon_px;
            let fig_px = compact_figure_repo_icon_px(raw);
            let gnd_px = compact_ground_repo_icon_px(raw);
            assert!(
                (13.5..=20.0).contains(&fig_px),
                "raw={raw}: fig_px={fig_px}"
            );
            assert!(
                (11.0..=15.0).contains(&gnd_px),
                "raw={raw}: gnd_px={gnd_px}"
            );
            assert!(
                gnd_px < fig_px && fig_px <= focus_px,
                "raw={raw}: expected {gnd_px} < {fig_px} <= {focus_px}"
            );
        }
        assert!(approx(compact_figure_repo_icon_px(26.0), 17.0));
        assert!(approx(compact_ground_repo_icon_px(26.0), 13.0));
    }
}
