//! Workspace の並列ペイン（calculation）: lane ごとの [`PaneLayout`] とライブな session 一覧の
//! 突き合わせ、タブ操作（solo / ⌘ で並列トグル）、session ごとの状態語（working / idle / you）、
//! スプリッタのドラッグ量の正規化。描画は `workspace.rs`、永続化は `SessionState::lane_pane_layouts`。
//!
//! pane id は `s<session key>`。数字だけでも `PaneStructure` の id としては通るが、保存値を読んだとき
//! session 由来の id かどうかを見分けられるよう接頭辞を付ける（`s` で始まらない id は捨てる）。

use creo_ui_gpui::{CreoIconName, PaneLayout, PaneSplitter, PresenceState};

use crate::chat::model::{ChatState, ConversationStatusKind, SubmissionStatus, format_one_liner};
use crate::chat::view::PillTone;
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

/// 保存済み layout（無ければ `None`）を、ライブな session 一覧に合わせる。
///
/// 表示セット（solo / 分割）はクライアントが正本を持つ UI 状態で、daemon は分割を知らない。
/// だから daemon の `focused` は **初回（保存済み layout が無い）だけ** 使い、それ以降は見ない
/// （古い snapshot や外部 CLI で focused が変わっても、表示セットは変わらない）。
///
/// - 初回: focused（一覧に無ければ先頭）だけを出し、残りは隠して並べる。`pending_new` は 0 にする
/// - 消えた session は `remove_pane`（最後の表示が消えたら残りの先頭が表示に繰り上がる）
/// - 新しい session: `pending_new`（この lane で `+` から作って、まだ届いていない数）が残っていれば
///   1 つ消費して solo し、その session を返す（呼び出し側が UI の focus を移す）。
///   残っていなければ（外部 CLI など）隠れた pane として足し、今の表示を奪わない
/// - `s<数字>` で解けない id（手で壊れた保存値など）は捨てる
pub(crate) fn reconcile_lane_pane_layout(
    prev: Option<&PaneLayout>,
    live_keys: &[u32],
    focused: u32,
    pending_new: &mut usize,
) -> (PaneLayout, Option<u32>) {
    let Some(prev) = prev.filter(|p| !p.structure.columns.is_empty()) else {
        // 初回は daemon の focused を出す。一覧が届く前に `+` を押していても、作った session は
        // この初回の一覧に含まれていて区別できないので、作成要求の数はここで使い切る
        // （残すと、後で外から増えた session を誤って solo にする）
        *pending_new = 0;
        let Some(&first) = live_keys
            .iter()
            .find(|k| **k == focused)
            .or_else(|| live_keys.first())
        else {
            return (PaneLayout::default(), None);
        };
        let mut layout = PaneLayout::from_single(pane_id_for_session(first));
        for &key in live_keys.iter().filter(|k| **k != first) {
            append_hidden(&mut layout, pane_id_for_session(key));
        }
        return (layout, None);
    };

    let mut layout = prev.clone();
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

    let mut soloed = None;
    for &key in live_keys {
        let id = pane_id_for_session(key);
        if layout.structure.contains(&id) {
            continue;
        }
        append_hidden(&mut layout, id.clone());
        if *pending_new > 0 {
            *pending_new -= 1;
            layout.solo(id);
            soloed = Some(key);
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
    (layout, soloed)
}

/// 表示中の pane のうち、UI の focus をどこに置くか（クライアントが正本）。
///
/// - 設定済み（`stored`）で表示中ならそれ。daemon の値（古い snapshot を含む）では上書きしない
/// - 未設定なら、daemon の focused が表示中ならそれ
/// - どちらでもなければ表示の先頭。表示が空なら daemon の値
#[must_use]
pub(crate) fn resolve_ui_focus(stored: Option<u32>, reported: u32, visible: &[u32]) -> u32 {
    match stored {
        Some(k) if visible.contains(&k) => k,
        None if visible.contains(&reported) => reported,
        _ => visible.first().copied().unwrap_or(reported),
    }
}

/// タブを押したときに layout をどう変えるか。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TabClick {
    /// 通常クリック: 隠れているタブならそれだけを出して focus。分割に出ているタブなら focus だけ移す。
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
/// - Solo: 押した session を focus（隠れていたら solo、分割に出ていたら表示セットはそのまま）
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
            // 分割に出ているタブは、分割を保ったまま focus だけ移す（mako 裁定 2026-12-13）
            let in_split = layout.is_visible(&id) && layout.visible_count() > 1;
            if !in_split {
                layout.solo(id);
            }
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
    Active(super::activity::Activity),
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
            Self::Active(a) => a.label(),
            Self::Idle => "idle",
            Self::You => "you",
        }
    }

    /// PresenceDot の色（`lane_presence` と同じ対応: requesting=Grace / working=Reconnecting / 待機=Online）。
    #[must_use]
    pub(crate) const fn presence(self) -> PresenceState {
        match self {
            Self::Working | Self::Active(_) => PresenceState::Reconnecting,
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
        let reported = entry
            .progress
            .as_ref()
            .filter(|p| p.phase == "working")
            .and_then(|p| p.now.as_deref())
            .and_then(super::activity::Activity::reported);
        return gui_chat
            .and_then(super::activity::current)
            .or(reported)
            .map_or(SessionAttention::Working, SessionAttention::Active);
    }
    SessionAttention::Idle
}

