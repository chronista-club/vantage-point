//! Repo の Creo Atlas 所属リスト（Multi-Atlas、先頭 = Primary）の正規化と編集 — calculation のみ。
//!
//! 所属は `.vp.kdl` の `creo { atlas }`（[`crate::manifest::RepoManifest::creo_atlases`]）と、VP ローカルの
//! `repos.kdl` の `atlas="a,b"`（カンマ区切り）の 2 か所に書ける。daemon / Unison / sidebar IPC / DB は
//! ローカル設定を `Option<String>` の運び形のまま往復させるので、リストの解釈はこの module に集める。
//!
//! - 先頭が **Primary**（Actions の自動スコープ・Creo 連携先など、単一 Atlas を要する文脈が使う）
//! - 前後の空白は落とし、空要素は捨て、大小文字を無視して重複を除く（先に書いた方が残る）
//! - Atlas 指定（ID・表示名・path slug）にカンマは使えない（運び形の区切りと衝突するため）

/// `repos.kdl` の `atlas` 属性・IPC の運び形でリストを区切る文字。
pub const ATLAS_LIST_SEPARATOR: char = ',';

/// Atlas 指定の列を正規化する（trim・空要素除去・大小文字を無視した重複除去、先勝ち）。
#[must_use]
pub fn normalize_atlas_list<I, S>(items: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let spec = item.as_ref().trim();
        if spec.is_empty() || contains_atlas(&out, spec) {
            continue;
        }
        out.push(spec.to_string());
    }
    out
}

/// 運び形（`"creo-memories, plugins"`）をリストへ読む。空・空白・区切りだけなら空リスト。
#[must_use]
pub fn parse_atlas_list(raw: &str) -> Vec<String> {
    normalize_atlas_list(raw.split(ATLAS_LIST_SEPARATOR))
}

/// リストを運び形へ戻す（正規化してから `,` で連結。空なら空文字）。
#[must_use]
pub fn join_atlas_list<S: AsRef<str>>(list: &[S]) -> String {
    let sep = ATLAS_LIST_SEPARATOR.to_string();
    normalize_atlas_list(list).join(&sep)
}

/// リストに `spec` が（大小文字・前後空白を無視して）含まれるか。
#[must_use]
pub fn contains_atlas<S: AsRef<str>>(list: &[S], spec: &str) -> bool {
    let needle = spec.trim();
    list.iter()
        .any(|s| s.as_ref().trim().eq_ignore_ascii_case(needle))
}

/// 末尾に追加する（既にあれば位置を変えない）。
#[must_use]
pub fn with_atlas_added<S: AsRef<str>>(list: &[S], spec: &str) -> Vec<String> {
    let mut out = normalize_atlas_list(list);
    let spec = spec.trim();
    if !spec.is_empty() && !contains_atlas(&out, spec) {
        out.push(spec.to_string());
    }
    out
}

/// 取り除く（大小文字を無視）。Primary を外せば次の要素が Primary に繰り上がる。
#[must_use]
pub fn with_atlas_removed<S: AsRef<str>>(list: &[S], spec: &str) -> Vec<String> {
    let needle = spec.trim();
    normalize_atlas_list(list)
        .into_iter()
        .filter(|s| !s.eq_ignore_ascii_case(needle))
        .collect()
}

/// 先頭（Primary）へ昇格する。無ければ先頭に足す。
#[must_use]
pub fn with_atlas_primary<S: AsRef<str>>(list: &[S], spec: &str) -> Vec<String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return normalize_atlas_list(list);
    }
    let existing = list
        .iter()
        .map(|s| s.as_ref().trim())
        .find(|s| s.eq_ignore_ascii_case(spec))
        .unwrap_or(spec)
        .to_string();
    let mut out = vec![existing.clone()];
    out.extend(with_atlas_removed(list, &existing));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_trims_drops_empty_and_dedups_case_insensitively_first_wins() {
        assert_eq!(
            normalize_atlas_list([" Creo ", "", "plugins", "creo", "  ", "PLUGINS", "vp"]),
            vec!["Creo", "plugins", "vp"]
        );
        assert!(normalize_atlas_list(Vec::<String>::new()).is_empty());
    }

    #[test]
    fn parse_and_join_round_trip_the_carry_form() {
        assert_eq!(
            parse_atlas_list(" creo-memories , plugins,,Creo-Memories "),
            vec!["creo-memories", "plugins"]
        );
        // 旧データ（単一指定）は 1 要素のリストとしてそのまま読める
        assert_eq!(parse_atlas_list("vantage-point"), vec!["vantage-point"]);
        assert!(parse_atlas_list("").is_empty());
        assert!(parse_atlas_list(" , ,").is_empty());
        assert_eq!(join_atlas_list(&["a", " b ", "A"]), "a,b");
        assert_eq!(join_atlas_list::<&str>(&[]), "");
        let list = vec!["creo".to_string(), "plugins".to_string()];
        assert_eq!(parse_atlas_list(&join_atlas_list(&list)), list);
    }

    #[test]
    fn add_appends_once() {
        assert_eq!(
            with_atlas_added(&["creo"], "plugins"),
            vec!["creo", "plugins"]
        );
        assert_eq!(
            with_atlas_added(&["creo", "plugins"], "PLUGINS"),
            vec!["creo", "plugins"]
        );
        assert_eq!(with_atlas_added(&["creo"], "  "), vec!["creo"]);
        assert_eq!(with_atlas_added::<&str>(&[], "creo"), vec!["creo"]);
    }

    #[test]
    fn remove_promotes_the_next_entry_to_primary() {
        assert_eq!(
            with_atlas_removed(&["creo", "plugins"], "CREO"),
            vec!["plugins"]
        );
        assert_eq!(with_atlas_removed(&["creo"], "creo"), Vec::<String>::new());
        assert_eq!(with_atlas_removed(&["creo"], "missing"), vec!["creo"]);
    }

    #[test]
    fn primary_moves_to_front_keeping_original_spelling_or_inserts() {
        assert_eq!(
            with_atlas_primary(&["creo", "Plugins", "vp"], "plugins"),
            vec!["Plugins", "creo", "vp"]
        );
        assert_eq!(
            with_atlas_primary(&["creo"], "plugins"),
            vec!["plugins", "creo"]
        );
        assert_eq!(with_atlas_primary(&["creo"], "creo"), vec!["creo"]);
        assert_eq!(with_atlas_primary(&["creo"], " "), vec!["creo"]);
    }

    #[test]
    fn contains_ignores_case_and_whitespace() {
        assert!(contains_atlas(&["Creo"], " creo "));
        assert!(!contains_atlas(&["creo"], "plugins"));
    }
}
