//! Chat Composer の先頭 `/` で開く Slash Commands 補完の純粋ロジック。
//!
//! 旧 WebView 実装（`webview/slash.ts`）の判断をそのまま Rust に移し、候補の出どころに
//! Hybrid フォールバックを足したもの:
//! - 第一候補は engine が `system/init` 等で通知した `slash_commands`（CLI 側で絞り込み済み）。
//! - Claude は CLI の一覧（引数の説明・別名つき）を daemon から取り、あればそれだけを使う。
//! - それらが空のときだけ、Rrail Skills タブと同じ FS スキャン結果（`AgentSkillsSnapshot`）を候補にする。
//!   live があるときのスキャン結果は、同名 command の説明を補うだけで候補は増やさない。
//!
//! GPUI に依存しない data / calculations だけを置き、UI とキー操作は `view.rs` が担う。

use std::collections::{HashMap, HashSet};

use super::model::head_line;
use crate::ui::agent_skills::AgentSkillsSnapshot;

/// ポップアップに並べる最大行数。これを超えた分は「ほか N 件」で示す。
pub const MAX_VISIBLE_SLASH_ITEMS: usize = 12;

/// 候補の説明文を 1 行にそろえるときの上限文字数（表示側でさらに truncate する）。
const MAX_DESCRIPTION_CHARS: usize = 160;

/// `agent_skills` が live command を混ぜるときの scope 名（`merge_live_slash_commands`）。
const LIVE_SESSION_SCOPE: &str = "live session";

/// 補完候補 1 件。`name` は先頭 `/` を含まない。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlashCommandCandidate {
    pub name: String,
    pub description: Option<String>,
    /// 引数の書き方（`[name]` など）。
    pub argument_hint: Option<String>,
    /// 別名。絞り込みに使い、確定時は `name` を入れる。
    pub aliases: Vec<String>,
}

/// daemon の `conversation_commands` の一覧を候補にする（CLI の並び順のまま）。
#[must_use]
pub fn parse_engine_commands(commands: &serde_json::Value) -> Vec<SlashCommandCandidate> {
    let mut seen = HashSet::new();
    commands
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let name = normalize_name(c["name"].as_str()?);
            if name.is_empty() || !seen.insert(name.to_ascii_lowercase()) {
                return None;
            }
            Some(SlashCommandCandidate {
                name: name.to_string(),
                description: c["description"].as_str().and_then(one_line),
                argument_hint: c["argument_hint"].as_str().and_then(one_line),
                aliases: c["aliases"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| a.as_str().map(|a| normalize_name(a).to_string()))
                    .collect(),
            })
        })
        .collect()
}

/// 補完の絞り込み語（`/` 抜き）。行頭の `/` でしか開かず、空白（改行含む）が来たら引数なので閉じる。
#[must_use]
pub fn slash_query(text: &str) -> Option<&str> {
    let rest = text.strip_prefix('/')?;
    if rest.chars().any(char::is_whitespace) {
        return None;
    }
    Some(rest)
}

/// コマンド名の正規化（前後の空白と先頭の `/` を落とす）。
fn normalize_name(raw: &str) -> &str {
    raw.trim().trim_start_matches('/')
}

/// 説明文を 1 行に正規化する。空なら `None`。
fn one_line(desc: &str) -> Option<String> {
    let line = head_line(desc, MAX_DESCRIPTION_CHARS);
    (!line.is_empty()).then_some(line)
}

