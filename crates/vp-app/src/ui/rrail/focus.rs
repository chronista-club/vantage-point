//! R-Peek の「出しっぱなし＋フォーカス優先拡大」を決める純粋計算（calculation）。
//!
//! 状態は `Stack`（レール順の各ツールの表示モード）・フォーカス（`active_tab`）・`solo` の 3 つだけ。
//! ここでは描画もイベントも扱わず、「次の状態」と「各 Pane の高さの決め方」だけを返す。
use super::RrailTab;
use super::stack::{Mode, Stack};

/// 2 つ以上展開しているとき、フォーカス中の Pane が最低限確保する高さ（px）。
pub(super) const FOCUS_MIN_H_PX: f32 = 360.;
/// フォーカスしていない展開中の Pane の高さ上限（px）。中身が短ければ自然高さで止まる。
pub(super) const UNFOCUSED_MAX_H_PX: f32 = 220.;

/// 展開中の Pane の本文をどう縦に置くか。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum RrailPaneSizing {
    /// 残りの縦領域を全部使う（`flex_1`）。`min_h` は確保する最低の高さ。
    Fill { min_h: f32 },
    /// 中身の自然高さ。`max_h` を超える分は本文の中でスクロールする。
    NaturalCapped { max_h: f32 },
}

/// R-Peek に並べる 1 行分（見出しと、展開中なら本文）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct PaneSlot {
    pub tab: RrailTab,
    /// `None` は 1 行表示（見出しだけ）。
    pub body: Option<RrailPaneSizing>,
    pub focused: bool,
}

/// レイアウト上のフォーカス。`focus` が展開中ならそれ、そうでなければレール順で最初の展開中ツール。
#[must_use]
pub(super) fn fill_target(stack: &Stack, focus: RrailTab) -> Option<RrailTab> {
    if stack.mode(focus) == Mode::Full {
        return Some(focus);
    }
    stack.items().find(|&t| stack.mode(t) == Mode::Full)
}

/// R-Peek に並べる Pane と、それぞれの高さの決め方。
///
/// - Solo: フォーカス中の 1 つだけを全面に出す（出しっぱなしの構成は `Stack` に残る）。
/// - 展開が 1 つ: それが全面。
/// - 展開が 2 つ以上: フォーカス中が残りを全部使い、他は自然高さ（上限付き）。
#[must_use]
pub(super) fn plan_panes(stack: &Stack, focus: RrailTab, solo: bool) -> Vec<PaneSlot> {
    let target = fill_target(stack, focus);
    if solo && let Some(t) = target {
        return vec![PaneSlot {
            tab: t,
            body: Some(RrailPaneSizing::Fill { min_h: 0. }),
            focused: true,
        }];
    }
    let expanded = stack
        .items()
        .filter(|&t| stack.mode(t) == Mode::Full)
        .count();
    let fill_min = if expanded > 1 { FOCUS_MIN_H_PX } else { 0. };
    stack
        .items()
        .map(|tab| {
            let body = (stack.mode(tab) == Mode::Full).then(|| {
                if Some(tab) == target {
                    RrailPaneSizing::Fill { min_h: fill_min }
                } else {
                    RrailPaneSizing::NaturalCapped {
                        max_h: UNFOCUSED_MAX_H_PX,
                    }
                }
            });
            PaneSlot {
                tab,
                body,
                focused: Some(tab) == target,
            }
        })
        .collect()
}

/// Solo を保ってよいか。展開中のツールが 1 つも無ければ（全部畳んだ・外した・スタックが空）外す。
/// R-Peek の開閉には依らない（`⌘]` で閉じても展開中が残っていれば保つ）。
#[must_use]
pub(super) fn keep_solo(stack: &Stack, focus: RrailTab, solo: bool) -> bool {
    solo && fill_target(stack, focus).is_some()
}

/// R-Rail のアイコンを押したときにすること。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RailClick {
    /// スタックに入れて（または展開して）フォーカスを移す。
    Focus,
    /// スタックから外す。
    Remove,
}

