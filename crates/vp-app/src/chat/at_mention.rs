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

/// caret 直前の `@` の語を取り出す。`@` は文頭か空白の直後だけ（メールアドレスでは開かない）。
/// 空白を含む path は CLI と同じく `@"…"` と書き、閉じ引用符までを 1 語とする。
#[must_use]
pub fn at_token(text: &str, caret: usize) -> Option<AtToken> {
    let before = text.get(..caret)?;
    let word_end = |stop_after_quote: bool| {
        let mut end = caret;
        for c in text[caret..].chars() {
            if c.is_whitespace() {
                break;
            }
            end += c.len_utf8();
            if stop_after_quote && c == '"' {
                break;
            }
        }
        end
    };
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
            range: start..word_end(true),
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
        range: start..word_end(false),
        query: query.to_string(),
    })
}

/// 候補を確定した時に、語と置き換える文字列。
///
/// ディレクトリは語を閉じずに中へ進む。その候補がもう入力済みなら（= 同じ行をもう一度選んだ）、
/// ディレクトリ自体の指定として閉じる。
#[must_use]
pub fn completion_text(text: &str, token: &AtToken, path: &str) -> String {
    let quoted = path.chars().any(char::is_whitespace);
    let open = if quoted { "@\"" } else { "@" };
    if path.ends_with('/') && token.query != path {
        return format!("{open}{path}");
    }
    let close = if quoted { "\"" } else { "" };
    let followed_by_space = text[token.range.end..].starts_with(char::is_whitespace);
    let gap = if followed_by_space { "" } else { " " };
    format!("{open}{path}{close}{gap}")
}

/// Chat ペイン 1 枚ぶんの `@` 補完の状態。
///
/// 問い合わせは同時に 1 つだけ。待つ間に進んだ打鍵は、応答の後に最後の語だけを問い合わせる。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AtMentionState {
    token: Option<AtToken>,
    hits: Vec<String>,
    selected: usize,
    dismissed: bool,
    in_flight: bool,
    /// `hits` / `note` が答えている語。
    answered: Option<String>,
    note: Option<String>,
}

impl AtMentionState {
    /// 今の語を反映し、engine に問い合わせるべき語があれば返す（返したら問い合わせ中になる）。
    pub fn sync(&mut self, token: Option<AtToken>) -> Option<String> {
        let start = |t: &Option<AtToken>| t.as_ref().map(|t| t.range.start);
        if start(&token) != start(&self.token) {
            *self = Self {
                in_flight: self.in_flight,
                ..Self::default()
            };
        } else if token.as_ref().map(|t| &t.query) != self.token.as_ref().map(|t| &t.query) {
            self.selected = 0;
        }
        self.token = token;
        let query = &self.token.as_ref()?.query;
        if self.in_flight || self.dismissed || self.answered.as_ref() == Some(query) {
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

    /// Esc: この `@` を離れるまで閉じる。
    pub fn dismiss(&mut self) {
        self.dismissed = true;
    }

    /// 選べる候補が画面に出ているか（キーを奪ってよいか）。
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.token.is_some() && !self.dismissed && !self.hits.is_empty()
    }

    /// 候補を出せない理由（engine が眠っているなど）。
    #[must_use]
    pub fn note(&self) -> Option<&str> {
        self.note
            .as_deref()
            .filter(|_| self.token.is_some() && !self.dismissed)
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
        let done = completion_text(&text, &t, path);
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
        assert_eq!(accept("@my|", "my dir/"), "@\"my dir/");
        assert_eq!(accept("@\"my dir/|", "my dir/"), "@\"my dir/\" ");
    }

    fn at(start: usize, query: &str) -> Option<AtToken> {
        Some(AtToken {
            range: start..start + 1 + query.len(),
            query: query.into(),
        })
    }

    fn paths(names: &[&str]) -> Result<Vec<String>, String> {
        Ok(names.iter().map(|n| (*n).to_string()).collect())
    }

    #[test]
    fn typing_during_a_request_asks_only_for_the_latest_word() {
        let mut st = AtMentionState::default();
        assert_eq!(st.sync(at(0, "")).as_deref(), Some(""));
        assert_eq!(st.sync(at(0, "m")), None);
        assert_eq!(st.sync(at(0, "mo")), None);
        assert!(!st.is_open());
        st.finish(0, String::new(), paths(&["a", "b"]));
        assert!(st.is_open(), "次の応答までのつなぎに見せる");
        assert_eq!(st.sync(at(0, "mo")).as_deref(), Some("mo"));
        st.finish(0, "mo".into(), paths(&["model.rs"]));
        assert_eq!(st.visible(), ["model.rs"]);
        assert_eq!(st.sync(at(0, "mo")), None, "同じ語を聞き直さない");
    }

    #[test]
    fn answer_for_an_abandoned_mention_is_dropped() {
        let mut st = AtMentionState::default();
        st.sync(at(0, "a"));
        assert_eq!(st.sync(None), None);
        st.finish(0, "a".into(), paths(&["a.rs"]));
        assert!(!st.is_open());
        assert_eq!(st.sync(at(9, "b")).as_deref(), Some("b"));
        st.sync(at(20, "c"));
        st.finish(9, "b".into(), paths(&["b.rs"]));
        assert!(!st.is_open(), "別の `@` に古い候補を出さない");
    }

    #[test]
    fn escape_lasts_until_the_mention_is_left() {
        let mut st = AtMentionState::default();
        st.sync(at(0, "a"));
        st.finish(0, "a".into(), paths(&["a.rs"]));
        st.dismiss();
        assert!(!st.is_open());
        assert_eq!(st.sync(at(0, "ab")), None);
        assert!(!st.is_open());
        st.sync(None);
        assert_eq!(st.sync(at(0, "ab")).as_deref(), Some("ab"));
    }

    #[test]
    fn selection_wraps_within_the_visible_rows_and_resets_on_typing() {
        let mut st = AtMentionState::default();
        st.sync(at(0, ""));
        let many: Vec<String> = (0..15).map(|i| i.to_string()).collect();
        st.finish(0, String::new(), Ok(many));
        assert_eq!((st.visible().len(), st.hidden_count()), (12, 3));
        st.move_by(-1);
        assert_eq!(st.selected(), 11);
        st.move_by(1);
        assert_eq!(st.selected(), 0);
        st.move_by(1);
        st.sync(at(0, "x"));
        assert_eq!(st.selected(), 0);
    }

    #[test]
    fn failure_shows_a_note_and_never_captures_keys() {
        let mut st = AtMentionState::default();
        st.sync(at(0, "a"));
        st.finish(0, "a".into(), Err("眠っています".into()));
        assert!(!st.is_open());
        assert_eq!(st.note(), Some("眠っています"));
        assert_eq!(st.sync(at(0, "a")), None, "同じ語で聞き続けない");
        assert_eq!(st.sync(at(0, "ab")).as_deref(), Some("ab"));
        st.dismiss();
        assert_eq!(st.note(), None);
    }
}