/// 候補リストを組み立てる。
///
/// - `live_slash_commands` が（正規化後に）1 件以上あればそれだけが正本。説明は
///   `live_command_docs` から引き、無ければ `fallback_skills` の同名 skill の説明で補う
///   （候補自体は増やさない）。
/// - 空のときだけ `fallback_skills`（shell 以外）の skills から組み立てる。
/// - どちらも名前は正規化し、空を除き、ASCII 大文字小文字を無視して重複を除く（初出順）。
#[must_use]
pub fn resolve_slash_candidates(
    live_slash_commands: &[String],
    live_command_docs: &HashMap<String, String>,
    fallback_skills: Option<&AgentSkillsSnapshot>,
) -> Vec<SlashCommandCandidate> {
    let fallback = fallback_skills.filter(|snap| !snap.is_shell);
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    // live の有無はスキャン要否（`needs_fallback_scan`）と同じ述語で判定する。
    if has_live_slash_commands(live_slash_commands) {
        for raw in live_slash_commands {
            let norm = normalize_name(raw);
            if norm.is_empty() || !seen.insert(norm.to_ascii_lowercase()) {
                continue;
            }
            // raw → norm → `/norm` の順に、空でない説明を探す（空の値で探索を止めない）。
            let doc = [raw.as_str(), norm, &format!("/{norm}")]
                .into_iter()
                .find_map(|k| live_command_docs.get(k).and_then(|d| one_line(d)))
                .or_else(|| {
                    fallback?
                        .skills
                        .iter()
                        .find(|s| normalize_name(&s.name).eq_ignore_ascii_case(norm))
                        .and_then(|s| s.description.as_deref())
                        .and_then(one_line)
                });
            out.push(SlashCommandCandidate {
                name: norm.to_string(),
                description: doc,
                ..Default::default()
            });
        }
        return out;
    }

    let Some(snapshot) = fallback else {
        return out;
    };
    // Rrail の結果には、スキャン時点の live command（scope `live session`）が混ざる。
    // live が空になった今それを出すと古い候補になるので、FS 由来の skill だけを使う。
    for skill in snapshot
        .skills
        .iter()
        .filter(|s| s.scope_label != LIVE_SESSION_SCOPE)
    {
        let norm = normalize_name(&skill.name);
        if norm.is_empty() || !seen.insert(norm.to_ascii_lowercase()) {
            continue;
        }
        out.push(SlashCommandCandidate {
            name: norm.to_string(),
            description: skill.description.as_deref().and_then(one_line),
            ..Default::default()
        });
    }
    out
}

/// VP 自身が受け持つ組み込み command の名前（engine へは送らず composer で処理する）。
pub const VP_RENAME_COMMAND: &str = "rename";

/// VP 組み込み command の候補。engine の候補より先に並べ、同名の engine 候補は隠す
/// （送信時に VP が横取りするので、engine 側の説明を出すと挙動と食い違う）。
fn vp_builtin_slash_candidates() -> Vec<SlashCommandCandidate> {
    vec![SlashCommandCandidate {
        name: VP_RENAME_COMMAND.to_string(),
        description: Some("現在のセッション名を変更（空でリセット）".to_string()),
        ..Default::default()
    }]
}

/// Composer に出す候補 = VP 組み込み + engine の一覧（重複は組み込みが勝つ）。
/// `engine_commands` が空の時だけ [`resolve_slash_candidates`] に倒す。
#[must_use]
pub fn resolve_composer_slash_candidates(
    engine_commands: &[SlashCommandCandidate],
    live_slash_commands: &[String],
    live_command_docs: &HashMap<String, String>,
    fallback_skills: Option<&AgentSkillsSnapshot>,
) -> Vec<SlashCommandCandidate> {
    let mut out = vp_builtin_slash_candidates();
    let builtin: HashSet<String> = out.iter().map(|c| c.name.to_ascii_lowercase()).collect();
    let engine = if engine_commands.is_empty() {
        resolve_slash_candidates(live_slash_commands, live_command_docs, fallback_skills)
    } else {
        engine_commands.to_vec()
    };
    out.extend(
        engine
            .into_iter()
            .filter(|c| !builtin.contains(&c.name.to_ascii_lowercase())),
    );
    out
}

/// 送信文が `/rename` なら、保存する名前を返す（`Some(None)` は既定名に戻す）。
/// 引数なし・`--clear`・`""` は解除。`/rename` 以外（`/renamex` など）は None。
#[must_use]
pub fn parse_rename_command(text: &str) -> Option<Option<String>> {
    // 候補の重複除去と同じく ASCII の大文字小文字を区別しない（`/Rename` を engine へ流さない）。
    let body = text.trim().strip_prefix('/')?;
    let head = body.get(..VP_RENAME_COMMAND.len())?;
    if !head.eq_ignore_ascii_case(VP_RENAME_COMMAND) {
        return None;
    }
    let rest = &body[VP_RENAME_COMMAND.len()..];
    if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
        return None;
    }
    let arg = rest.trim();
    Some(match arg {
        "" | "--clear" | "\"\"" | "''" => None,
        _ => Some(arg.to_string()),
    })
}

