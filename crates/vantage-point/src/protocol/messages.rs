use serde::{Deserialize, Serialize};

use crate::repo::lane::LaneInfo;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Content {
    Log(String),
    Markdown(String),
    Html(String),
    Url(String),
    /// draw.io（`.drawio`）の `<mxfile>` XML。元ファイルの path があれば Board が外部の draw.io で開き、
    /// 保存後の内容に追従する。旧 daemon はこの variant を知らないので `Invalid RepoMessage` で明示的に拒む。
    Drawio {
        xml: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_path: Option<String>,
    },
    /// ローカル画像。正本は元ファイルの `source_path`（Board は在ればそれを原寸で描く）。
    /// `thumb` は元ファイルが無い時に出す縮小版の data URI（`data:image/png;base64,…`、
    /// 長辺 1280px 程度・約 1 MiB まで。app↔daemon の 1 メッセージ 8 MiB 上限に届かせない）。
    /// 旧 daemon はこの variant を知らないので `Invalid RepoMessage` で明示的に拒む。
    Image {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_path: Option<String>,
        thumb: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoardItem {
    pub id: String,
    pub content: String,
    pub content_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub created_at: String,
    // 更新時刻の無い旧 item は createdAt で表示できるよう、optional にする。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// 元ファイルの絶対 path（drawio / image item が持つ）。無い item は wire から省く。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    /// Creorize 済みの item が参照する Creo memory の EntId（`mem_…`）。未保存・旧 item は None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_id: Option<String>,
    /// Board → Creo の最後の同期が失敗した理由（「未同期」表示と再同期の手がかり）。同期済みなら None。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_sync_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RepoMessage {
    EditorCommand {
        request_id: String,
        op: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        field_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<serde_json::Value>,
    },
    Show {
        pane_id: String,
        content: Content,
        append: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        // 旧 consumer は lane field の欠落を main と読むため、None は wire から省く。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lane: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
    },
    Clear {
        pane_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lane: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
    },
    BoardUpdated {
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lane: Option<String>,
        items: Vec<BoardItem>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<String>,
    },
    LaneTerminalOutput {
        lane: String,
        #[serde(default = "default_session_key")]
        session: u32,
        data: String,
        #[serde(default)]
        live: bool,
    },
    ConversationEvent {
        lane: String,
        #[serde(default = "default_session_key")]
        session: u32,
        event: crate::conversation::ConversationEvent,
        /// `context_usage` の内訳。共有語彙（event）に無い Claude 固有の値なので外側に添える。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        context_breakdown: Vec<crate::conversation::ContextCategory>,
        /// replay した `user_message` のうち、直前までファイルを戻せる発話の id。同じ理由で外側に添える。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkpoint: Option<String>,
    },
    /// Claude が出した次の発話の候補。`None` は取り下げ。共有語彙（event）に無い Claude 固有の値で、
    /// `event` を持たないので、知らない client は読み飛ばす。
    PromptSuggestion {
        lane: String,
        #[serde(default = "default_session_key")]
        session: u32,
        suggestion: Option<String>,
    },
    /// Claude の中で順番を待っている発話の今の一覧。`PromptSuggestion` と同じ理由で単独の message にする。
    /// `queued` から消えた発話は、`withdrawn` にあれば取り消し、無ければ Claude に渡ったか、engine と一緒に終わった。
    ClaudeSendQueue {
        lane: String,
        #[serde(default = "default_session_key")]
        session: u32,
        queued: Vec<crate::conversation::QueuedMessage>,
        #[serde(default)]
        withdrawn: Vec<String>,
        /// turn を始めた発話。直前までファイルを戻せる。
        #[serde(default)]
        turn_starts: Vec<String>,
    },
    SwitchLane {
        lane: String,
    },
    LanesSnapshot {
        lanes: Vec<LaneInfo>,
        // 起点は repo の指定なので lane descriptor に永続しない。None は未判明であり、受け手は前回値を保つ。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<String>,
    },
}

// session field の無い旧 sender は、唯一の session だった key 1 として受ける。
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
    fn drawio_content_roundtrips_with_optional_source_path() {
        let c: Content =
            serde_json::from_str(r#"{"drawio":{"xml":"<mxfile/>","source_path":"/a.drawio"}}"#)
                .unwrap();
        match &c {
            Content::Drawio { xml, source_path } => {
                assert_eq!(xml, "<mxfile/>");
                assert_eq!(source_path.as_deref(), Some("/a.drawio"));
            }
            other => panic!("unexpected {other:?}"),
        }
        let c: Content = serde_json::from_str(r#"{"drawio":{"xml":"<mxfile/>"}}"#).unwrap();
        let json = serde_json::to_string(&c).unwrap();
        assert!(
            !json.contains("source_path"),
            "None は wire から省く: {json}"
        );
    }

    #[test]
    fn image_content_roundtrips_with_optional_source_path() {
        let c: Content = serde_json::from_str(
            r#"{"image":{"source_path":"/tmp/shot.png","thumb":"data:image/png;base64,AAAA"}}"#,
        )
        .unwrap();
        match &c {
            Content::Image { source_path, thumb } => {
                assert_eq!(source_path.as_deref(), Some("/tmp/shot.png"));
                assert_eq!(thumb, "data:image/png;base64,AAAA");
            }
            other => panic!("unexpected {other:?}"),
        }
        let without_path: Content =
            serde_json::from_str(r#"{"image":{"thumb":"data:image/png;base64,AAAA"}}"#).unwrap();
        let json = serde_json::to_string(&without_path).unwrap();
        assert!(
            !json.contains("source_path"),
            "None は wire から省く: {json}"
        );
    }

    #[test]
    fn board_item_source_path_is_optional_and_camel_case() {
        let old: BoardItem = serde_json::from_str(
            r#"{"id":"1","content":"x","contentType":"markdown","createdAt":"t"}"#,
        )
        .unwrap();
        assert!(
            old.source_path.is_none(),
            "旧 item は sourcePath 無しで読める"
        );
        let json = serde_json::to_string(&old).unwrap();
        assert!(!json.contains("sourcePath"));
        let new: BoardItem = serde_json::from_str(
            r#"{"id":"1","content":"x","contentType":"drawio","createdAt":"t","sourcePath":"/a.drawio"}"#,
        )
        .unwrap();
        assert_eq!(new.source_path.as_deref(), Some("/a.drawio"));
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