/// 出しっぱなしが前提。外すのは「開いていて、フォーカス中で、展開中」のアイコンをもう一度押したときだけ。
#[must_use]
pub(super) fn rail_click(open: bool, stack: &Stack, focus: RrailTab, tab: RrailTab) -> RailClick {
    if open && focus == tab && stack.mode(tab) == Mode::Full {
        RailClick::Remove
    } else {
        RailClick::Focus
    }
}

/// フォーカス巡回の向き（レール順）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CycleDir {
    Prev,
    Next,
}

/// スタックに入っているツールをレール順でループ巡回した次のフォーカス。空なら `None`。
/// `focus` がスタックに無いときは、向きに応じて先頭か末尾。
#[must_use]
pub(super) fn cycle_focus(stack: &Stack, focus: RrailTab, dir: CycleDir) -> Option<RrailTab> {
    let items: Vec<RrailTab> = stack.items().collect();
    let len = items.len();
    if len == 0 {
        return None;
    }
    let next = match (items.iter().position(|&t| t == focus), dir) {
        (Some(i), CycleDir::Next) => (i + 1) % len,
        (Some(i), CycleDir::Prev) => (i + len - 1) % len,
        (None, CycleDir::Next) => 0,
        (None, CycleDir::Prev) => len - 1,
    };
    Some(items[next])
}

/// `tab` を外したあとのフォーカス。外したのがフォーカス中なら、展開中のツールをレール順で次（無ければ前）へ。
/// 展開中が無ければ畳み中を同じ順で選ぶ。
/// スタックが空になれば `None`（R-Peek を閉じる）。`stack` は外した後の状態を渡す。
#[must_use]
pub(super) fn focus_after_remove(
    stack: &Stack,
    focus: RrailTab,
    removed: RrailTab,
) -> Option<RrailTab> {
    if focus != removed && stack.mode(focus) != Mode::Hidden {
        return Some(focus);
    }
    // 見た目のフォーカス（`fill_target`）とずれないよう、展開中を先に探す。
    let after = |t: &RrailTab| t.index() > removed.index();
    let expanded: Vec<RrailTab> = stack
        .items()
        .filter(|&t| stack.mode(t) == Mode::Full)
        .collect();
    expanded
        .iter()
        .copied()
        .find(after)
        .or_else(|| expanded.last().copied())
        .or_else(|| stack.items().find(after))
        .or_else(|| stack.items().last())
}