/// 表示面の名前（wire の `"tui"` / `"gui"` は変えず、UI では Console / Chat と呼ぶ）。
#[must_use]
pub(crate) fn session_mode_label(mode: &str) -> &'static str {
    if mode == "gui" { "Chat" } else { "Console" }
}

/// 左から表示するモードと選択状態。切り替えられない場合は現在の面だけ示す。
pub(crate) fn session_mode_icons(entry: &LaneSessionEntryWire) -> &'static [(&'static str, bool)] {
    if entry.agent == "bokka" {
        return &[("gui", true)];
    }
    match (entry.chat_capable, entry.mode.as_str()) {
        (true, "gui") => &[("gui", true), ("tui", false)],
        (true, "tui") => &[("gui", false), ("tui", true)],
        (_, "gui") => &[("gui", true)],
        _ => &[("tui", true)],
    }
}

/// タブ本体に出す識別ラベル（Lane 番号と agent 名のみ。状態語や `@` 以降の ID は載せない）。
#[must_use]
pub(crate) fn session_tab_identity_text(entry: &LaneSessionEntryWire) -> String {
    format!("#{} {}", entry.key, entry.agent)
}

/// 一段下の Status 行右端に出す個体アドレス（`<agent>@<3文字>`）。
/// `entry.id` が有効な `ses_...` かつ `entry.agent` が空でないときのみ返す。
#[must_use]
pub(crate) fn session_short_address(entry: &LaneSessionEntryWire) -> Option<String> {
    let agent = entry.agent.trim();
    if agent.is_empty() {
        return None;
    }
    let short3 = vp_paths::session_entid_short_code(entry.id.as_deref()?)?;
    Some(format!("{agent}@{short3}"))
}

/// 分割ペインの見出しに出すラベル（状態語は直下の Status 行に出るため重複させない）。
#[must_use]
pub(crate) fn session_pane_header_text(entry: &LaneSessionEntryWire) -> String {
    format!(
        "#{} {} · {}",
        entry.key,
        entry.agent,
        session_mode_label(&entry.mode)
    )
}

/// タブのスクリーンリーダー読み上げ（`aria_label`）用テキスト。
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

/// 一段下の Status 行（Chat / Console 共通）左端に出す英語共通活動語彙ピルの計算結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionStatusPillSpec {
    pub(crate) word: &'static str,
    pub(crate) detail: Option<String>,
    pub(crate) icon: CreoIconName,
    pub(crate) tone: PillTone,
    pub(crate) active: bool,
}

