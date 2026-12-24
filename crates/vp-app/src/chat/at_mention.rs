//! Chat Composer の `@` ファイル補完の純粋ロジック（語の抽出・置換・候補の管理）。
//!
//! 候補は engine（Claude CLI の `file_suggestions`）が絞り込んで並べたものをそのまま使う。
//! GPUI に依存しない data / calculations だけを置き、問い合わせと描画は `claude_control.rs` が担う。

use std::ops::Range;

use super::slash::move_selection;

/// ポップアップに並べる最大行数。
pub const MAX_VISIBLE_AT_ITEMS: usize = 12;

/// caret の位置で入力中の `@` の語。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtToken {
    /// 確定時に置き換える範囲（byte）。caret の後ろに続く語の残りも含む。
    pub range: Range<usize>,
    pub query: String,
}

/// caret の後ろにある、開いている `@"` の閉じ引用符の直後の位置。同じ行で、直前が空白でなく、直後が
/// 空白か行末の `"` だけを閉じとみなす（後ろの文の `"b"` を巻き込まない）。
fn closing_quote_end(text: &str, open: usize, caret: usize) -> Option<usize> {
    let line_end = text[caret..].find('\n').map_or(text.len(), |i| caret + i);
    let at = caret + text[caret..line_end].find('"')?;
    let closes = text[open..at]
        .chars()
        .next_back()
        .is_some_and(|c| !c.is_whitespace())
        && text[at + 1..]
            .chars()
            .next()
            .is_none_or(char::is_whitespace);
    closes.then_some(at + 1)
}

/// caret 直前の `@` の語を取り出す。`@` は文頭か空白の直後だけ（メールアドレスでは開かない）。
/// 空白を含む path は CLI と同じく `@"…"` と書く。閉じ引用符があればそこまで、無ければ空白までを置き換える。
#[must_use]
pub fn at_token(text: &str, caret: usize) -> Option<AtToken> {
    let before = text.get(..caret)?;
    let word_end = text[caret..]
        .find(char::is_whitespace)
        .map_or(text.len(), |i| caret + i);
    let starts_word = |at: usize| {
        text[..at]
            .chars()
            .next_back()
            .is_none_or(char::is_whitespace)
    };

    let line = before.rfind('\n').map_or(0, |i| i + 1);
    if let Some(start) = before[line..].rfind("@\"").map(|i| line + i)
        && starts_word(start)
        && !before[start + 2..].contains('"')
    {
        return Some(AtToken {
            range: start..closing_quote_end(text, start + 2, caret).unwrap_or(word_end),
            query: before[start + 2..].to_string(),
        });
    }
    let start = before
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(i, c)| i + c.len_utf8());
    let query = before[start..].strip_prefix('@')?;
    if query.starts_with('"') {
        return None;
    }
    Some(AtToken {
        range: start..word_end,
        query: query.to_string(),
    })
}

/// 候補を確定した時に、語と置き換える文字列と、それで `@` の入力が終わるか。
///
/// ディレクトリは語を閉じずに中へ進む。その候補がもう入力済みなら（= 同じ行をもう一度選んだ）、
/// ディレクトリ自体の指定として閉じる。
#[must_use]
pub fn completion_text(text: &str, token: &AtToken, path: &str) -> (String, bool) {
    let quoted = path.chars().any(char::is_whitespace);
    let open = if quoted { "@\"" } else { "@" };
    if path.ends_with('/') && token.query != path {
        return (format!("{open}{path}"), false);
    }
    let close = if quoted { "\"" } else { "" };
    let followed_by_space = text[token.range.end..].starts_with(char::is_whitespace);
    let gap = if followed_by_space { "" } else { " " };
    (format!("{open}{path}{close}{gap}"), true)
}

/// Chat ペイン 1 枚ぶんの `@` 補完の状態。
///
/// 問い合わせは同時に 1 つだけ。待つ間に進んだ打鍵は、応答の後に最後の語だけを問い合わせる。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AtMentionState {
    /// 直近に見た入力欄の文字列。caret だけの移動と編集を見分ける。
    text: String,
    token: Option<AtToken>,
    hits: Vec<String>,
    selected: usize,
    /// この `@` で文字を打ったか。書き終えた語へ caret を移しただけでは開かない。
    edited: bool,
    /// Esc か確定で終えた。この `@` を離れるまで開かない。
    dismissed: bool,
    in_flight: bool,
    /// `hits` / `note` が答えている語。
    answered: Option<String>,
    note: Option<String>,
}