/// 絞り込み語に近い順に並べ替える。
///
/// rank 0 = 名前の前方一致、1 = 別名か `plugin:skill` の `:` の後ろの前方一致、2 = 名前の部分一致。
/// 同順位は短い順（1 打目で長い `plugin:skill` が組み込みを追い越さないように）、最後に辞書順。
#[must_use]
pub fn filter_slash_commands(
    all: &[SlashCommandCandidate],
    query: &str,
) -> Vec<SlashCommandCandidate> {
    if query.is_empty() {
        return all.to_vec();
    }
    let q = query.to_lowercase();
    let rank = |c: &SlashCommandCandidate| -> Option<u8> {
        let n = c.name.to_lowercase();
        let tail = n.split_once(':').map_or(n.as_str(), |(_, t)| t);
        if n.starts_with(&q) {
            Some(0)
        } else if tail.starts_with(&q) || c.aliases.iter().any(|a| a.to_lowercase().starts_with(&q))
        {
            Some(1)
        } else if n.contains(&q) {
            Some(2)
        } else {
            None
        }
    };
    let mut ranked: Vec<(u8, &SlashCommandCandidate)> =
        all.iter().filter_map(|c| rank(c).map(|r| (r, c))).collect();
    ranked.sort_by(|(ra, a), (rb, b)| {
        (ra, a.name.len(), a.name.as_str()).cmp(&(rb, b.name.len(), b.name.as_str()))
    });
    ranked.into_iter().map(|(_, c)| c.clone()).collect()
}

/// 選択の移動。端は巻く（行き止まりを作らない）。`len` は画面に出ている件数を渡す。
#[must_use]
pub fn move_selection(at: usize, dir: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let len_i = len as isize;
    let at_i = (at % len) as isize;
    (at_i + dir).rem_euclid(len_i) as usize
}

/// 確定後の入力欄の文字列。末尾に空白を足す（無いと次の打鍵が絞り込みに食われ、引数を打てない）。
#[must_use]
pub fn apply_completion(name: &str) -> String {
    format!("/{} ", normalize_name(name))
}

/// live の候補が（正規化後に）1 件以上あるか。フォールバックの要否は必ずこれで判定する。
#[must_use]
pub fn has_live_slash_commands(live_slash_commands: &[String]) -> bool {
    live_slash_commands
        .iter()
        .any(|c| !normalize_name(c).is_empty())
}

/// 画面に出す件数。
#[must_use]
pub fn visible_len(hits_len: usize) -> usize {
    hits_len.min(MAX_VISIBLE_SLASH_ITEMS)
}

/// Chat ペイン 1 枚ぶんの補完 UI 状態（選択行と、Esc で閉じた時の語）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SlashPaneState {
    pub selected: usize,
    pub dismissed_query: Option<String>,
}

impl SlashPaneState {
    /// 絞り込み語が変わった。選択は先頭に戻し、Esc で閉じた語と違えば閉鎖を解く。
    pub fn on_query_changed(&mut self, query: Option<&str>) {
        self.selected = 0;
        if self.dismissed_query.as_deref() != query {
            self.dismissed_query = None;
        }
    }

    /// その語で Esc 閉鎖中か。
    #[must_use]
    pub fn is_dismissed(&self, query: &str) -> bool {
        self.dismissed_query.as_deref() == Some(query)
    }

    /// 状態として何も持っていない（map から消してよい）か。
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.selected == 0 && self.dismissed_query.is_none()
    }
}

/// 候補が live に無い engine 向けの FS スキャン結果（`(lane, session)` ごと）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashFallbackCache {
    /// spawn_blocking でスキャン中（二重起動しない印）。
    Scanning { agent: String },
    /// スキャン済み。agent が変わったら捨ててやり直す。
    Ready {
        agent: String,
        snapshot: AgentSkillsSnapshot,
    },
}

