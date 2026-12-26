//! 発話の直前までファイルを戻す（`rewind_files`）。契約は `docs/design/101-claude-live-settings.md` §13。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `rewind_files` の応答。CLI からは camelCase で読み、client へは snake_case で渡す。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all(deserialize = "camelCase"))]
pub struct RewindFilesResult {
    pub can_rewind: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 戻すと変わるファイル。実際に戻した時の応答には無い。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_changed: Option<Vec<String>>,
    #[serde(default)]
    pub insertions: u64,
    #[serde(default)]
    pub deletions: u64,
    #[serde(default)]
    pub skipped_links: u64,
}

impl RewindFilesResult {
    /// 読めない応答と、変わるファイルの分からない下見は `None`（「変更なし」と取り違えない）。
    pub(crate) fn from_response(response: &Value, dry_run: bool) -> Option<Self> {
        let result: Self = serde_json::from_value(response.clone()).ok()?;
        (!dry_run || !result.can_rewind || result.files_changed.is_some()).then_some(result)
    }

    pub(crate) fn refused(reason: &str) -> Self {
        Self {
            error: Some(reason.to_string()),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_answers_of_the_real_cli_are_read() {
        let read = |v: Value, dry_run| RewindFilesResult::from_response(&v, dry_run).unwrap();
        let preview = read(
            json!({"canRewind": true, "filesChanged": ["/w/f.txt"], "insertions": 1, "deletions": 2}),
            true,
        );
        assert_eq!(
            json!(preview),
            json!({"can_rewind": true, "files_changed": ["/w/f.txt"],
                "insertions": 1, "deletions": 2, "skipped_links": 0})
        );
        let unchanged = read(
            json!({"canRewind": true, "filesChanged": [], "insertions": 0, "deletions": 0}),
            true,
        );
        assert_eq!(unchanged.files_changed, Some(vec![]));
        let refused = read(
            json!({"canRewind": false, "error": "No file checkpoint found for this message."}),
            true,
        );
        assert_eq!(
            refused,
            RewindFilesResult::refused("No file checkpoint found for this message.")
        );
        assert_eq!(
            read(json!({"canRewind": true, "skippedLinks": 3}), false).skipped_links,
            3
        );
    }

    #[test]
    fn an_unreadable_answer_is_never_taken_as_no_changes() {
        for (response, dry_run) in [
            (json!({}), true),
            (json!({"canRewind": "yes"}), true),
            (json!({"canRewind": true}), true),
            (json!({"canRewind": true, "filesChanged": "f.txt"}), true),
            (json!({"skippedLinks": 0}), false),
        ] {
            assert_eq!(
                RewindFilesResult::from_response(&response, dry_run),
                None,
                "{response}"
            );
        }
        let refused = RewindFilesResult::from_response(&json!({"canRewind": false}), true).unwrap();
        assert_eq!((refused.can_rewind, refused.error), (false, None));
    }
}