impl AtMentionState {
    /// 今の語を反映し、engine に問い合わせるべき語があれば返す（返したら問い合わせ中になる）。
    pub fn sync(&mut self, text: &str, token: Option<AtToken>) -> Option<String> {
        let edited = self.text != text;
        let start = |t: &Option<AtToken>| t.as_ref().map(|t| t.range.start);
        if start(&token) != start(&self.token) {
            *self = Self {
                in_flight: self.in_flight,
                text: std::mem::take(&mut self.text),
                ..Self::default()
            };
        } else if token.as_ref().map(|t| &t.query) != self.token.as_ref().map(|t| &t.query) {
            self.selected = 0;
        }
        if edited {
            self.text = text.to_string();
            self.edited = true;
        }
        self.token = token;
        let query = &self.token.as_ref()?.query;
        if self.in_flight || !self.is_active() || self.answered.as_ref() == Some(query) {
            return None;
        }
        self.in_flight = true;
        Some(query.clone())
    }

    /// 問い合わせの応答。待つ間に語が進んでいても、次の応答までのつなぎとして見せる。
    /// `start` は問い合わせた語の位置。別の `@` へ移っていたら捨てる。
    pub fn finish(&mut self, start: usize, query: String, result: Result<Vec<String>, String>) {
        self.in_flight = false;
        if self.token.as_ref().map(|t| t.range.start) != Some(start) {
            return;
        }
        self.answered = Some(query);
        (self.hits, self.note) = match result {
            Ok(hits) => (hits, None),
            Err(e) => (Vec::new(), Some(e)),
        };
        self.selected = self.selected.min(self.visible().len().saturating_sub(1));
    }

    fn is_active(&self) -> bool {
        self.token.is_some() && self.edited && !self.dismissed
    }

    /// Esc: この `@` を離れるまで閉じる。画面に出ていた物を閉じたら `true`（まだ候補を待っている間でも、
    /// 後から届く候補で開かない）。
    pub fn dismiss(&mut self) -> bool {
        let shown = self.is_open() || self.note().is_some();
        self.dismissed = true;
        shown
    }

