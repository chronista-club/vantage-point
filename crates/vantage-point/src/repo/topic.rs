use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TopicPath {
    segments: Vec<String>,
}

impl TopicPath {
    pub fn parse(s: &str) -> Self {
        let segments = s
            .split('/')
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
        Self { segments }
    }

    pub fn as_str(&self) -> String {
        self.segments.join("/")
    }

    pub fn capability(&self) -> Option<&str> {
        self.segments.get(1).map(|s| s.as_str())
    }

    pub fn category(&self) -> Option<&str> {
        self.segments.get(2).map(|s| s.as_str())
    }

    pub fn is_retained(&self) -> bool {
        matches!(self.category(), Some("state") | Some("command"))
    }

    pub fn matches(&self, pattern: &TopicPattern) -> bool {
        pattern.matches(self)
    }

    pub fn len(&self) -> usize {
        self.segments.len()
    }

    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    pub fn segments(&self) -> &[String] {
        &self.segments
    }
}

impl fmt::Display for TopicPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.segments.join("/"))
    }
}

impl From<&str> for TopicPath {
    fn from(s: &str) -> Self {
        Self::parse(s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    Literal(String),
    SingleWildcard,
    MultiWildcard,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicPattern {
    segments: Vec<Segment>,
}

impl TopicPattern {
    pub fn parse(s: &str) -> Self {
        let segments = s
            .split('/')
            .filter(|s| !s.is_empty())
            .map(|s| match s {
                "+" | "*" => Segment::SingleWildcard,
                "#" => Segment::MultiWildcard,
                _ => Segment::Literal(s.to_string()),
            })
            .collect();
        Self { segments }
    }

    pub fn matches(&self, topic: &TopicPath) -> bool {
        self.matches_recursive(&self.segments, &topic.segments)
    }

    fn matches_recursive(&self, pattern: &[Segment], topic: &[String]) -> bool {
        match (pattern.first(), topic.first()) {
            (None, None) => true,
            (Some(Segment::MultiWildcard), _) => true,
            (None, Some(_)) => false,
            (Some(_), None) => false,
            (Some(Segment::Literal(lit)), Some(seg)) => {
                lit == seg && self.matches_recursive(&pattern[1..], &topic[1..])
            }
            (Some(Segment::SingleWildcard), Some(_)) => {
                self.matches_recursive(&pattern[1..], &topic[1..])
            }
        }
    }

    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }
}

impl fmt::Display for TopicPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts: Vec<&str> = self
            .segments
            .iter()
            .map(|s| match s {
                Segment::Literal(lit) => lit.as_str(),
                Segment::SingleWildcard => "+",
                Segment::MultiWildcard => "#",
            })
            .collect();
        write!(f, "{}", parts.join("/"))
    }
}

