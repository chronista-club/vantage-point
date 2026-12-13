//! Workspace の並列ペイン（calculation）: lane ごとの [`PaneLayout`] とライブな session 一覧の
//! 突き合わせ、タブ操作（solo / ⌘ で並列トグル）、session ごとの状態語（working / idle / you）、
//! スプリッタのドラッグ量の正規化。描画は `workspace.rs`、永続化は `SessionState::lane_pane_layouts`。
//!
//! pane id は `s<session key>`。数字だけでも `PaneStructure` の id としては通るが、保存値を読んだとき
//! session 由来の id かどうかを見分けられるよう接頭辞を付ける（`s` で始まらない id は捨てる）。

use creo_ui_gpui::{PaneLayout, PaneSplitter, PresenceState};

use crate::chat::model::ChatState;
use crate::daemon_wire::LaneSessionEntryWire;

/// session key → pane id。
#[must_use]
pub(crate) fn pane_id_for_session(session_key: u32) -> String {
    format!("s{session_key}")
}

/// pane id → session key（`s<数字>` 以外は `None`）。
#[must_use]
pub(crate) fn session_key_for_pane_id(pane_id: &str) -> Option<u32> {
    let digits = pane_id.strip_prefix('s')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// 表示中の pane を session key の並び（structure の順）で返す。
#[must_use]
pub(crate) fn visible_session_keys(layout: &PaneLayout) -> Vec<u32> {
    layout
        .visible_ids()
        .into_iter()
        .filter_map(session_key_for_pane_id)
        .collect()
}

/// 隠れた pane として末尾の列に足す（`PaneLayout` に「隠して足す」API は無いので、structure と attention を直接触る）。
fn append_hidden(layout: &mut PaneLayout, id: String) {
    if layout.structure.append_column(id.clone()) {
        layout.attention.insert(id, 0.0);
    }
}

/// 保存済み layout（無ければ `None`）を、ライブな session 一覧と daemon の focused に合わせる。
///
/// - 消えた session は `remove_pane`（最後の表示が消えたら残りの先頭が表示に繰り上がる）
/// - 新しい session は隠れた pane として足す。ただし新しい session が focused なら（`+` で作った直後）solo。
///   `never_shown`（隠れて足されてから一度も表示していない session）が focused になったときも solo
///   （Console の `+` は slot 作成と focus が別イベントで届くので、間の描画で「新規」ではなくなる）
/// - focused が隠れていたら `admit` で表示セットに加える（並列表示を壊さない側に倒す。
///   古い snapshot で focused が一瞬戻っても、ユーザーの分割が消えない）
/// - `pane_id` で解けない id（手で壊れた保存値など）は捨てる
#[must_use]
pub(crate) fn reconcile_lane_pane_layout(
    prev: Option<&PaneLayout>,
    live_keys: &[u32],
    focused: u32,
    never_shown: &std::collections::HashSet<u32>,
) -> PaneLayout {
    let focused_live = live_keys.contains(&focused);
    let Some(prev) = prev.filter(|p| !p.structure.columns.is_empty()) else {
        // 初回: focused（無ければ先頭）だけを出し、残りは隠して並べる
        let Some(&first) = live_keys
            .iter()
            .find(|k| **k == focused)
            .or_else(|| live_keys.first())
        else {
            return PaneLayout::default();
        };
        let mut layout = PaneLayout::from_single(pane_id_for_session(first));
        for &key in live_keys.iter().filter(|k| **k != first) {
            append_hidden(&mut layout, pane_id_for_session(key));
        }
        return layout;
    };

    let mut layout = prev.clone();
    // structure に無い attention や、解けない / 消えた id を落とす
    let stale: Vec<String> = layout
        .structure
        .member_ids()
        .into_iter()
        .filter(|id| session_key_for_pane_id(id).is_none_or(|k| !live_keys.contains(&k)))
        .map(str::to_owned)
        .collect();
    for id in stale {
        layout.remove_pane(&id);
    }
    let members: Vec<String> = layout
        .structure
        .member_ids()
        .into_iter()
        .map(str::to_owned)
        .collect();
    layout.attention.retain(|id, _| members.contains(id));

    let mut focused_is_new = false;
    for &key in live_keys {
        let id = pane_id_for_session(key);
        if layout.structure.contains(&id) {
            continue;
        }
        if key == focused {
            focused_is_new = true;
        }
        append_hidden(&mut layout, id);
    }

    if focused_live {
        let focused_id = pane_id_for_session(focused);
        if focused_is_new || never_shown.contains(&focused) {
            layout.solo(focused_id);
        } else if !layout.is_visible(&focused_id) {
            layout.admit(focused_id);
        }
    }
    if layout.visible_count() == 0
        && let Some(first) = layout
            .structure
            .member_ids()
            .first()
            .map(|s| (*s).to_owned())
    {
        layout.solo(first);
    }
    layout
}

/// タブ操作で daemon に focus を要求した直後の保留。
/// 要求前に作られた古い snapshot が focused を一瞬戻しても、`reconcile_lane_pane_layout` が
/// 隠したペインを `admit` して勝手に分割に戻さないよう、[`PENDING_FOCUS_TIMEOUT`] の間は要求した
/// session を focus とみなす。手元の `reg.focused` は要求と同時に楽観更新されるので、
/// 「報告値が要求と一致した」ことは daemon の確認にならない — 期限まで保持する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PendingFocus {
    pub(crate) session: u32,
    pub(crate) since: std::time::Instant,
}