    /// 選べる候補が画面に出ているか（キーを奪ってよいか）。
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.is_active() && !self.hits.is_empty()
    }

    /// 出ている候補が今の語への答えか。打鍵に追いつくまでの間は、確定させない。
    #[must_use]
    pub fn is_current(&self) -> bool {
        self.answered.as_ref() == self.token.as_ref().map(|t| &t.query)
    }

    /// 候補を出せない理由（engine が眠っているなど）。
    #[must_use]
    pub fn note(&self) -> Option<&str> {
        self.note.as_deref().filter(|_| self.is_active())
    }

    #[must_use]
    pub fn token_start(&self) -> Option<usize> {
        self.token.as_ref().map(|t| t.range.start)
    }

    #[must_use]
    pub fn visible(&self) -> &[String] {
        &self.hits[..self.hits.len().min(MAX_VISIBLE_AT_ITEMS)]
    }

    #[must_use]
    pub fn hidden_count(&self) -> usize {
        self.hits.len() - self.visible().len()
    }

    #[must_use]
    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn move_by(&mut self, dir: isize) {
        self.selected = move_selection(self.selected, dir, self.visible().len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `|` を caret とみなす。
    fn token(marked: &str) -> Option<(String, String)> {
        let caret = marked.find('|').expect("caret");
        let text = marked.replacen('|', "", 1);
        at_token(&text, caret).map(|t| (text[t.range].to_string(), t.query))
    }

    fn some(range: &str, query: &str) -> Option<(String, String)> {
        Some((range.into(), query.into()))
    }

    #[test]
    fn token_opens_at_word_start_only() {
        assert_eq!(token("@|"), some("@", ""));
        assert_eq!(token("見て @src/ma|"), some("@src/ma", "src/ma"));
        assert_eq!(token("a\n@docs|"), some("@docs", "docs"));
        assert_eq!(token("　@全角|"), some("@全角", "全角"), "全角空白も区切り");
        assert_eq!(token("mako@example.com|"), None);
        assert_eq!(token("@src |"), None);
        assert_eq!(token("|@src"), None, "caret が `@` の前");
        assert_eq!(token("plain|"), None);
    }

    #[test]
    fn token_covers_the_rest_of_the_word_after_the_caret() {
        assert_eq!(token("@src/m|ain.rs を"), some("@src/main.rs", "src/m"));
        assert_eq!(token("@a| @b"), some("@a", "a"));
        assert_eq!(token("@a @b|"), some("@b", "b"));
    }

    #[test]
    fn quoted_token_may_contain_spaces_until_it_is_closed() {
        assert_eq!(token("@\"my di|"), some("@\"my di", "my di"));
        assert_eq!(token("@\"|"), some("@\"", ""));
        assert_eq!(token("@\"a b.md\"|"), None, "閉じたら終わり");
        assert_eq!(token("@\"a b.md\" @c|"), some("@c", "c"));
        assert_eq!(token("@\"a b|.md\" 続き"), some("@\"a b.md\"", "a b"));
        assert_eq!(
            token("@\"my| file.md\" 続き"),
            some("@\"my file.md\"", "my"),
            "閉じた引用符の中へ戻ったら全体を置き換える"
        );
        assert_eq!(token("@\"open\n次の行|"), None, "行をまたがない");
        assert_eq!(
            token("@\"a| と \"b\""),
            some("@\"a", "a"),
            "後ろの文を巻き込まない"
        );
    }

    #[test]
    fn caret_inside_a_multibyte_char_is_ignored() {
        assert_eq!(at_token("@日本", 2), None);
        assert_eq!(at_token("@a", 99), None);
    }

    fn accept(marked: &str, path: &str) -> String {
        let caret = marked.find('|').unwrap();
        let text = marked.replacen('|', "", 1);
        let t = at_token(&text, caret).unwrap();
        let (done, _) = completion_text(&text, &t, path);
        format!("{}{done}{}", &text[..t.range.start], &text[t.range.end..])
    }

    #[test]
    fn completion_closes_files_and_descends_into_directories() {
        assert_eq!(accept("見て @ma|", "src/main.rs"), "見て @src/main.rs ");
        assert_eq!(accept("@ma| を直す", "src/main.rs"), "@src/main.rs を直す");
        assert_eq!(
            accept("@メモ|", "docs/日本語 メモ.md"),
            "@\"docs/日本語 メモ.md\" "
        );
        assert_eq!(accept("@sr|", "src/"), "@src/");
        assert_eq!(accept("@src/|", "src/"), "@src/ ", "もう一度選ぶと確定");
        assert_eq!(accept("@\"my| file.md\"", "other.md"), "@other.md ");
        assert_eq!(accept("@my|", "my dir/"), "@\"my dir/");
        assert_eq!(accept("@\"my dir/|", "my dir/"), "@\"my dir/\" ");
    }

    fn at(start: usize, query: &str) -> Option<AtToken> {
        Some(AtToken {
            range: start..start + 1 + query.len(),
            query: query.into(),
        })
    }

    /// 語が変われば文字列も変わる、ふつうの打鍵。
    fn typed(st: &mut AtMentionState, token: Option<AtToken>) -> Option<String> {
        let text = token.as_ref().map_or_else(String::new, |t| {
            format!("{}@{}", " ".repeat(t.range.start), t.query)
        });
        st.sync(&text, token)
    }

    fn paths(names: &[&str]) -> Result<Vec<String>, String> {
        Ok(names.iter().map(|n| (*n).to_string()).collect())
    }

    #[test]
    fn typing_during_a_request_asks_only_for_the_latest_word() {
        let mut st = AtMentionState::default();
        assert_eq!(typed(&mut st, at(0, "")).as_deref(), Some(""));
        assert_eq!(typed(&mut st, at(0, "m")), None);
        assert_eq!(typed(&mut st, at(0, "mo")), None);
        assert!(!st.is_open());
        st.finish(0, String::new(), paths(&["a", "b"]));
        assert!(st.is_open(), "次の応答までのつなぎに見せる");
        assert_eq!(typed(&mut st, at(0, "mo")).as_deref(), Some("mo"));
        st.finish(0, "mo".into(), paths(&["model.rs"]));
        assert_eq!(st.visible(), ["model.rs"]);
        assert_eq!(typed(&mut st, at(0, "mo")), None, "同じ語を聞き直さない");
    }

    #[test]
    fn answer_for_an_abandoned_mention_is_dropped() {
        let mut st = AtMentionState::default();
        typed(&mut st, at(0, "a"));
        assert_eq!(typed(&mut st, None), None);
        st.finish(0, "a".into(), paths(&["a.rs"]));
        assert!(!st.is_open());
        assert_eq!(typed(&mut st, at(9, "b")).as_deref(), Some("b"));
        typed(&mut st, at(20, "c"));
        st.finish(9, "b".into(), paths(&["b.rs"]));
        assert!(!st.is_open(), "別の `@` に古い候補を出さない");
    }

    #[test]
    fn escape_lasts_until_the_mention_is_left() {
        let mut st = AtMentionState::default();
        typed(&mut st, at(0, "a"));
        st.finish(0, "a".into(), paths(&["a.rs"]));
        st.dismiss();
        assert!(!st.is_open());
        assert_eq!(typed(&mut st, at(0, "ab")), None);
        assert!(!st.is_open());
        typed(&mut st, None);
        assert_eq!(typed(&mut st, at(0, "ab")).as_deref(), Some("ab"));
    }

    #[test]
    fn selection_wraps_within_the_visible_rows_and_resets_on_typing() {
        let mut st = AtMentionState::default();
        typed(&mut st, at(0, ""));
        let many: Vec<String> = (0..15).map(|i| i.to_string()).collect();
        st.finish(0, String::new(), Ok(many));
        assert_eq!((st.visible().len(), st.hidden_count()), (12, 3));
        st.move_by(-1);
        assert_eq!(st.selected(), 11);
        st.move_by(1);
        assert_eq!(st.selected(), 0);
        st.move_by(1);
        typed(&mut st, at(0, "x"));
        assert_eq!(st.selected(), 0);
    }

    #[test]
    fn failure_shows_a_note_and_never_captures_keys() {
        let mut st = AtMentionState::default();
        typed(&mut st, at(0, "a"));
        st.finish(0, "a".into(), Err("眠っています".into()));
        assert!(!st.is_open());
        assert_eq!(st.note(), Some("眠っています"));
        assert_eq!(typed(&mut st, at(0, "a")), None, "同じ語で聞き続けない");
        assert_eq!(typed(&mut st, at(0, "ab")).as_deref(), Some("ab"));
        st.dismiss();
        assert_eq!(st.note(), None);
    }

    /// 確定後の描画（sync）まで通す。CLI は完全一致の語にも同じ path を返すので、放っておくと開き直す。
    #[test]
    fn finished_mention_does_not_reopen_and_steal_enter() {
        let text = "見て @ma を直す";
        let caret = text.find(" を").unwrap();
        let token = at_token(text, caret).unwrap();
        let start = token.range.start;
        let mut st = AtMentionState::default();
        st.sync(text, Some(token.clone()));
        st.finish(start, "ma".into(), paths(&["main.rs", "src/main.rs"]));
        let (done, closes) = completion_text(text, &token, "src/main.rs");
        assert!(closes);
        st.dismiss();
        let after = format!("{}{done}{}", &text[..start], &text[token.range.end..]);
        assert_eq!(st.sync(&after, at_token(&after, start + done.len())), None);
        assert!(!st.is_open());

        let dir = at_token("@src/ x", 5).unwrap();
        assert!(completion_text("@src/ x", &dir, "src/").1);
        assert!(!completion_text("@sr x", &at_token("@sr x", 3).unwrap(), "src/").1);
    }

    #[test]
    fn moving_the_caret_onto_a_written_mention_does_not_open() {
        let text = "@a.rs と";
        let mut st = AtMentionState::default();
        st.sync(text, None);
        assert_eq!(st.sync(text, at_token(text, 3)), None);
        assert!(!st.is_open());
        let edited = "@a.r と";
        assert_eq!(st.sync(edited, at_token(edited, 4)).as_deref(), Some("a.r"));
    }

    #[test]
    fn escape_while_waiting_keeps_the_late_answer_closed() {
        let mut st = AtMentionState::default();
        typed(&mut st, at(0, "a"));
        assert!(!st.dismiss(), "まだ何も出ていないのでキーは奪わない");
        st.finish(0, "a".into(), paths(&["a.rs"]));
        assert!(!st.is_open());
    }

    #[test]
    fn stale_rows_are_visible_but_not_current() {
        let mut st = AtMentionState::default();
        typed(&mut st, at(0, ""));
        st.finish(0, String::new(), paths(&["README.md"]));
        assert!(st.is_current());
        typed(&mut st, at(0, "mod"));
        assert!(st.is_open() && !st.is_current());
    }
}