impl SlashFallbackCache {
    #[must_use]
    pub fn agent(&self) -> &str {
        match self {
            Self::Scanning { agent } | Self::Ready { agent, .. } => agent,
        }
    }

    #[must_use]
    pub fn snapshot_for(&self, agent: &str) -> Option<&AgentSkillsSnapshot> {
        match self {
            Self::Ready { agent: a, snapshot } if a == agent => Some(snapshot),
            _ => None,
        }
    }
}

/// フォールバックのスキャンを起こすべきか（live が空・`/` で開いている・shell でない・未スキャン）。
#[must_use]
pub fn needs_fallback_scan(
    live_slash_commands: &[String],
    query_open: bool,
    agent: &str,
    cache: Option<&SlashFallbackCache>,
) -> bool {
    if !query_open || agent.is_empty() || agent == "shell" {
        return false;
    }
    if has_live_slash_commands(live_slash_commands) {
        return false;
    }
    cache.is_none_or(|c| c.agent() != agent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::agent_skills::DiscoveredSkill;

    fn cands(names: &[&str]) -> Vec<SlashCommandCandidate> {
        names
            .iter()
            .map(|n| SlashCommandCandidate {
                name: (*n).to_string(),
                ..Default::default()
            })
            .collect()
    }

    fn names(v: &[SlashCommandCandidate]) -> Vec<&str> {
        v.iter().map(|c| c.name.as_str()).collect()
    }

    fn skill(name: &str, desc: Option<&str>) -> DiscoveredSkill {
        DiscoveredSkill {
            name: name.to_string(),
            plugin: None,
            scope_label: "user".to_string(),
            description: desc.map(str::to_string),
            skill_md_path: None,
        }
    }

    fn snapshot(is_shell: bool, skills: Vec<DiscoveredSkill>) -> AgentSkillsSnapshot {
        AgentSkillsSnapshot {
            agent: if is_shell { "shell" } else { "claude" }.to_string(),
            is_shell,
            plugins: Vec::new(),
            skills,
            scanned_at_label: String::new(),
        }
    }

    // --- slash_query ---

    #[test]
    fn query_opens_on_leading_slash_with_empty_word() {
        assert_eq!(slash_query("/"), Some(""));
    }

    #[test]
    fn query_is_the_typed_word() {
        assert_eq!(slash_query("/gitn"), Some("gitn"));
    }

    #[test]
    fn query_does_not_open_for_paths_urls_or_leading_space() {
        assert_eq!(slash_query("src/sidebar/form.ts を読んで"), None);
        assert_eq!(slash_query("https://example.com/x"), None);
        assert_eq!(slash_query(" /compact"), None);
    }

    #[test]
    fn query_closes_on_whitespace_argument() {
        assert_eq!(slash_query("/fix-issue "), None);
        assert_eq!(slash_query("/fix-issue 123 high"), None);
    }

    #[test]
    fn query_closes_on_newline() {
        assert_eq!(slash_query("/compact\nそのあと続き"), None);
    }

    #[test]
    fn query_empty_text_does_not_open() {
        assert_eq!(slash_query(""), None);
    }

    // --- filter_slash_commands ---

    const ALL: [&str; 5] = [
        "clear",
        "compact",
        "code-review",
        "chronista-style:codeflow",
        "gitnexus-guide",
    ];

    #[test]
    fn filter_empty_query_keeps_all_in_original_order() {
        let all = cands(&ALL);
        assert_eq!(filter_slash_commands(&all, ""), all);
    }

    #[test]
    fn filter_prefix_match_comes_first() {
        let all = cands(&ALL);
        assert_eq!(filter_slash_commands(&all, "c")[0].name, "clear");
    }

    #[test]
    fn filter_same_rank_shorter_first() {
        let all = cands(&ALL);
        assert_eq!(
            names(&filter_slash_commands(&all, "c")),
            vec![
                "clear",
                "compact",
                "code-review",
                "chronista-style:codeflow"
            ]
        );
    }

    #[test]
    fn filter_plugin_skill_matches_after_colon() {
        let all = cands(&ALL);
        assert_eq!(
            names(&filter_slash_commands(&all, "codeflow")),
            vec!["chronista-style:codeflow"]
        );
    }

    #[test]
    fn filter_tail_prefix_ranks_before_substring() {
        let all = cands(&["xcodeflowx", "chronista-style:codeflow"]);
        assert_eq!(
            names(&filter_slash_commands(&all, "codeflow")),
            vec!["chronista-style:codeflow", "xcodeflowx"]
        );
    }

    #[test]
    fn filter_substring_match_is_included() {
        let all = cands(&ALL);
        assert_eq!(
            names(&filter_slash_commands(&all, "review")),
            vec!["code-review"]
        );
    }

    #[test]
    fn filter_is_case_insensitive() {
        let all = cands(&ALL);
        assert_eq!(
            names(&filter_slash_commands(&all, "COMPACT")),
            vec!["compact"]
        );
    }

    #[test]
    fn filter_no_match_is_empty() {
        let all = cands(&ALL);
        assert!(filter_slash_commands(&all, "zzz").is_empty());
    }

    // --- move_selection ---

    #[test]
    fn move_down_and_up() {
        assert_eq!(move_selection(0, 1, 3), 1);
        assert_eq!(move_selection(1, -1, 3), 0);
    }

    #[test]
    fn move_wraps_at_both_ends() {
        assert_eq!(move_selection(2, 1, 3), 0);
        assert_eq!(move_selection(0, -1, 3), 2);
    }

    #[test]
    fn move_with_zero_items_is_zero() {
        assert_eq!(move_selection(0, 1, 0), 0);
        assert_eq!(move_selection(5, -1, 0), 0);
    }

    #[test]
    fn move_from_out_of_range_index_stays_in_range() {
        // 候補が減って選択が範囲外に残っていても、画面内に戻る。
        assert!(move_selection(20, 1, 3) < 3);
    }

    #[test]
    fn visible_len_caps_at_max() {
        assert_eq!(visible_len(3), 3);
        assert_eq!(visible_len(40), MAX_VISIBLE_SLASH_ITEMS);
    }

    // --- apply_completion ---

    #[test]
    fn completion_appends_trailing_space_and_closes_popup() {
        assert_eq!(apply_completion("fix-issue"), "/fix-issue ");
        assert_eq!(slash_query(&apply_completion("fix-issue")), None);
    }

    #[test]
    fn completion_normalizes_leading_slash() {
        assert_eq!(apply_completion(" /compact "), "/compact ");
    }

    // --- VP 組み込み（/rename） ---

    #[test]
    fn composer_candidates_always_lead_with_rename_and_hide_engine_duplicate() {
        let live = vec!["/compact".to_string(), "/Rename".to_string()];
        let got = resolve_composer_slash_candidates(&[], &live, &HashMap::new(), None);
        assert_eq!(names(&got), vec!["rename", "compact"]);
        assert_eq!(
            got[0].description.as_deref(),
            Some("現在のセッション名を変更（空でリセット）")
        );
        // engine の候補が無くても出る
        let none = resolve_composer_slash_candidates(&[], &[], &HashMap::new(), None);
        assert_eq!(names(&none), vec!["rename"]);
    }

    #[test]
    fn engine_commands_replace_every_other_source() {
        let engine = parse_engine_commands(&serde_json::json!([
            {"name": "clear", "description": "Start over", "argument_hint": "[name]", "aliases": ["reset", "new"]},
            {"name": "/rename"},
            {"name": "CLEAR"},
            {"description": "no name"}
        ]));
        assert_eq!(names(&engine), ["clear", "rename"]);
        let snap = snapshot(false, vec![skill("scanned", None)]);
        let live = ["from-init".to_string()];
        let got = resolve_composer_slash_candidates(&engine, &live, &HashMap::new(), Some(&snap));
        assert_eq!(names(&got), ["rename", "clear"]);
        assert_eq!(got[1].argument_hint.as_deref(), Some("[name]"));
        let fallback = resolve_composer_slash_candidates(&[], &[], &HashMap::new(), Some(&snap));
        assert_eq!(names(&fallback), ["rename", "scanned"]);
    }

    #[test]
    fn alias_finds_the_command_after_names_that_match() {
        let all = parse_engine_commands(&serde_json::json!([
            {"name": "clear", "aliases": ["reset", "new"]},
            {"name": "news"}
        ]));
        assert_eq!(
            names(&filter_slash_commands(&all, "new")),
            ["news", "clear"]
        );
        assert_eq!(names(&filter_slash_commands(&all, "res")), ["clear"]);
    }

    #[test]
    fn parse_rename_command_sets_clears_and_ignores_others() {
        assert_eq!(
            parse_rename_command("/rename 設計の相談"),
            Some(Some("設計の相談".into()))
        );
        assert_eq!(
            parse_rename_command("  /rename   a b  "),
            Some(Some("a b".into()))
        );
        assert_eq!(parse_rename_command("/rename"), Some(None));
        assert_eq!(parse_rename_command("/rename --clear"), Some(None));
        assert_eq!(parse_rename_command("/rename \"\""), Some(None));
        assert_eq!(
            parse_rename_command("/Rename 名前"),
            Some(Some("名前".into()))
        );
        assert_eq!(parse_rename_command("/ren"), None);
        assert_eq!(parse_rename_command("/日本語の名前"), None);
        assert_eq!(parse_rename_command("/renamex"), None);
        assert_eq!(parse_rename_command("rename x"), None);
        assert_eq!(parse_rename_command("/compact"), None);
    }

    // --- resolve_slash_candidates（Hybrid フォールバック） ---

    #[test]
    fn resolve_prefers_live_commands_over_fallback() {
        let live = vec!["/compact".to_string(), "clear".to_string()];
        let snap = snapshot(false, vec![skill("codeflow", Some("dev"))]);
        let got = resolve_slash_candidates(&live, &HashMap::new(), Some(&snap));
        assert_eq!(names(&got), vec!["compact", "clear"]);
    }

    #[test]
    fn resolve_live_description_from_docs_by_raw_norm_or_slash_key() {
        let live = vec!["/a".to_string(), "b".to_string(), "c".to_string()];
        let mut docs = HashMap::new();
        docs.insert("/a".to_string(), "A doc\n二行目".to_string());
        docs.insert("b".to_string(), "  B doc  ".to_string());
        docs.insert("/c".to_string(), "C doc".to_string());
        let got = resolve_slash_candidates(&live, &docs, None);
        assert_eq!(got[0].description.as_deref(), Some("A doc"));
        assert_eq!(got[1].description.as_deref(), Some("B doc"));
        assert_eq!(got[2].description.as_deref(), Some("C doc"));
    }

    #[test]
    fn resolve_live_blank_raw_doc_falls_through_to_other_keys() {
        let live = vec!["/a".to_string()];
        let mut docs = HashMap::new();
        docs.insert("/a".to_string(), "  ".to_string());
        docs.insert("a".to_string(), "A doc".to_string());
        let got = resolve_slash_candidates(&live, &docs, None);
        assert_eq!(got[0].description.as_deref(), Some("A doc"));
    }

    #[test]
    fn has_live_ignores_blank_entries() {
        assert!(!has_live_slash_commands(&[]));
        assert!(!has_live_slash_commands(&[
            "/".to_string(),
            "  ".to_string()
        ]));
        assert!(has_live_slash_commands(&["/compact".to_string()]));
    }

    #[test]
    fn resolve_live_empty_doc_is_none() {
        let live = vec!["a".to_string()];
        let mut docs = HashMap::new();
        docs.insert("a".to_string(), "   ".to_string());
        let got = resolve_slash_candidates(&live, &docs, None);
        assert_eq!(got[0].description, None);
    }

    #[test]
    fn resolve_live_borrows_fallback_description_without_adding_candidates() {
        let live = vec!["codeflow".to_string()];
        let snap = snapshot(
            false,
            vec![skill("CodeFlow", Some("開発を起動")), skill("other", None)],
        );
        let got = resolve_slash_candidates(&live, &HashMap::new(), Some(&snap));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].description.as_deref(), Some("開発を起動"));
    }

    #[test]
    fn resolve_live_dedups_case_insensitively_and_drops_empty() {
        let live = vec![
            "/Compact".to_string(),
            "compact".to_string(),
            " / ".to_string(),
            String::new(),
            "clear".to_string(),
        ];
        let got = resolve_slash_candidates(&live, &HashMap::new(), None);
        assert_eq!(names(&got), vec!["Compact", "clear"]);
    }

    #[test]
    fn resolve_falls_back_to_skills_when_live_is_empty() {
        let live = vec!["  ".to_string(), "/".to_string()];
        let snap = snapshot(
            false,
            vec![
                skill("codeflow", Some("dev\nmore")),
                skill("CODEFLOW", None),
                skill("tdd", None),
            ],
        );
        let got = resolve_slash_candidates(&live, &HashMap::new(), Some(&snap));
        assert_eq!(names(&got), vec!["codeflow", "tdd"]);
        assert_eq!(got[0].description.as_deref(), Some("dev"));
        assert_eq!(got[1].description, None);
    }

    #[test]
    fn resolve_fallback_skips_stale_live_session_entries() {
        let mut stale = skill("old-live", None);
        stale.scope_label = "live session".to_string();
        let snap = snapshot(false, vec![stale, skill("tdd", None)]);
        let got = resolve_slash_candidates(&[], &HashMap::new(), Some(&snap));
        assert_eq!(names(&got), vec!["tdd"]);
    }

    #[test]
    fn resolve_ignores_shell_snapshot() {
        let snap = snapshot(true, vec![skill("codeflow", None)]);
        assert!(resolve_slash_candidates(&[], &HashMap::new(), Some(&snap)).is_empty());
    }

    #[test]
    fn resolve_nothing_is_empty() {
        assert!(resolve_slash_candidates(&[], &HashMap::new(), None).is_empty());
    }

    // --- SlashPaneState ---

    #[test]
    fn pane_state_query_change_resets_selection() {
        let mut st = SlashPaneState {
            selected: 4,
            dismissed_query: None,
        };
        st.on_query_changed(Some("co"));
        assert_eq!(st.selected, 0);
    }

    #[test]
    fn pane_state_dismiss_is_cleared_by_a_different_query() {
        let mut st = SlashPaneState {
            selected: 0,
            dismissed_query: Some("co".to_string()),
        };
        assert!(st.is_dismissed("co"));
        st.on_query_changed(Some("com"));
        assert!(!st.is_dismissed("co"));
        assert!(st.is_default());
    }

    #[test]
    fn pane_state_dismiss_survives_same_query() {
        let mut st = SlashPaneState {
            selected: 2,
            dismissed_query: Some("co".to_string()),
        };
        st.on_query_changed(Some("co"));
        assert!(st.is_dismissed("co"));
    }

    #[test]
    fn pane_state_dismiss_is_cleared_when_popup_closes() {
        let mut st = SlashPaneState {
            selected: 0,
            dismissed_query: Some(String::new()),
        };
        st.on_query_changed(None);
        assert!(st.is_default());
    }

    // --- needs_fallback_scan / SlashFallbackCache ---

    #[test]
    fn scan_needed_only_when_live_empty_open_and_not_shell() {
        assert!(needs_fallback_scan(&[], true, "codex", None));
        assert!(!needs_fallback_scan(&[], false, "codex", None));
        assert!(!needs_fallback_scan(&[], true, "shell", None));
        assert!(!needs_fallback_scan(&[], true, "", None));
        assert!(!needs_fallback_scan(
            &["compact".to_string()],
            true,
            "claude",
            None
        ));
        assert!(needs_fallback_scan(&["/".to_string()], true, "codex", None));
    }

    #[test]
    fn scan_not_repeated_for_same_agent_but_redone_for_new_agent() {
        let scanning = SlashFallbackCache::Scanning {
            agent: "codex".to_string(),
        };
        assert!(!needs_fallback_scan(&[], true, "codex", Some(&scanning)));
        assert!(needs_fallback_scan(&[], true, "grok", Some(&scanning)));
        let ready = SlashFallbackCache::Ready {
            agent: "codex".to_string(),
            snapshot: snapshot(false, Vec::new()),
        };
        assert!(!needs_fallback_scan(&[], true, "codex", Some(&ready)));
        assert!(ready.snapshot_for("codex").is_some());
        assert!(ready.snapshot_for("grok").is_none());
        assert!(scanning.snapshot_for("codex").is_none());
    }
}