impl From<&str> for TopicPattern {
    fn from(s: &str) -> Self {
        Self::parse(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_and_as_str_roundtrip() {
        let path = TopicPath::parse("repo/board/command/show");
        assert_eq!(path.as_str(), "repo/board/command/show");
        assert_eq!(path.len(), 4);
    }

    #[test]
    fn test_parse_empty() {
        let path = TopicPath::parse("");
        assert!(path.is_empty());
        assert_eq!(path.as_str(), "");
    }

    #[test]
    fn test_parse_with_leading_trailing_slashes() {
        let path = TopicPath::parse("/repo/debug/log/");
        assert_eq!(path.as_str(), "repo/debug/log");
        assert_eq!(path.len(), 3);
    }

    #[test]
    fn test_capability() {
        let path = TopicPath::parse("repo/board/command/show");
        assert_eq!(path.capability(), Some("board"));
    }

    #[test]
    fn test_category() {
        let path = TopicPath::parse("repo/conversation/event/chat-message");
        assert_eq!(path.category(), Some("event"));
    }

    #[test]
    fn test_capability_none_for_short_path() {
        let path = TopicPath::parse("repo");
        assert_eq!(path.capability(), None);
        assert_eq!(path.category(), None);
    }

    #[test]
    fn test_is_retained_state() {
        let path = TopicPath::parse("repo/terminal/state/ready");
        assert!(path.is_retained());
    }

    #[test]
    fn test_is_retained_command() {
        let path = TopicPath::parse("repo/board/command/show/lead");
        assert!(path.is_retained());
    }

    #[test]
    fn test_is_not_retained_event() {
        let path = TopicPath::parse("repo/conversation/event/chat-message");
        assert!(!path.is_retained());
    }

    #[test]
    fn test_is_not_retained_data() {
        let path = TopicPath::parse("repo/terminal/data/output");
        assert!(!path.is_retained());
    }

    #[test]
    fn test_display() {
        let path = TopicPath::parse("repo/debug/log");
        assert_eq!(format!("{}", path), "repo/debug/log");
    }

    #[test]
    fn test_from_str() {
        let path: TopicPath = "repo/debug/trace".into();
        assert_eq!(path.as_str(), "repo/debug/trace");
    }

    #[test]
    fn test_pattern_parse_literals() {
        let pattern = TopicPattern::parse("repo/board/command/show");
        assert_eq!(pattern.segments().len(), 4);
        assert!(matches!(&pattern.segments()[0], Segment::Literal(s) if s == "repo"));
        assert!(matches!(&pattern.segments()[3], Segment::Literal(s) if s == "show"));
    }

    #[test]
    fn test_pattern_parse_single_wildcard_plus() {
        let pattern = TopicPattern::parse("repo/+/state/#");
        assert_eq!(pattern.segments().len(), 4);
        assert!(matches!(pattern.segments()[1], Segment::SingleWildcard));
        assert!(matches!(pattern.segments()[3], Segment::MultiWildcard));
    }

    #[test]
    fn test_pattern_parse_star_alias() {
        let pattern = TopicPattern::parse("repo/board/command/*");
        assert_eq!(pattern.segments().len(), 4);
        assert!(matches!(pattern.segments()[3], Segment::SingleWildcard));
    }

    #[test]
    fn test_match_exact_literal() {
        let topic = TopicPath::parse("repo/board/command/show");
        let pattern = TopicPattern::parse("repo/board/command/show");
        assert!(topic.matches(&pattern));
    }

    #[test]
    fn test_no_match_different_literal() {
        let topic = TopicPath::parse("repo/board/command/show");
        let pattern = TopicPattern::parse("repo/board/command/clear");
        assert!(!topic.matches(&pattern));
    }

    #[test]
    fn test_match_single_wildcard() {
        let topic = TopicPath::parse("repo/board/command/show");
        let pattern = TopicPattern::parse("repo/board/command/+");
        assert!(topic.matches(&pattern));
    }

    #[test]
    fn test_match_star_as_single_wildcard() {
        let topic = TopicPath::parse("repo/board/command/show");
        let pattern = TopicPattern::parse("repo/board/command/*");
        assert!(topic.matches(&pattern));
    }

    #[test]
    fn test_single_wildcard_does_not_match_multiple() {
        let topic = TopicPath::parse("repo/board/command/show/lead");
        let pattern = TopicPattern::parse("repo/board/command/+");
        assert!(!topic.matches(&pattern));
    }

    #[test]
    fn test_match_multi_wildcard_zero_segments() {
        let topic = TopicPath::parse("repo/board/command");
        let pattern = TopicPattern::parse("repo/board/command/#");
        assert!(topic.matches(&pattern));
    }

    #[test]
    fn test_match_multi_wildcard_one_segment() {
        let topic = TopicPath::parse("repo/board/command/show");
        let pattern = TopicPattern::parse("repo/board/command/#");
        assert!(topic.matches(&pattern));
    }

    #[test]
    fn test_match_multi_wildcard_many_segments() {
        let topic = TopicPath::parse("repo/board/command/show/lead/extra");
        let pattern = TopicPattern::parse("repo/board/command/#");
        assert!(topic.matches(&pattern));
    }

    #[test]
    fn test_match_combined_wildcards() {
        let topic = TopicPath::parse("repo/conversation/state/session-list");
        let pattern = TopicPattern::parse("repo/+/state/#");
        assert!(topic.matches(&pattern));
    }

    #[test]
    fn test_no_match_too_short() {
        let topic = TopicPath::parse("repo/board");
        let pattern = TopicPattern::parse("repo/board/command/show");
        assert!(!topic.matches(&pattern));
    }

    #[test]
    fn test_match_all_with_hash() {
        let topic = TopicPath::parse("repo/debug/log");
        let pattern = TopicPattern::parse("#");
        assert!(topic.matches(&pattern));
    }

    #[test]
    fn test_match_all_events() {
        let pattern = TopicPattern::parse("repo/+/event/#");

        let chat = TopicPath::parse("repo/conversation/event/chat-message");
        let session = TopicPath::parse("repo/conversation/event/session-created");
        let command = TopicPath::parse("repo/board/command/show");

        assert!(chat.matches(&pattern));
        assert!(session.matches(&pattern));
        assert!(!command.matches(&pattern));
    }

    #[test]
    fn test_pattern_display() {
        let pattern = TopicPattern::parse("repo/+/state/#");
        assert_eq!(format!("{}", pattern), "repo/+/state/#");
    }

    #[test]
    fn test_pattern_from_str() {
        let pattern: TopicPattern = "repo/debug/#".into();
        let topic = TopicPath::parse("repo/debug/log");
        assert!(topic.matches(&pattern));
    }
}
