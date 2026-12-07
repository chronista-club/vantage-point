// model は引用符なしで shell に埋め込まれるため、空白・metacharacter・先頭の - を受け付けない。
pub use agent_chat_protocol::is_valid_model;

pub fn resolve_default(explicit: Option<&str>, config_default: Option<&str>) -> Option<String> {
    explicit
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .or(config_default)
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_default_prefers_explicit_then_falls_back() {
        assert_eq!(
            resolve_default(Some("claude-sonnet-5"), Some("claude-opus-4-8")),
            Some("claude-sonnet-5".to_string())
        );
        assert_eq!(
            resolve_default(None, Some("claude-opus-4-8")),
            Some("claude-opus-4-8".to_string())
        );
        assert_eq!(resolve_default(None, None), None);
        assert_eq!(resolve_default(Some("   "), None), None);
        assert_eq!(
            resolve_default(Some("   "), Some("claude-opus-4-8")),
            Some("claude-opus-4-8".to_string())
        );
        assert_eq!(
            resolve_default(Some(""), Some("claude-opus-4-8")),
            Some("claude-opus-4-8".to_string())
        );
        assert_eq!(
            resolve_default(Some(" claude-fable-5-1 "), Some("claude-opus-4-8")),
            Some("claude-fable-5-1".to_string())
        );
    }

    #[test]
    fn rejects_garbage() {
        assert!(is_valid_model("claude-opus-4-8"));
        assert!(is_valid_model("claude-haiku-4-5-20251001"));
        assert!(!is_valid_model("opus --dangerous"));
        assert!(!is_valid_model(""));
        assert!(!is_valid_model("--resume"));
        assert!(!is_valid_model("-x"));
        assert!(!is_valid_model("op us;rm -rf"));
    }

    #[test]
    fn accepts_namespaced_ids_but_still_blocks_shell_metachars() {
        for id in [
            "openai/gpt-oss-20b",
            "qwen/qwen3-coder-30b",
            "qwen/qwen2.5-coder-14b",
        ] {
            assert!(is_valid_model(id), "namespaced id を弾いている: {id}");
        }
        assert!(!is_valid_model("a/b c"), "空白 = 単語分割");
        assert!(!is_valid_model("a/*"), "glob");
        assert!(!is_valid_model("a/$(id)"), "コマンド置換");
        assert!(!is_valid_model("a/`id`"), "backtick");
        assert!(!is_valid_model("~/x"), "先頭 ~ = home 展開");
        assert!(!is_valid_model("/a; rm -rf /"), "; = コマンド区切り");
    }
}