impl SessionStatusPillSpec {
    #[must_use]
    pub(crate) fn format_text(&self, max_chars: usize) -> String {
        match self.detail.as_deref() {
            Some(detail) => {
                let clamped = format_one_liner(detail, max_chars);
                if clamped.is_empty() {
                    self.word.to_string()
                } else {
                    format!("{} · {clamped}", self.word)
                }
            }
            None => self.word.to_string(),
        }
    }
}

/// Chat / Console 共通で一段下の Status 行に出す英語共通活動語彙ピルを導出する（calculation）。
///
/// 優先順: `you` → 稼働中の活動語（`thinking` / `implementing` / … / `working`） → `error` → `idle`。
#[must_use]
pub(crate) fn resolve_session_status_pill(
    entry: Option<&LaneSessionEntryWire>,
    chat: Option<&ChatState>,
    lane_awaiting: bool,
    is_attached: bool,
) -> SessionStatusPillSpec {
    use super::activity::Activity;

    let is_console = entry.is_some_and(|e| e.mode == "tui");
    let gui_chat = (!is_console).then_some(chat).flatten();
    let progress = entry.and_then(|e| e.progress.as_ref());
    let phase = progress.map(|p| p.phase.as_str());
    let derived = gui_chat.map(ChatState::derive_status);

    if lane_awaiting
        || phase == Some("requesting")
        || gui_chat.is_some_and(ChatState::has_unanswered_prompt)
        || derived
            .as_ref()
            .is_some_and(|s| s.kind == ConversationStatusKind::Awaiting)
    {
        let detail = derived
            .filter(|s| s.kind == ConversationStatusKind::Awaiting)
            .and_then(|s| s.detail);
        return SessionStatusPillSpec {
            word: "you",
            detail,
            icon: CreoIconName::Info,
            tone: PillTone::Warning,
            active: false,
        };
    }

    let is_working = phase == Some("working")
        || gui_chat.is_some_and(|c| {
            c.is_streaming
                || c.submission
                    .as_ref()
                    .is_some_and(|s| s.status != SubmissionStatus::Failed)
        });
    if is_working {
        let reported = progress
            .filter(|p| p.phase == "working")
            .and_then(|p| p.now.as_deref())
            .and_then(Activity::reported);
        let (gui_activity, active_tool) = gui_chat
            .map(super::activity::current_with_tool)
            .unwrap_or((None, None));
        let activity = gui_activity.or(reported);
        let word = activity.map_or("working", Activity::label);
        let detail = if matches!(activity, Some(Activity::Thinking)) {
            None
        } else {
            active_tool.map(str::to_string)
        };
        let icon = match activity {
            Some(
                Activity::Exploring
                | Activity::Implementing
                | Activity::Testing
                | Activity::Checking
                | Activity::Reviewing,
            ) => CreoIconName::Wrench,
            Some(Activity::Thinking | Activity::Waiting) => CreoIconName::Sparkles,
            None if detail.is_some() => CreoIconName::Wrench,
            None => CreoIconName::Sparkles,
        };
        return SessionStatusPillSpec {
            word,
            detail,
            icon,
            tone: PillTone::Neutral,
            active: true,
        };
    }

    if progress.is_some_and(|p| p.error || p.phase == "error")
        || derived
            .as_ref()
            .is_some_and(|s| s.kind == ConversationStatusKind::Error)
    {
        return SessionStatusPillSpec {
            word: "error",
            detail: None,
            icon: CreoIconName::Warning,
            tone: PillTone::Error,
            active: false,
        };
    }

    let icon = if is_console {
        CreoIconName::Terminal
    } else if is_attached {
        CreoIconName::Chat
    } else {
        CreoIconName::Robot
    };
    SessionStatusPillSpec {
        word: "idle",
        detail: None,
        icon,
        tone: PillTone::Neutral,
        active: false,
    }
}

