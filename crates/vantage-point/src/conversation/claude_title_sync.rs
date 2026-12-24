//! session 名を稼働中の Claude CLI と揃えるための判断（data / calculations）。
//!
//! 正は VP の `session_registry`。VP → engine は「registry の現在値と engine の名前の差」を送る
//! reconcile で、変更のたびに値を伝言しない。engine → VP は stdout の `system/session_title_changed`。
//! 契約の全体は `docs/design/101-claude-live-settings.md` §3。

/// engine の名前について VP が知っていること。
///
/// stdout は 1 本なので、CLI が名前を処理した順に frame が届く。これが収束の根拠になる。
#[derive(Debug, Default)]
pub(crate) struct TitleSync {
    /// engine が最後に名乗った名前。
    engine: Option<String>,
    /// 送って、まだ echo も応答も見ていない名前（呼び手が直列化するので高々 1 つ）。
    in_flight: Option<String>,
}

impl TitleSync {
    /// registry の現在値から、engine へ送るべき名前を決める。
    /// 解除（`None`）は送らない: CLI は空の title を拒否し、名前を消す口が無い。
    pub(crate) fn begin_push(&mut self, registry: Option<String>) -> Option<String> {
        let title = registry.filter(|t| self.engine.as_ref() != Some(t))?;
        self.in_flight = Some(title.clone());
        Some(title)
    }

    /// 応答（成功 / 拒否 / timeout）で送信を閉じる。echo が先に来ていれば何もしない。
    pub(crate) fn finish_push(&mut self, accepted: bool) {
        if let Some(sent) = self.in_flight.take()
            && accepted
        {
            self.engine = Some(sent);
        }
    }

    /// engine が名乗った名前を registry に書くべきか。
    ///
    /// `startup` は `initialize` の応答より前の frame（resume した会話の現在値の申告で、変更ではない）。
    pub(crate) fn observe(&mut self, title: &str, startup: bool) -> bool {
        let repeated = self.engine.as_deref() == Some(title);
        self.engine = Some(title.to_string());
        if self.in_flight.as_deref() == Some(title) {
            self.in_flight = None;
            return false;
        }
        // 送信中に見えた別名は、この後 CLI が処理する VP の名前で上書きされる。
        !repeated && !startup && self.in_flight.is_none()
    }
}

/// `system/session_title_changed` の title。別の行なら `None`。
pub(crate) fn title_changed(line: &str) -> Option<String> {
    // 全行を二重に parse しないための前置き。
    if !line.contains("session_title_changed") {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    if v["type"] != "system" || v["subtype"] != "session_title_changed" {
        return None;
    }
    crate::lane::session_registry::normalize_session_title(v["title"].as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn some(s: &str) -> Option<String> {
        Some(s.to_string())
    }

    #[test]
    fn push_converges_whether_echo_precedes_or_follows_response() {
        for echo_first in [true, false] {
            let mut s = TitleSync::default();
            assert_eq!(s.begin_push(some("A")), some("A"));
            if echo_first {
                assert!(!s.observe("A", false));
                s.finish_push(true);
            } else {
                s.finish_push(true);
                assert!(!s.observe("A", false));
            }
            assert_eq!(s.begin_push(some("A")), None, "再送しない");
            assert_eq!(s.begin_push(None), None, "解除は送らない");
        }
    }

    #[test]
    fn stale_name_seen_while_pushing_does_not_overwrite_registry() {
        let mut s = TitleSync::default();
        assert!(s.observe("A", false));
        s.begin_push(some("B"));
        assert!(!s.observe("A", false), "旧名の再送");
        assert!(!s.observe("C", false), "この後 B が処理される");
        assert!(!s.observe("B", false));
        // B の処理後に付いた名前は、応答を見る前でも本物の変更。
        assert!(s.observe("D", false));
        s.finish_push(true);
        assert_eq!(s.begin_push(some("D")), None);
    }

    #[test]
    fn rejected_push_leaves_engine_name_and_allows_retry() {
        let mut s = TitleSync::default();
        s.begin_push(some("A"));
        s.finish_push(false);
        assert_eq!(s.begin_push(some("A")), some("A"));
    }

    #[test]
    fn startup_name_is_learned_but_not_applied() {
        let mut s = TitleSync::default();
        assert!(!s.observe("old", true));
        assert!(!s.observe("old", false), "同名の再送も変更ではない");
        assert_eq!(s.begin_push(some("old")), None);
        assert!(s.observe("new", false));
    }

    #[test]
    fn title_changed_reads_only_the_system_frame() {
        let line = r#"{"type":"system","subtype":"session_title_changed","title":" 調査  A ","uuid":"u","session_id":"s"}"#;
        assert_eq!(title_changed(line), some("調査 A"));
        for other in [
            r#"{"type":"system","subtype":"session_title_changed","title":""}"#,
            r#"{"type":"system","subtype":"session_title_changed"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"session_title_changed"}]}}"#,
            "session_title_changed",
        ] {
            assert_eq!(title_changed(other), None, "{other}");
        }
    }
}
