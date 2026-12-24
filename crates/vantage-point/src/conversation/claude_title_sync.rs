//! session 名を稼働中の Claude CLI と揃えるための判断（data / calculations）。
//!
//! 正は VP の `session_registry`。VP → engine は「registry の現在値と engine の名前の差」を送る
//! reconcile で、変更のたびに値を伝言しない。engine → VP は stdout の `system/session_title_changed`。
//! 契約の全体は `docs/design/101-claude-live-settings.md` §3。

/// engine の名前について VP が知っていること。
///
/// stdout は 1 本で、CLI が名前を処理した順に frame が届く。だから「最後に見えた名前」が engine の現在値になる。
/// 名前の文字列からは自分の echo と人の改名を区別できないので、送信中に見えた名前では決めず、
/// 応答で送信が閉じた時に最後の名前だけで決める。
#[derive(Debug, Default)]
pub(crate) struct TitleSync {
    /// engine が最後に名乗った名前。
    engine: Option<String>,
    /// 応答待ちの名前（呼び手が直列化するので高々 1 つ）。
    in_flight: Option<String>,
    /// 応答待ちの間に engine の名前が変わったか（自分の echo を含む）。
    moved: bool,
}

impl TitleSync {
    /// registry の現在値から、engine へ送るべき名前を決める。
    /// 解除（`None`）は送らない: CLI は空の title を拒否し、名前を消す口が無い。
    pub(crate) fn begin_push(&mut self, registry: Option<String>) -> Option<String> {
        let title = registry.filter(|t| self.engine.as_ref() != Some(t))?;
        self.in_flight = Some(title.clone());
        self.moved = false;
        Some(title)
    }

    /// 応答か process の終了で送信を閉じる。engine が送った名前と違う名前に落ち着いていたら、
    /// registry に書くべき名前として返す。
    pub(crate) fn finish_push(&mut self, accepted: bool) -> Option<String> {
        let sent = self.in_flight.take()?;
        if self.moved {
            return self.engine.clone().filter(|t| *t != sent);
        }
        if accepted {
            self.engine = Some(sent);
        }
        None
    }

    /// engine が名乗った名前を、今すぐ registry に書くべきか。
    ///
    /// `startup` は `initialize` の応答より前の frame（resume した会話の現在値の申告で、変更ではない）。
    pub(crate) fn observe(&mut self, title: &str, startup: bool) -> bool {
        let changed = !startup && self.engine.as_deref() != Some(title);
        self.engine = Some(title.to_string());
        if self.in_flight.is_some() {
            self.moved |= changed;
            return false;
        }
        changed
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
            }
            assert_eq!(s.finish_push(true), None);
            assert!(!s.observe("A", false), "遅い echo も変更ではない");
            assert_eq!(s.begin_push(some("A")), None, "再送しない");
            assert_eq!(s.begin_push(None), None, "解除は送らない");
        }
    }

    /// 送信中に何が何通見えても、閉じた時に最後の名前だけで決まる。
    #[test]
    fn names_seen_while_pushing_settle_on_the_last_one() {
        for (seen, accepted, settled) in [
            (&["A", "C", "B"][..], true, None),
            // 人が同じ名前を先に付けていても、echo と取り違えない。
            (&["B", "C", "B"][..], true, None),
            // 自分の echo の後に人が付けた名前は本物の変更。
            (&["B", "D"][..], true, some("D")),
            // 拒否されたら engine に残った名前に揃える。
            (&["C"][..], false, some("C")),
            // 旧名の再送だけなら、engine は動いていない。
            (&["A"][..], false, None),
        ] {
            let mut s = TitleSync::default();
            assert!(s.observe("A", false));
            s.begin_push(some("B"));
            for name in seen {
                assert!(!s.observe(name, false), "{seen:?}");
            }
            assert_eq!(s.finish_push(accepted), settled, "{seen:?}");
        }
    }

    #[test]
    fn rejected_push_allows_retry_and_does_not_apply_startup_name() {
        let mut s = TitleSync::default();
        s.begin_push(some("A"));
        assert!(!s.observe("old", true));
        assert_eq!(s.finish_push(false), None, "休眠中に付けた A を残す");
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