/// 保留を保持する時間。古い snapshot が届く窓（要求の往復）より十分長く、
/// その間に外から focus が変わっても、期限後には daemon の値に戻る。
pub(crate) const PENDING_FOCUS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// layout の突き合わせとタブの focused 表示に使う focus と、保留を残すかどうか。
#[must_use]
pub(crate) fn effective_focus(
    pending: Option<PendingFocus>,
    reported: u32,
    now: std::time::Instant,
) -> (u32, bool) {
    match pending {
        Some(p) if now.saturating_duration_since(p.since) <= PENDING_FOCUS_TIMEOUT => {
            (p.session, true)
        }
        _ => (reported, false),
    }
}

/// タブを押したときに layout をどう変えるか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TabClick {
    /// 通常クリック: そのタブだけを出して focus する。
    Solo,
    /// ⌘+クリック / 分割トグル: 表示セットに出し入れする（最後の 1 つは消えない）。
    ToggleSplit,
}

/// `modifiers.platform`（macOS の ⌘）で並列トグル、それ以外は solo。
#[must_use]
pub(crate) const fn tab_click_kind(platform_modifier: bool) -> TabClick {
    if platform_modifier {
        TabClick::ToggleSplit
    } else {
        TabClick::Solo
    }
}

/// タブ操作を layout に当て、focus を動かすべき session key を返す（動かさないなら `None`）。
///
/// - Solo: 押した session を focus
/// - ToggleSplit で focused を隠した: 残った表示の先頭へ focus を移す（focus は常に表示中の pane にいる）
/// - ToggleSplit で出した / focused 以外を隠した: focus はそのまま
pub(crate) fn apply_tab_click(
    layout: &mut PaneLayout,
    kind: TabClick,
    session_key: u32,
    focused: u32,
) -> Option<u32> {
    let id = pane_id_for_session(session_key);
    match kind {
        TabClick::Solo => {
            layout.solo(id);
            (session_key != focused).then_some(session_key)
        }
        TabClick::ToggleSplit => {
            let now_visible = layout.toggle_visible(id);
            if !now_visible && session_key == focused {
                visible_session_keys(layout).first().copied()
            } else {
                None
            }
        }
    }
}

/// session（pane）の状態語。lane の状態語（`lane_status_label`）と同じ語彙に揃える。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionAttention {
    /// いま動いている（turn 実行中・送信中・progress が working）
    Working,
    /// 止まって待っている
    Idle,
    /// 人の手が要る（質問・権限確認に未回答、progress が requesting、通知の awaiting）
    You,
}

impl SessionAttention {
    #[must_use]
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Idle => "idle",
            Self::You => "you",
        }
    }

    /// PresenceDot の色（`lane_presence` と同じ対応: requesting=Grace / working=Reconnecting / 待機=Online）。
    #[must_use]
    pub(crate) const fn presence(self) -> PresenceState {
        match self {
            Self::Working => PresenceState::Reconnecting,
            Self::Idle => PresenceState::Online,
            Self::You => PresenceState::Grace,
        }
    }
}