/// 一段下の Status 行に添える `now` テキストを導出する（calculation）。
///
/// - Chat: `ChatState::now_line` → `progress.now`（単なる活動語 1 語だけはピルと重複するため除外）
/// - Console: `progress.now`（同上） → 端末タイトル（`console_title`）
#[must_use]
pub(crate) fn resolve_session_status_now(
    entry: Option<&LaneSessionEntryWire>,
    chat: Option<&ChatState>,
    console_title: Option<&str>,
) -> Option<String> {
    let is_console = entry.is_some_and(|e| e.mode == "tui");
    let chat_now = (!is_console)
        .then_some(chat)
        .flatten()
        .and_then(|c| c.now_line.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty() && super::activity::Activity::reported(s).is_none());
    if let Some(now) = chat_now {
        return Some(now.to_string());
    }

    let progress_now = entry
        .and_then(|e| e.progress.as_ref())
        .and_then(|p| p.now.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty() && super::activity::Activity::reported(s).is_none());
    if let Some(now) = progress_now {
        return Some(now.to_string());
    }

    if is_console && let Some(title) = console_title.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(title.to_string());
    }
    None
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
    fn tab_click_kind_follows_platform_modifier() {
        assert_eq!(tab_click_kind(false), TabClick::Solo);
        assert_eq!(tab_click_kind(true), TabClick::ToggleSplit);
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
    fn activity_projection_follows_tool_lifetime_and_attention() {
        let mut chat = ChatState::default();
        let s = entry(1, "codex", "gui", Some("working"));
        chat.fold_event(&serde_json::json!({"kind":"tool_call","id":"t","name":"shell","input":{"command":"/bin/zsh -lc 'mise run test'"}}));
        assert_eq!(
            resolve_session_attention(&s, Some(&chat), false).label(),
            "testing"
        );
        assert_eq!(
            resolve_session_attention(&s, Some(&chat), true).label(),
            "you"
        );
        chat.fold_event(
            &serde_json::json!({"kind":"tool_call_update","tool_use_id":"t","content":""}),
        );
        assert_eq!(
            resolve_session_attention(&s, Some(&chat), false).label(),
            "working"
        );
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
    fn mode_icons_keep_chat_first_and_mark_only_the_current_mode() {
        assert_eq!(
            session_mode_icons(&entry(1, "codex", "gui", None)),
            &[("gui", true), ("tui", false)]
        );
        assert_eq!(
            session_mode_icons(&entry(1, "codex", "tui", None)),
            &[("gui", false), ("tui", true)]
        );
        assert_eq!(
            session_mode_icons(&entry(2, "shell", "tui", None)),
            &[("tui", true)]
        );
        assert_eq!(
            session_mode_icons(&entry(3, "bokka", "gui", None)),
            &[("gui", true)]
        );
        assert_eq!(
            session_mode_icons(&entry(3, "bokka", "tui", None)),
            &[("gui", true)]
        );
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

    /// 突き合わせの結果だけを見る（新しく solo にした session は捨てる）。
    fn reconcile(prev: Option<&PaneLayout>, live: &[u32], focused: u32) -> PaneLayout {
        let mut pending_new = 0;
        reconcile_lane_pane_layout(prev, live, focused, &mut pending_new).0
    }

    #[test]
    fn reconcile_first_time_shows_focused_and_hides_the_rest() {
        let layout = reconcile(None, &[1, 2, 3], 2);
        assert_eq!(visible_session_keys(&layout), vec![2]);
        assert!(layout.structure.contains("s1"));
        assert!(layout.structure.contains("s3"));
        // focused が一覧に無い（古い値）なら先頭を出す
        assert_eq!(visible_session_keys(&reconcile(None, &[4, 5], 9)), vec![4]);
        assert_eq!(reconcile(None, &[], 1), PaneLayout::default());
    }

    #[test]
    fn reconcile_drops_removed_sessions_and_keeps_split() {
        let prev = PaneLayout::from_notation_equal("s1 | s2 | s3").unwrap();
        let layout = reconcile(Some(&prev), &[1, 3], 1);
        assert_eq!(visible_session_keys(&layout), vec![1, 3]);
        assert!(!layout.structure.contains("s2"));
        assert!(!layout.attention.contains_key("s2"));
    }

    #[test]
    fn reconcile_promotes_a_remaining_pane_when_all_visible_ones_vanish() {
        let mut prev = PaneLayout::from_notation_equal("s1 | s2").unwrap();
        prev.solo("s2");
        let layout = reconcile(Some(&prev), &[1], 1);
        assert_eq!(visible_session_keys(&layout), vec![1]);
    }

    #[test]
    fn reconcile_discards_unparseable_saved_ids() {
        let prev = PaneLayout::from_notation_equal("s1 | junk").unwrap();
        let layout = reconcile(Some(&prev), &[1], 1);
        assert!(!layout.structure.contains("junk"));
        assert!(!layout.attention.contains_key("junk"));
        assert_eq!(visible_session_keys(&layout), vec![1]);
    }

    #[test]
    fn reconcile_is_stable_when_nothing_changed() {
        let prev = reconcile(None, &[1, 2], 1);
        assert_eq!(reconcile(Some(&prev), &[1, 2], 1), prev);
    }

    #[test]
    fn reconcile_ignores_daemon_focus_once_a_layout_exists() {
        // 古い snapshot でも外部 CLI でも、daemon の focused が変わっただけでは表示セットを変えない
        let mut solo = PaneLayout::from_notation_equal("s1 | s2").unwrap();
        solo.solo("s2");
        assert_eq!(
            visible_session_keys(&reconcile(Some(&solo), &[1, 2], 1)),
            vec![2]
        );
        let split = PaneLayout::from_notation_equal("s1 | s2 | s3").unwrap();
        let mut hidden3 = split.clone();
        hidden3.attention.insert("s3".into(), 0.0);
        assert_eq!(
            visible_session_keys(&reconcile(Some(&hidden3), &[1, 2, 3], 3)),
            vec![1, 2]
        );
    }

    #[test]
    fn new_sessions_from_plus_are_soloed_and_outside_ones_stay_hidden() {
        let prev = PaneLayout::from_notation_equal("s1 | s2").unwrap();
        // 外部（vp lane slot-new 等）で増えた: カウンタ 0 → 隠れて足され、分割はそのまま
        let mut pending_new = 0;
        let (outside, soloed) =
            reconcile_lane_pane_layout(Some(&prev), &[1, 2, 3], 1, &mut pending_new);
        assert_eq!(visible_session_keys(&outside), vec![1, 2]);
        assert!(outside.structure.contains("s3"));
        assert_eq!(soloed, None);

        // `+` で作った: カウンタを 1 消費して solo、focus 先として返す
        let mut pending_new = 1;
        let (plus, soloed) =
            reconcile_lane_pane_layout(Some(&prev), &[1, 2, 3], 1, &mut pending_new);
        assert_eq!(visible_session_keys(&plus), vec![3]);
        assert_eq!(soloed, Some(3));
        assert_eq!(pending_new, 0);

        // 2 つ同時に届いたら順番に消費する（最後に solo したものが残る）
        let mut pending_new = 2;
        let (two, soloed) =
            reconcile_lane_pane_layout(Some(&prev), &[1, 2, 3, 4], 1, &mut pending_new);
        assert_eq!(visible_session_keys(&two), vec![4]);
        assert_eq!(soloed, Some(4));
        assert_eq!(pending_new, 0);

        // 届いた後の再描画ではもう新規ではない（カウンタが残っていても何もしない）
        let mut pending_new = 1;
        let (again, soloed) =
            reconcile_lane_pane_layout(Some(&plus), &[1, 2, 3], 1, &mut pending_new);
        assert_eq!(again, plus);
        assert_eq!(soloed, None);
        assert_eq!(pending_new, 1);
    }

    #[test]
    fn solo_click_on_a_hidden_tab_shows_only_it_and_moves_focus() {
        let mut layout = reconcile(None, &[1, 2], 1);
        assert_eq!(apply_tab_click(&mut layout, TabClick::Solo, 2, 1), Some(2));
        assert_eq!(visible_session_keys(&layout), vec![2]);
        // すでに focused なら focus は動かさない
        assert_eq!(apply_tab_click(&mut layout, TabClick::Solo, 2, 2), None);
    }

    #[test]
    fn plain_click_on_a_tab_already_in_the_split_only_moves_focus() {
        let mut layout = PaneLayout::from_notation_equal("s1 | s2 | s3").unwrap();
        let before = layout.clone();
        assert_eq!(apply_tab_click(&mut layout, TabClick::Solo, 2, 1), Some(2));
        assert_eq!(layout, before);
        // 隠れているタブは solo
        layout.attention.insert("s3".into(), 0.0);
        assert_eq!(apply_tab_click(&mut layout, TabClick::Solo, 3, 2), Some(3));
        assert_eq!(visible_session_keys(&layout), vec![3]);
    }

    #[test]
    fn toggle_split_adds_and_removes_and_never_hides_the_last_pane() {
        let mut layout = reconcile(None, &[1, 2, 3], 1);
        assert_eq!(
            apply_tab_click(&mut layout, TabClick::ToggleSplit, 2, 1),
            None
        );
        assert_eq!(visible_session_keys(&layout), vec![1, 2]);
        let mut single = reconcile(None, &[1, 2], 1);
        assert_eq!(
            apply_tab_click(&mut single, TabClick::ToggleSplit, 1, 1),
            None
        );
        assert_eq!(visible_session_keys(&single), vec![1]);
    }

    #[test]
    fn ui_focus_is_client_owned_and_clamped_to_visible_panes() {
        // 初回（未設定）: daemon の focused が表示中なら採用、そうでなければ表示の先頭
        assert_eq!(resolve_ui_focus(None, 2, &[1, 2]), 2);
        assert_eq!(resolve_ui_focus(None, 3, &[1, 2]), 1);
        // 設定済み: daemon の値（古い snapshot を含む）で上書きしない
        assert_eq!(resolve_ui_focus(Some(2), 1, &[1, 2]), 2);
        // 設定済みでも表示から外れたら、表示の先頭へ
        assert_eq!(resolve_ui_focus(Some(3), 3, &[1, 2]), 1);
        // 表示が空（session 一覧なし）なら daemon の値
        assert_eq!(resolve_ui_focus(Some(3), 4, &[]), 4);
    }

    #[test]
    fn first_layout_consumes_pending_plus_requests() {
        // 一覧が届く前に `+` を押した: 初回の一覧に作った session が含まれるので数は使い切る
        let mut pending_new = 1;
        let (layout, soloed) = reconcile_lane_pane_layout(None, &[1, 2], 2, &mut pending_new);
        assert_eq!(visible_session_keys(&layout), vec![2]);
        assert_eq!(soloed, None);
        assert_eq!(pending_new, 0);
        // 後で外から増えた session は solo にしない
        let (later, soloed) =
            reconcile_lane_pane_layout(Some(&layout), &[1, 2, 3], 2, &mut pending_new);
        assert_eq!(visible_session_keys(&later), vec![2]);
        assert_eq!(soloed, None);
    }

    #[test]
    fn session_tab_identity_and_pane_header_omit_dynamic_status_word() {
        let agy_chat = entry(102, "agy", "gui", Some("working"));
        let claude_console = entry(2, "claude", "tui", Some("requesting"));

        assert_eq!(session_tab_identity_text(&agy_chat), "#102 agy");
        assert_eq!(session_tab_identity_text(&claude_console), "#2 claude");

        assert_eq!(session_pane_header_text(&agy_chat), "#102 agy · Chat");
        assert_eq!(
            session_pane_header_text(&claude_console),
            "#2 claude · Console"
        );

        // スクリーンリーダー用 aria_label は状態語を残す
        assert_eq!(
            session_tab_text(&agy_chat, SessionAttention::Working),
            "#102 agy · Chat · working"
        );
    }

    #[test]
    fn resolve_session_status_pill_unifies_english_activity_vocabulary_across_chat_and_console() {
        use crate::chat::view::PillTone;
        use creo_ui_gpui::CreoIconName;

        let chat_entry = entry(102, "agy", "gui", None);

        // Idle: attached = Chat icon, detached = Robot icon
        let idle_attached = resolve_session_status_pill(Some(&chat_entry), None, false, true);
        assert_eq!(idle_attached.word, "idle");
        assert_eq!(idle_attached.icon, CreoIconName::Chat);
        assert_eq!(idle_attached.tone, PillTone::Neutral);
        assert!(!idle_attached.active);
        assert_eq!(idle_attached.format_text(40), "idle");

        let idle_detached = resolve_session_status_pill(Some(&chat_entry), None, false, false);
        assert_eq!(idle_detached.word, "idle");
        assert_eq!(idle_detached.icon, CreoIconName::Robot);

        // Streaming text without specific tool/thought -> working
        let mut chat = ChatState::default();
        chat.is_streaming = true;
        chat.fold_event(&serde_json::json!({"kind": "message_chunk", "text": "hello"}));
        let working = resolve_session_status_pill(Some(&chat_entry), Some(&chat), false, true);
        assert_eq!(working.word, "working");
        assert_eq!(working.icon, CreoIconName::Sparkles);
        assert!(working.active);

        // Thinking -> thinking
        let mut thinking_chat = ChatState::default();
        thinking_chat.is_streaming = true;
        thinking_chat.fold_event(&serde_json::json!({"kind": "thought_chunk", "text": "hmm"}));
        let thinking =
            resolve_session_status_pill(Some(&chat_entry), Some(&thinking_chat), false, true);
        assert_eq!(thinking.word, "thinking");
        assert_eq!(thinking.icon, CreoIconName::Sparkles);
        assert!(thinking.active);

        // Tool (Edit) -> implementing · Edit
        let mut edit_chat = ChatState::default();
        edit_chat.is_streaming = true;
        edit_chat.fold_event(&serde_json::json!({
            "kind": "tool_call",
            "id": "t1",
            "name": "Edit",
            "input": {}
        }));
        let implementing =
            resolve_session_status_pill(Some(&chat_entry), Some(&edit_chat), false, true);
        assert_eq!(implementing.word, "implementing");
        assert_eq!(implementing.icon, CreoIconName::Wrench);
        assert!(implementing.active);
        assert_eq!(implementing.format_text(40), "implementing · Edit");

        // 並列ツール + subagent (Agent) でも親の活動と detail が食い違わない
        let mut parallel_chat = ChatState::default();
        parallel_chat.fold_event(&serde_json::json!({
            "kind": "tool_call",
            "id": "p",
            "name": "shell",
            "input": {"command": "cargo test"}
        }));
        parallel_chat.fold_event(&serde_json::json!({
            "kind": "tool_call",
            "id": "c",
            "name": "Agent"
        }));
        let parallel_pill =
            resolve_session_status_pill(Some(&chat_entry), Some(&parallel_chat), false, true);
        assert_eq!(parallel_pill.word, "testing");
        assert_eq!(parallel_pill.format_text(40), "testing · shell");

        // 前ターンで閉じなかったツールが次のターンの開始直後に漏れない
        parallel_chat.fold_event(&serde_json::json!({"kind": "turn_completed"}));
        parallel_chat.is_streaming = true;
        let next_turn_pill =
            resolve_session_status_pill(Some(&chat_entry), Some(&parallel_chat), false, true);
        assert_eq!(next_turn_pill.word, "working");
        assert_eq!(next_turn_pill.detail, None);
        assert_eq!(next_turn_pill.icon, CreoIconName::Sparkles);

        // Unanswered prompt / lane_awaiting -> you (takes priority over working)
        let awaiting_lane =
            resolve_session_status_pill(Some(&chat_entry), Some(&edit_chat), true, true);
        assert_eq!(awaiting_lane.word, "you");
        assert_eq!(awaiting_lane.icon, CreoIconName::Info);
        assert_eq!(awaiting_lane.tone, PillTone::Warning);
        assert!(!awaiting_lane.active);

        // Error when not working -> error
        let mut err_chat = ChatState::default();
        err_chat.last_event = Some("error".to_string());
        let err = resolve_session_status_pill(Some(&chat_entry), Some(&err_chat), false, true);
        assert_eq!(err.word, "error");
        assert_eq!(err.icon, CreoIconName::Warning);
        assert_eq!(err.tone, PillTone::Error);
        assert!(!err.active);

        // Console (tui) ignores stale GUI ChatState and uses progress + Terminal idle icon
        let mut console_entry = entry(2, "claude", "tui", None);
        let console_idle =
            resolve_session_status_pill(Some(&console_entry), Some(&edit_chat), false, true);
        assert_eq!(console_idle.word, "idle");
        assert_eq!(console_idle.icon, CreoIconName::Terminal);
        assert!(!console_idle.active);

        console_entry.progress = Some(crate::daemon_wire::LaneProgressWire {
            phase: "working".into(),
            now: Some("reviewing".into()),
            error: false,
        });
        let console_reviewing =
            resolve_session_status_pill(Some(&console_entry), None, false, true);
        assert_eq!(console_reviewing.word, "reviewing");
        assert_eq!(console_reviewing.icon, CreoIconName::Wrench);
        assert!(console_reviewing.active);
    }

    #[test]
    fn resolve_session_status_now_prefers_live_now_and_deduplicates_bare_activity_word() {
        let mut chat_entry = entry(102, "agy", "gui", Some("working"));
        chat_entry.progress = Some(crate::daemon_wire::LaneProgressWire {
            phase: "working".into(),
            now: Some("progress 側の now".into()),
            error: false,
        });
        let mut chat = ChatState::default();
        chat.now_line = Some("  chat 側の now  ".into());

        // ChatState.now_line が優先、空なら progress.now にフォールバック
        assert_eq!(
            resolve_session_status_now(Some(&chat_entry), Some(&chat), Some("ignored")).as_deref(),
            Some("chat 側の now")
        );
        chat.now_line = None;
        assert_eq!(
            resolve_session_status_now(Some(&chat_entry), Some(&chat), Some("ignored")).as_deref(),
            Some("progress 側の now")
        );

        // progress.now が単なる活動語（"reviewing" 等）だけならピルと重複するので出さない
        chat_entry.progress.as_mut().unwrap().now = Some("reviewing".into());
        chat.now_line = Some("reviewing".into());
        assert_eq!(
            resolve_session_status_now(Some(&chat_entry), Some(&chat), None),
            None
        );

        // Console は ChatState.now_line を見ず、progress.now → terminal title の順
        let mut console_entry = entry(2, "claude", "tui", None);
        chat.now_line = Some("古い chat now".into());
        assert_eq!(
            resolve_session_status_now(Some(&console_entry), Some(&chat), Some("  zsh  "))
                .as_deref(),
            Some("zsh")
        );
        console_entry.progress = Some(crate::daemon_wire::LaneProgressWire {
            phase: "working".into(),
            now: Some("テストを実行中".into()),
            error: false,
        });
        assert_eq!(
            resolve_session_status_now(Some(&console_entry), Some(&chat), Some("zsh")).as_deref(),
            Some("テストを実行中")
        );
    }

    #[test]
    fn session_short_address_formats_agent_and_three_char_entid_suffix_while_tab_stays_clean() {
        let mut e = entry(2, "agy", "gui", None);
        assert_eq!(session_short_address(&e), None);
        assert_eq!(session_tab_identity_text(&e), "#2 agy");

        e.id = Some("ses_1CXK2Q8WPAUUueD7jdRJCt".into());
        assert_eq!(session_short_address(&e).as_deref(), Some("agy@JCt"));
        // セッションタブ上は `#<key> <agent>` のまま維持（`@` 以降は載せない）
        assert_eq!(session_tab_identity_text(&e), "#2 agy");

        for invalid in ["", "nd_1CXK2Q8WPAUUueD7jdRJCt", "ses_0OIl12", "ses_short"] {
            e.id = Some(invalid.into());
            assert_eq!(
                session_short_address(&e),
                None,
                "invalid id must return None: {invalid}"
            );
        }

        e.id = Some("ses_1CXK2Q8WPAUUueD7jdRJCt".into());
        e.agent = "   ".into();
        assert_eq!(session_short_address(&e), None);
    }
}