/// 折りたたみ（シェブロン）のあとのフォーカス。フォーカス中を畳んだら、残りの展開中へ譲る。
/// 展開した側はそのままフォーカスを得る。`stack` は畳んだ / 展開した後の状態を渡す。
#[must_use]
pub(super) fn focus_after_fold(stack: &Stack, focus: RrailTab, folded: RrailTab) -> RrailTab {
    if stack.mode(folded) == Mode::Full {
        return folded;
    }
    if focus != folded {
        return focus;
    }
    let expanded: Vec<RrailTab> = stack
        .items()
        .filter(|&t| stack.mode(t) == Mode::Full)
        .collect();
    expanded
        .iter()
        .copied()
        .find(|t| t.index() > folded.index())
        .or_else(|| expanded.last().copied())
        .unwrap_or(folded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use RrailTab::*;

    fn stack_of(full: &[RrailTab], line: &[RrailTab]) -> Stack {
        let mut s = Stack::default();
        for &t in full {
            s.show(t);
        }
        for &t in line {
            s.show(t);
            s.fold(t);
        }
        s
    }

    fn sizing(slots: &[PaneSlot], tab: RrailTab) -> Option<RrailPaneSizing> {
        slots.iter().find(|s| s.tab == tab).and_then(|s| s.body)
    }

    #[test]
    fn single_expanded_tool_fills_the_whole_peek() {
        let s = stack_of(&[Inspector], &[Chains]);
        let slots = plan_panes(&s, Inspector, false);
        assert_eq!(slots.len(), 2);
        assert_eq!(
            sizing(&slots, Inspector),
            Some(RrailPaneSizing::Fill { min_h: 0. })
        );
        assert_eq!(sizing(&slots, Chains), None, "1 行表示は本文なし");
    }

    #[test]
    fn focused_fills_and_others_hug_their_content() {
        let s = stack_of(&[Subagents, Chains, Inspector], &[]);
        let slots = plan_panes(&s, Inspector, false);
        assert_eq!(
            slots.iter().map(|s| s.tab).collect::<Vec<_>>(),
            [Subagents, Chains, Inspector],
            "並びはレール順のまま"
        );
        assert_eq!(
            sizing(&slots, Inspector),
            Some(RrailPaneSizing::Fill {
                min_h: FOCUS_MIN_H_PX
            })
        );
        for t in [Subagents, Chains] {
            assert_eq!(
                sizing(&slots, t),
                Some(RrailPaneSizing::NaturalCapped {
                    max_h: UNFOCUSED_MAX_H_PX
                })
            );
        }
        assert_eq!(
            slots.iter().filter(|s| s.focused).count(),
            1,
            "Fill は常に 1 つ"
        );
    }

    #[test]
    fn folded_focus_hands_fill_to_first_expanded() {
        let s = stack_of(&[Code, Logs], &[Prs]);
        assert_eq!(fill_target(&s, Prs), Some(Code));
        let slots = plan_panes(&s, Prs, false);
        assert!(matches!(
            sizing(&slots, Code),
            Some(RrailPaneSizing::Fill { .. })
        ));
        assert!(matches!(
            sizing(&slots, Logs),
            Some(RrailPaneSizing::NaturalCapped { .. })
        ));
        // 全部畳まれていれば Fill は無い
        let all_line = stack_of(&[], &[Prs, Code]);
        assert_eq!(fill_target(&all_line, Prs), None);
        assert!(
            plan_panes(&all_line, Prs, false)
                .iter()
                .all(|s| s.body.is_none())
        );
    }

    #[test]
    fn solo_shows_only_the_focus_and_keeps_the_stack() {
        let s = stack_of(&[Prs, Inspector], &[Logs]);
        let slots = plan_panes(&s, Inspector, true);
        assert_eq!(
            slots,
            vec![PaneSlot {
                tab: Inspector,
                body: Some(RrailPaneSizing::Fill { min_h: 0. }),
                focused: true,
            }]
        );
        // Solo を外せば元の構成がそのまま戻る
        assert_eq!(plan_panes(&s, Inspector, false).len(), 3);
        // 展開中が無ければ Solo でも一覧のまま（空にしない）
        let all_line = stack_of(&[], &[Prs]);
        assert_eq!(plan_panes(&all_line, Prs, true).len(), 1);
        assert_eq!(plan_panes(&all_line, Prs, true)[0].body, None);
    }

    #[test]
    fn solo_survives_only_while_something_is_expanded() {
        // 展開中が残っていれば保つ（R-Peek を閉じても構成ごと保持）
        assert!(keep_solo(&stack_of(&[Prs], &[Logs]), Prs, true));
        // 全部畳んだ
        assert!(!keep_solo(&stack_of(&[], &[Prs, Logs]), Prs, true));
        // 最後の 1 つを外してスタックが空
        assert!(!keep_solo(&Stack::default(), Prs, true));
        // OFF は OFF のまま
        assert!(!keep_solo(&stack_of(&[Prs], &[]), Prs, false));
    }

    #[test]
    fn rail_click_removes_only_the_focused_expanded_tool() {
        let s = stack_of(&[Prs, Inspector], &[Logs]);
        // フォーカス中 + 展開中 → 外す
        assert_eq!(
            rail_click(true, &s, Inspector, Inspector),
            RailClick::Remove
        );
        // 非フォーカス → フォーカス移動
        assert_eq!(rail_click(true, &s, Inspector, Prs), RailClick::Focus);
        // 折りたたみ中（フォーカス中でも）→ 展開してフォーカス
        assert_eq!(rail_click(true, &s, Logs, Logs), RailClick::Focus);
        // スタックに無い → 足してフォーカス
        assert_eq!(rail_click(true, &s, Inspector, Code), RailClick::Focus);
        // 閉じている → 開いてフォーカス（外さない）
        assert_eq!(
            rail_click(false, &s, Inspector, Inspector),
            RailClick::Focus
        );
    }

    #[test]
    fn cycle_loops_in_rail_order_over_the_whole_stack() {
        let s = stack_of(&[Prs, Inspector], &[Chains]);
        assert_eq!(cycle_focus(&s, Prs, CycleDir::Next), Some(Chains));
        assert_eq!(cycle_focus(&s, Chains, CycleDir::Next), Some(Inspector));
        assert_eq!(cycle_focus(&s, Inspector, CycleDir::Next), Some(Prs));
        assert_eq!(cycle_focus(&s, Prs, CycleDir::Prev), Some(Inspector));
        // フォーカスがスタック外なら端から
        assert_eq!(cycle_focus(&s, Code, CycleDir::Next), Some(Prs));
        assert_eq!(cycle_focus(&s, Code, CycleDir::Prev), Some(Inspector));
        // 1 つだけなら自分に戻る、空なら None
        let one = stack_of(&[Logs], &[]);
        assert_eq!(cycle_focus(&one, Logs, CycleDir::Next), Some(Logs));
        assert_eq!(cycle_focus(&Stack::default(), Logs, CycleDir::Next), None);
    }

    #[test]
    fn remove_moves_focus_to_the_next_then_previous() {
        // Code を外した後の stack
        let s = stack_of(&[Prs, Logs], &[]);
        assert_eq!(focus_after_remove(&s, Code, Code), Some(Logs));
        // 末尾を外したら前へ
        let s2 = stack_of(&[Prs, Code], &[]);
        assert_eq!(focus_after_remove(&s2, Inspector, Inspector), Some(Code));
        // フォーカス以外を外してもフォーカスは動かない
        assert_eq!(focus_after_remove(&s2, Prs, Inspector), Some(Prs));
        // 空になったら閉じる
        assert_eq!(focus_after_remove(&Stack::default(), Prs, Prs), None);
    }

    #[test]
    fn remove_prefers_an_expanded_tool_over_a_folded_neighbor() {
        // Code（フォーカス・展開）を外した後: 次の Logs は畳み中、前の Prs が展開中
        let s = stack_of(&[Prs], &[Logs]);
        let next = focus_after_remove(&s, Code, Code);
        assert_eq!(next, Some(Prs), "見た目のフォーカス（fill_target）と揃える");
        assert_eq!(fill_target(&s, next.unwrap()), next);
        // 展開中が無ければ畳み中でも残す
        let s2 = stack_of(&[], &[Logs]);
        assert_eq!(focus_after_remove(&s2, Code, Code), Some(Logs));
    }

    #[test]
    fn folding_the_focus_hands_it_to_another_expanded_tool() {
        // Code を畳んだ後
        let s = stack_of(&[Prs, Logs], &[Code]);
        assert_eq!(focus_after_fold(&s, Code, Code), Logs);
        // 後ろに展開中が無ければ前へ
        let s2 = stack_of(&[Prs], &[Code, Logs]);
        assert_eq!(focus_after_fold(&s2, Logs, Logs), Prs);
        // 展開中が他に無ければフォーカスは留まる
        let s3 = stack_of(&[], &[Code]);
        assert_eq!(focus_after_fold(&s3, Code, Code), Code);
        // 非フォーカスを畳んでも動かない / 展開した側はフォーカスを得る
        assert_eq!(focus_after_fold(&s, Prs, Code), Prs);
        let s4 = stack_of(&[Prs, Code], &[]);
        assert_eq!(focus_after_fold(&s4, Prs, Code), Code);
    }
}