/// session ごとの状態語を導出する（calculation）。
///
/// 判定の材料は daemon の `progress.phase`（Console / shell も含む全 session で共通）と、
/// Chat 表示中（`mode == "gui"`）の session だけは GUI の会話状態（未回答の質問・権限、
/// 応答中、送信中）。`lane_awaiting` は lane 単位の通知フラグで、呼び出し側が root session にだけ渡す。
///
/// 優先順: you → working → idle。
#[must_use]
pub(crate) fn resolve_session_attention(
    entry: &LaneSessionEntryWire,
    chat: Option<&ChatState>,
    lane_awaiting: bool,
) -> SessionAttention {
    let phase = entry.progress.as_ref().map(|p| p.phase.as_str());
    let gui_chat = chat.filter(|_| entry.mode == "gui");
    if lane_awaiting
        || phase == Some("requesting")
        || gui_chat.is_some_and(ChatState::has_unanswered_prompt)
    {
        return SessionAttention::You;
    }
    if phase == Some("working")
        || gui_chat.is_some_and(|c| {
            c.is_streaming
                || c.submission
                    .as_ref()
                    .is_some_and(|s| s.status != crate::chat::model::SubmissionStatus::Failed)
        })
    {
        return SessionAttention::Working;
    }
    SessionAttention::Idle
}

/// 表示面の名前（wire の `"tui"` / `"gui"` は変えず、UI では Console / Chat と呼ぶ）。
#[must_use]
pub(crate) fn session_mode_label(mode: &str) -> &'static str {
    if mode == "gui" { "Chat" } else { "Console" }
}

/// タブの本文 `#1 agy · Chat · working`（状態ドットと Engine アイコンは描画側が前に置く）。
#[must_use]
pub(crate) fn session_tab_text(
    entry: &LaneSessionEntryWire,
    attention: SessionAttention,
) -> String {
    format!(
        "#{} {} · {} · {}",
        entry.key,
        entry.agent,
        session_mode_label(&entry.mode),
        attention.label()
    )
}

/// スプリッタが動かす軸。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SplitAxis {
    Horizontal,
    Vertical,
}

#[must_use]
pub(crate) const fn splitter_axis(splitter: &PaneSplitter) -> SplitAxis {
    match splitter {
        PaneSplitter::Column { .. } => SplitAxis::Horizontal,
        PaneSplitter::Row { .. } => SplitAxis::Vertical,
    }
}

/// px の移動量を、コンテナの実寸（幅 / 高さ）に対する割合へ。実寸が測れていない（0 以下・非有限）なら `None`。
#[must_use]
pub(crate) fn splitter_delta_fraction(delta_px: f32, extent_px: f32) -> Option<f32> {
    if !delta_px.is_finite() || !extent_px.is_finite() || extent_px <= 0.0 {
        return None;
    }
    Some(delta_px / extent_px)
}

/// 最小幅 / 最小高さ（px）を割合へ。`PaneLayout::adjust_*` が下限 0.05・上限ペアの半分に丸める。
#[must_use]
pub(crate) fn splitter_min_fraction(min_px: f32, extent_px: f32) -> f32 {
    if !min_px.is_finite() || !extent_px.is_finite() || extent_px <= 0.0 {
        return 0.0;
    }
    (min_px / extent_px).max(0.0)
}

/// 1 回分のドラッグ量を layout に当てる。`true` なら layout が変わった。
pub(crate) fn apply_splitter_drag(
    layout: &mut PaneLayout,
    splitter: &PaneSplitter,
    delta_px: f32,
    extent_px: f32,
    min_px: f32,
) -> bool {
    let Some(delta) = splitter_delta_fraction(delta_px, extent_px) else {
        return false;
    };
    if delta == 0.0 {
        return false;
    }
    let min_fraction = splitter_min_fraction(min_px, extent_px);
    match splitter {
        PaneSplitter::Column {
            left_col,
            right_col,
        } => layout.adjust_column_pair(*left_col, *right_col, delta, min_fraction),
        PaneSplitter::Row {
            col_index,
            top_pane,
            bottom_pane,
        } => layout.adjust_row_pair(*col_index, top_pane, bottom_pane, delta, min_fraction),
    }
}

