//! Protocol definitions for communication between components

use serde::{Deserialize, Serialize};

use crate::repo::lane::LaneInfo;

/// Content types that can be displayed in the viewer
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Content {
    /// Plain text log
    Log(String),
    /// Markdown content
    Markdown(String),
    /// Raw HTML
    Html(String),
    /// 外部URLをiframeで表示
    Url(String),
}

/// board（board Canvas の scope 別永続リスト）の 1 item（board モデル 2026-07-15）。
///
/// repo が id を一元発行し（webview は自前生成しない）、 [`RepoMessage::BoardUpdated`] の
/// snapshot で配信される。 JSON は webview の BoardItem と揃える（camelCase:
/// id / content / contentType / title / createdAt / updatedAt）ので DB stack にもそのまま載る。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoardItem {
    pub id: String,
    pub content: String,
    pub content_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub created_at: String,
    /// 最終更新時刻（RFC3339。show=createdAt 同値 / update で stamp、doc 52 §5 計器盤の鮮度）。
    /// 旧 item（wave 3 以前に貼られた）は欠くので Option — 表示側は createdAt に fallback する。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// repo runtime から GUI / CLI へ流れるメッセージ（Hub → TopicRouter → daemon の Unison "gui" channel）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RepoMessage {
    /// doc 48 Phase 2 → doc 49 LE-15: GUI 評価 RPC — MCP から GUI (vp-app webview) への layout 操作。
    ///
    /// repo の `layout_get` / `layout_set` / `layout_history` handler が request_id を発行して
    /// broadcast し、GUI が webview で評価した結果を `editor_result` request で返す
    /// (request-response)。topic は category=event (非 retained) — 再購読時に stale な
    /// command が replay されてはならない。
    /// editor 系（fields / values / set）は doc 86 で daemon の Editor Link hub へ移り、ここには乗らない。
    EditorCommand {
        /// 応答相関 id。GUI は `editor_result` にこの id を載せて返す。
        request_id: String,
        /// 操作: layout 系（doc 49 LE-P2）"layout_get" | "layout_set" | "layout_history"
        op: String,
        /// op="set" の対象 field id
        #[serde(default, skip_serializing_if = "Option::is_none")]
        field_id: Option<String>,
        /// op="set" の新しい値
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<serde_json::Value>,
    },
    /// Show content in a pane
    Show {
        pane_id: String,
        content: Content,
        append: bool,
        /// ペインのタイトル（タブ表示用）
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// このメッセージが属する Lane（per-lane board scope、root/sub 語彙）。
        /// `None` = lead lane。topic の lane segment になり、retained を lane 別に分離する。
        /// wire 後方互換のため `skip_serializing_if`（旧 consumer は field 欠落を main 扱い）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lane: Option<String>,
        /// board scope: `"lane"` のみ（'proj' は 2026-07-23 撤去。wire 上は文字列のまま = 旧値との互換）。
        /// show した item をどの board に貼るか。 `None` = lane で後方互換。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
    },
    /// Clear a pane
    Clear {
        pane_id: String,
        /// 属する Lane（`None` = main）。[`RepoMessage::Show`] の lane と同義。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lane: Option<String>,
        /// clear 対象の board scope（`None` = lane）。[`RepoMessage::Show`] の scope と同義。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
    },
    /// board（board Canvas の scope 別永続リスト）の snapshot（board モデル 2026-07-15）。
    ///
    /// repo が唯一の truth を持ち、 item 追加/削除/clear のたびに更新後 snapshot を broadcast する。
    /// topic `process/board/state/board/{scope}/{lane}`（category=state で retained）に載り、
    /// 再接続 / board 切替時の初期配信を retained が兼ねる。 webview はこれを受けて board を置換する view。
    BoardUpdated {
        /// board scope: `"lane"` のみ（'proj' は 2026-07-23 撤去）。
        scope: String,
        /// lane board のときの lane（root/sub）。 proj board は `None`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lane: Option<String>,
        /// items（新→古）。
        items: Vec<BoardItem>,
        /// cursor（現在 main に出す item の id）。 view の初期 cursor に使う。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<String>,
    },
    /// Lane PTY 出力（base64、 per-lane）。 doc 27 §4.1 S1: repo Lane PtySlot の出力を
    /// `process/terminal/{lane}/data/out` topic に乗せ、 daemon 経由で WebView に届ける
    /// (raw WebSocket `/ws/terminal` 退役の置換)。 LanePool スコープで lane address を持つ。
    LaneTerminalOutput {
        lane: String,
        /// doc 50 §4.6 A6: 発生元 session の VP 採番 key（1 Lane = N term session）。
        /// `ConversationEvent.session` と対称の additive field — topic key は lane のまま、session は
        /// 本 field で運び、World A の xterm が session 別に振り分ける（doc 38 落とし穴① =
        /// 「session を lane 名に埋めない」を tui 側でも踏襲）。旧 sender 由来は default の 1。
        #[serde(default = "default_session_key")]
        session: u32,
        data: String,
        /// 新しい PTY 出力だけ true。replay / 旧 sender は自動操作を起動しない。
        #[serde(default)]
        live: bool,
    },
    /// Conversation gui（構造化会話 GUI）の翻訳済みイベント（per-lane）。doc 32。
    /// `ClaudeHost` が headless claude の stream-json を [`crate::conversation::ConversationEvent`]
    /// へ翻訳し、`process/conversation/data/{lane}/event` topic に乗せて vp-app へ届ける。
    /// LaneTerminalOutput（tui の生 PTY）とは別系統の per-lane ephemeral stream。
    ConversationEvent {
        lane: String,
        /// doc 38: 発生元 session の VP 採番 key（1 Lane = N session）。additive field —
        /// 旧 sender 由来の message は default の 1（= N=1 特殊ケースの唯一 session）に解決。
        /// ⚠️ session を lane 名に埋めない（doc 38 落とし穴① — topic key は lane のまま、
        /// session は本 field で運ぶ）。
        #[serde(default = "default_session_key")]
        session: u32,
        event: crate::conversation::ConversationEvent,
    },
    /// Canvas Lane 切り替え指示
    SwitchLane {
        /// active 化する lane token: "lead"（lead lane の予約名、旧世代 main / root / conductor も受理）or Sub 名（例: "feat-api"）。
        /// 現 repo 内の lane-within-repo 切替（B1 で repo 切替意味論から変更）。
        lane: String,
    },
    /// wiremsg: repo の Lane 一覧 snapshot（retained state topic）。
    ///
    /// LanePool 変化のたび全 list を publish し、`repo/runtime/state/lanes`
    /// に retain される（category=state → RetainedStore が最新値を保持）。
    /// subscriber は subscribe 即値 + 変化で push を受ける。
    /// 設計: creo-memories `mem_1CbA198fsHJsoKpu2jDUCv`（wiremsg restructure）。
    LanesSnapshot {
        lanes: Vec<LaneInfo>,
        /// doc 44 D4: この repo の**開発起点 lane 名**（Host の帳簿が解決した値）。
        ///
        /// lane の属性ではなく **repo 側の指定**なので、`LaneInfo` には持たせず
        /// snapshot に 1 本添える（descriptor に入れると `lane.descriptor` へ永続され、
        /// 帳簿と二重の真実源になる）。
        ///
        /// `None` は「まだ判らない」= 受け手は前回値を保つ（既定値に落とさない）。
        /// 解決できた publisher は必ず `Some` を入れる（未指定なら予約名が入る）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<String>,
    },
}

/// [`RepoMessage::ConversationEvent::session`] の serde default（doc 38 の N=1 特殊ケース =
/// 唯一 session の key 1。session field を持たない旧 sender との後方互換）。
fn default_session_key() -> u32 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_show_with_title_serialization() {
        let msg = RepoMessage::Show {
            pane_id: "design".to_string(),
            content: Content::Markdown("# Hello".to_string()),
            append: false,
            title: Some("設計書".to_string()),
            lane: None,
            scope: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains(r#""type":"show""#));
        assert!(json.contains(r#""title":"設計書""#));
        assert!(json.contains(r#""pane_id":"design""#));
    }

    #[test]
    fn test_show_without_title_omits_field() {
        let msg = RepoMessage::Show {
            pane_id: "main".to_string(),
            content: Content::Markdown("# Hello".to_string()),
            append: false,
            title: None,
            lane: None,
            scope: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(!json.contains("title"));
    }
}