/// スプリッタのドラッグ中の状態（UI only、永続化しない）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PaneDragState {
    pub(crate) lane: String,
    pub(crate) splitter: PaneSplitter,
    /// 直前のマウス位置（軸方向の座標、px）
    pub(crate) last_px: f32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::model::{Submission, SubmissionStatus};
    use std::collections::HashSet;

    fn entry(key: u32, agent: &str, mode: &str, phase: Option<&str>) -> LaneSessionEntryWire {
        let mut v = serde_json::json!({
            "key": key,
            "agent": agent,
            "mode": mode,
            "chat_capable": agent != "shell",
        });
        if let Some(p) = phase {
            v["progress"] = serde_json::json!({ "phase": p, "now": null });
        }
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn pane_id_round_trips_and_rejects_foreign_ids() {
        assert_eq!(pane_id_for_session(3), "s3");
        assert_eq!(session_key_for_pane_id("s3"), Some(3));
        assert_eq!(session_key_for_pane_id("s12"), Some(12));
        for bad in ["", "s", "3", "x3", "s-1", "s3a", "s 3"] {
            assert_eq!(session_key_for_pane_id(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn reconcile_first_time_shows_focused_and_hides_the_rest() {
        let layout = reconcile_lane_pane_layout(None, &[1, 2, 3], 2, &HashSet::new());
        assert_eq!(visible_session_keys(&layout), vec![2]);
        assert!(layout.structure.contains("s1"));
        assert!(layout.structure.contains("s3"));

        // focused が一覧に無い（古い値）なら先頭を出す
        let layout = reconcile_lane_pane_layout(None, &[4, 5], 9, &HashSet::new());
        assert_eq!(visible_session_keys(&layout), vec![4]);

        assert_eq!(
            reconcile_lane_pane_layout(None, &[], 1, &HashSet::new()),
            PaneLayout::default()
        );
    }

    #[test]
    fn reconcile_drops_removed_sessions_and_keeps_split() {
        let prev = PaneLayout::from_notation_equal("s1 | s2 | s3").unwrap();
        let layout = reconcile_lane_pane_layout(Some(&prev), &[1, 3], 1, &HashSet::new());
        assert_eq!(visible_session_keys(&layout), vec![1, 3]);
        assert!(!layout.structure.contains("s2"));
        assert!(!layout.attention.contains_key("s2"));
    }

    #[test]
    fn reconcile_promotes_a_remaining_pane_when_all_visible_ones_vanish() {
        let mut prev = PaneLayout::from_notation_equal("s1 | s2").unwrap();
        prev.solo("s2");
        let layout = reconcile_lane_pane_layout(Some(&prev), &[1], 1, &HashSet::new());
        assert_eq!(visible_session_keys(&layout), vec![1]);
    }

    #[test]
    fn reconcile_adds_new_sessions_hidden_but_solos_a_new_focused_one() {
        let prev = PaneLayout::from_notation_equal("s1 | s2").unwrap();
        // 新しい session 3 は focused ではない → 隠れて足される、分割は保つ
        let layout = reconcile_lane_pane_layout(Some(&prev), &[1, 2, 3], 1, &HashSet::new());
        assert_eq!(visible_session_keys(&layout), vec![1, 2]);
        assert!(layout.structure.contains("s3"));
        assert!(!layout.is_visible("s3"));

        // `+` で作った直後（新しい session が focused）→ それだけを出す
        let layout = reconcile_lane_pane_layout(Some(&prev), &[1, 2, 3], 3, &HashSet::new());
        assert_eq!(visible_session_keys(&layout), vec![3]);
        assert!(layout.structure.contains("s1"));
    }

    #[test]
    fn reconcile_admits_a_hidden_focused_session_without_breaking_split() {
        let mut prev = PaneLayout::from_notation_equal("s1 | s2 | s3").unwrap();
        prev.attention.insert("s3".into(), 0.0);
        let layout = reconcile_lane_pane_layout(Some(&prev), &[1, 2, 3], 3, &HashSet::new());
        assert_eq!(visible_session_keys(&layout), vec![1, 2, 3]);
    }

    #[test]
    fn reconcile_discards_unparseable_saved_ids() {
        let prev = PaneLayout::from_notation_equal("s1 | junk").unwrap();
        let layout = reconcile_lane_pane_layout(Some(&prev), &[1], 1, &HashSet::new());
        assert!(!layout.structure.contains("junk"));
        assert!(!layout.attention.contains_key("junk"));
        assert_eq!(visible_session_keys(&layout), vec![1]);
    }

    #[test]
    fn reconcile_is_stable_when_nothing_changed() {
        let prev = reconcile_lane_pane_layout(None, &[1, 2], 1, &HashSet::new());
        let again = reconcile_lane_pane_layout(Some(&prev), &[1, 2], 1, &HashSet::new());
        assert_eq!(prev, again);
    }

    #[test]
    fn tab_click_kind_follows_platform_modifier() {
        assert_eq!(tab_click_kind(false), TabClick::Solo);
        assert_eq!(tab_click_kind(true), TabClick::ToggleSplit);
    }

    #[test]
    fn solo_click_shows_only_that_tab_and_moves_focus() {
        let mut layout = PaneLayout::from_notation_equal("s1 | s2").unwrap();
        assert_eq!(apply_tab_click(&mut layout, TabClick::Solo, 2, 1), Some(2));
        assert_eq!(visible_session_keys(&layout), vec![2]);
        // すでに focused なら focus は動かさない
        assert_eq!(apply_tab_click(&mut layout, TabClick::Solo, 2, 2), None);
    }

    #[test]
    fn toggle_split_adds_and_removes_and_never_hides_the_last_pane() {
        let mut layout = reconcile_lane_pane_layout(None, &[1, 2, 3], 1, &HashSet::new());
        assert_eq!(
            apply_tab_click(&mut layout, TabClick::ToggleSplit, 2, 1),
            None
        );
        assert_eq!(visible_session_keys(&layout), vec![1, 2]);

        // 最後の 1 つは消えない
        let mut single = reconcile_lane_pane_layout(None, &[1, 2], 1, &HashSet::new());
        assert_eq!(
            apply_tab_click(&mut single, TabClick::ToggleSplit, 1, 1),
            None
        );
        assert_eq!(visible_session_keys(&single), vec![1]);
    }

    #[test]
    fn toggle_split_hiding_the_focused_pane_moves_focus_to_a_visible_one() {
        let mut layout = PaneLayout::from_notation_equal("s1 | s2 | s3").unwrap();
        assert_eq!(
            apply_tab_click(&mut layout, TabClick::ToggleSplit, 1, 1),
            Some(2)
        );
        assert_eq!(visible_session_keys(&layout), vec![2, 3]);
        // focused 以外を隠しても focus は動かない
        assert_eq!(
            apply_tab_click(&mut layout, TabClick::ToggleSplit, 3, 2),
            None
        );
        assert_eq!(visible_session_keys(&layout), vec![2]);
    }

    #[test]
    fn session_attention_uses_progress_phase_for_console_and_shell() {
        let shell_working = entry(3, "shell", "tui", Some("working"));
        let console_requesting = entry(2, "claude", "tui", Some("requesting"));
        let console_waiting = entry(2, "claude", "tui", Some("waiting"));
        let no_progress = entry(4, "shell", "tui", None);
        assert_eq!(
            resolve_session_attention(&shell_working, None, false),
            SessionAttention::Working
        );
        assert_eq!(
            resolve_session_attention(&console_requesting, None, false),
            SessionAttention::You
        );
        assert_eq!(
            resolve_session_attention(&console_waiting, None, false),
            SessionAttention::Idle
        );
        assert_eq!(
            resolve_session_attention(&no_progress, None, false),
            SessionAttention::Idle
        );
        // lane の awaiting 通知は you を最優先
        assert_eq!(
            resolve_session_attention(&shell_working, None, true),
            SessionAttention::You
        );
    }

    #[test]
    fn session_attention_reads_gui_chat_state_only_in_chat_mode() {
        let chat_entry = entry(1, "agy", "gui", None);
        let console_entry = entry(1, "agy", "tui", None);

        let mut streaming = ChatState::default();
        streaming.is_streaming = true;
        assert_eq!(
            resolve_session_attention(&chat_entry, Some(&streaming), false),
            SessionAttention::Working
        );
        // Console 表示中は古い ChatState を見ない
        assert_eq!(
            resolve_session_attention(&console_entry, Some(&streaming), false),
            SessionAttention::Idle
        );

        let submission = |status| Submission {
            id: "req-1".into(),
            text: "hi".into(),
            images: Vec::new(),
            status,
            error: None,
        };
        let mut sending = ChatState::default();
        sending.submission = Some(submission(SubmissionStatus::Sending));
        assert_eq!(
            resolve_session_attention(&chat_entry, Some(&sending), false),
            SessionAttention::Working
        );
        let mut failed = ChatState::default();
        failed.submission = Some(submission(SubmissionStatus::Failed));
        assert_eq!(
            resolve_session_attention(&chat_entry, Some(&failed), false),
            SessionAttention::Idle
        );
    }

    #[test]
    fn session_attention_labels_and_presence_follow_lane_vocabulary() {
        assert_eq!(SessionAttention::Working.label(), "working");
        assert_eq!(SessionAttention::Idle.label(), "idle");
        assert_eq!(SessionAttention::You.label(), "you");
        assert_eq!(SessionAttention::You.presence(), PresenceState::Grace);
        assert_eq!(
            SessionAttention::Working.presence(),
            PresenceState::Reconnecting
        );
        assert_eq!(SessionAttention::Idle.presence(), PresenceState::Online);
    }

    #[test]
    fn session_tab_text_uses_console_for_tui_mode() {
        let agy_chat = entry(1, "agy", "gui", None);
        let claude_console = entry(2, "claude", "tui", None);
        assert_eq!(
            session_tab_text(&agy_chat, SessionAttention::Working),
            "#1 agy · Chat · working"
        );
        assert_eq!(
            session_tab_text(&claude_console, SessionAttention::You),
            "#2 claude · Console · you"
        );
        assert_eq!(session_mode_label("tui"), "Console");
        assert_eq!(session_mode_label("gui"), "Chat");
    }

    #[test]
    fn splitter_drag_normalizes_by_measured_extent() {
        assert_eq!(splitter_delta_fraction(100.0, 1000.0), Some(0.1));
        assert_eq!(splitter_delta_fraction(10.0, 0.0), None);
        assert_eq!(splitter_delta_fraction(f32::NAN, 100.0), None);
        assert!((splitter_min_fraction(240.0, 1200.0) - 0.2).abs() < 1e-6);
        assert_eq!(splitter_min_fraction(240.0, 0.0), 0.0);

        let mut layout = PaneLayout::from_notation_equal("s1 | s2").unwrap();
        let col = PaneSplitter::Column {
            left_col: 0,
            right_col: 1,
        };
        assert_eq!(splitter_axis(&col), SplitAxis::Horizontal);
        assert!(apply_splitter_drag(&mut layout, &col, 100.0, 1000.0, 240.0));
        let cols = layout.resolve_columns();
        assert!((cols[0].width_fraction - 0.6).abs() < 1e-4);
        // 実寸が測れていなければ何もしない
        assert!(!apply_splitter_drag(&mut layout, &col, 100.0, 0.0, 240.0));
        assert!(!apply_splitter_drag(&mut layout, &col, 0.0, 1000.0, 240.0));

        let mut stacked = PaneLayout::from_notation_equal("s1/s2").unwrap();
        let row = PaneSplitter::Row {
            col_index: 0,
            top_pane: "s1".into(),
            bottom_pane: "s2".into(),
        };
        assert_eq!(splitter_axis(&row), SplitAxis::Vertical);
        assert!(apply_splitter_drag(&mut stacked, &row, -50.0, 500.0, 140.0));
        let rows = &stacked.resolve_columns()[0].panes;
        assert!((rows[0].height_fraction - 0.4).abs() < 1e-4);
    }

    #[test]
    fn pending_focus_wins_over_stale_snapshots_until_it_expires() {
        let t0 = std::time::Instant::now();
        let pending = Some(PendingFocus {
            session: 2,
            since: t0,
        });
        // 古い snapshot（focused=1）が来ても、要求中の 2 を使い、保留は残す
        assert_eq!(
            effective_focus(pending, 1, t0 + std::time::Duration::from_millis(100)),
            (2, true)
        );
        // 楽観更新で報告値が要求と一致しても、それは daemon の確認ではないので保留は残す
        assert_eq!(
            effective_focus(pending, 2, t0 + std::time::Duration::from_millis(100)),
            (2, true)
        );
        // 返事が来ないまま期限を過ぎたら daemon の値に戻す
        assert_eq!(
            effective_focus(
                pending,
                1,
                t0 + PENDING_FOCUS_TIMEOUT + std::time::Duration::from_millis(1)
            ),
            (1, false)
        );
        assert_eq!(effective_focus(None, 3, t0), (3, false));
    }

    #[test]
    fn solo_then_stale_focused_snapshot_stays_solo() {
        let t0 = std::time::Instant::now();
        let mut layout = PaneLayout::from_notation_equal("s1 | s2").unwrap();
        let next = apply_tab_click(&mut layout, TabClick::Solo, 2, 1);
        assert_eq!(next, Some(2));
        let pending = Some(PendingFocus {
            session: 2,
            since: t0,
        });
        // 古い snapshot: daemon はまだ focused=1 と言っている
        let (focus, _) = effective_focus(pending, 1, t0);
        let layout = reconcile_lane_pane_layout(Some(&layout), &[1, 2], focus, &HashSet::new());
        assert_eq!(visible_session_keys(&layout), vec![2]);
    }

    #[test]
    fn click_then_optimistic_render_then_stale_snapshot_stays_solo() {
        // 実際の順序: クリック → 楽観更新（reported=2）で描画 → 古い snapshot（reported=1）で描画
        let t0 = std::time::Instant::now();
        let mut layout = PaneLayout::from_notation_equal("s1 | s2").unwrap();
        assert_eq!(apply_tab_click(&mut layout, TabClick::Solo, 2, 1), Some(2));
        let mut pending = Some(PendingFocus {
            session: 2,
            since: t0,
        });

        let (focus, keep) = effective_focus(pending, 2, t0 + std::time::Duration::from_millis(16));
        if !keep {
            pending = None;
        }
        let layout = reconcile_lane_pane_layout(Some(&layout), &[1, 2], focus, &HashSet::new());
        assert_eq!(visible_session_keys(&layout), vec![2]);

        let (focus, _) = effective_focus(pending, 1, t0 + std::time::Duration::from_millis(40));
        let layout = reconcile_lane_pane_layout(Some(&layout), &[1, 2], focus, &HashSet::new());
        assert_eq!(visible_session_keys(&layout), vec![2]);
    }

    #[test]
    fn a_never_shown_session_that_becomes_focused_is_soloed() {
        // `+` で作った Console: slot 作成（focus 無し）で隠れて足され、応答後の別イベントで focused になる
        let prev = PaneLayout::from_notation_equal("s1 | s2").unwrap();
        let mut never_shown = HashSet::new();
        let added = reconcile_lane_pane_layout(Some(&prev), &[1, 2, 3], 1, &never_shown);
        assert_eq!(visible_session_keys(&added), vec![1, 2]);
        never_shown.insert(3);
        let focused = reconcile_lane_pane_layout(Some(&added), &[1, 2, 3], 3, &never_shown);
        assert_eq!(visible_session_keys(&focused), vec![3]);

        // 一度は表示したことのある session が focused に戻るだけなら、分割は壊さない（admit）
        let mut hidden_before = PaneLayout::from_notation_equal("s1 | s2 | s3").unwrap();
        hidden_before.attention.insert("s3".into(), 0.0);
        let admitted =
            reconcile_lane_pane_layout(Some(&hidden_before), &[1, 2, 3], 3, &HashSet::new());
        assert_eq!(visible_session_keys(&admitted), vec![1, 2, 3]);
    }
}
