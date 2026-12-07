use std::collections::HashMap;

use crate::protocol::RepoMessage;

use super::topic::TopicPattern;

#[derive(Debug, Clone)]
struct RetainedEntry {
    message: RepoMessage,
}

#[derive(Debug)]
pub struct RetainedStore {
    store: HashMap<String, RetainedEntry>,
}

impl RetainedStore {
    pub fn new() -> Self {
        Self {
            store: HashMap::new(),
        }
    }

    pub fn set(&mut self, topic: &str, msg: RepoMessage) {
        self.store
            .insert(topic.to_string(), RetainedEntry { message: msg });
    }

    pub fn get(&self, topic: &str) -> Option<&RepoMessage> {
        self.store.get(topic).map(|e| &e.message)
    }

    pub fn get_matching(&self, pattern: &TopicPattern) -> Vec<(&str, &RepoMessage)> {
        use super::topic::TopicPath;

        self.store
            .iter()
            .filter(|(key, _)| {
                let path = TopicPath::parse(key);
                path.matches(pattern)
            })
            .map(|(key, entry)| (key.as_str(), &entry.message))
            .collect()
    }

    pub fn remove(&mut self, topic: &str) -> Option<RepoMessage> {
        self.store.remove(topic).map(|e| e.message)
    }

    pub fn clear(&mut self) {
        self.store.clear();
    }

    pub fn len(&self) -> usize {
        self.store.len()
    }

    pub fn is_empty(&self) -> bool {
        self.store.is_empty()
    }
}

impl Default for RetainedStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Content, RepoMessage};

    fn make_show(pane_id: &str, text: &str) -> RepoMessage {
        RepoMessage::Show {
            pane_id: pane_id.to_string(),
            content: Content::Markdown(text.to_string()),
            append: false,
            title: None,
            lane: None,
            scope: None,
        }
    }

    fn make_lanes(origin: Option<&str>) -> RepoMessage {
        RepoMessage::LanesSnapshot {
            lanes: vec![],
            origin: origin.map(str::to_string),
        }
    }

    #[test]
    fn test_new_store_is_empty() {
        let store = RetainedStore::new();
        assert!(store.is_empty());
        assert_eq!(store.len(), 0);
    }

    #[test]
    fn test_set_and_get() {
        let mut store = RetainedStore::new();
        let msg = make_show("main", "# Hello");
        store.set("repo/board/command/show/lead", msg);

        let retrieved = store.get("repo/board/command/show/lead");
        assert!(retrieved.is_some());
        match retrieved.unwrap() {
            RepoMessage::Show { pane_id, .. } => {
                assert_eq!(pane_id, "main");
            }
            _ => panic!("Show メッセージを期待"),
        }
    }

    #[test]
    fn test_set_overwrites() {
        let mut store = RetainedStore::new();
        store.set("repo/runtime/state/lanes", make_lanes(None));
        store.set("repo/runtime/state/lanes", make_lanes(Some("lead")));

        let msg = store.get("repo/runtime/state/lanes").unwrap();
        assert!(matches!(
            msg,
            RepoMessage::LanesSnapshot { origin: Some(o), .. } if o == "lead"
        ));
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn test_get_nonexistent() {
        let store = RetainedStore::new();
        assert!(store.get("repo/debug/log").is_none());
    }

    #[test]
    fn test_remove() {
        let mut store = RetainedStore::new();
        store.set("repo/runtime/state/lanes", make_lanes(None));
        assert_eq!(store.len(), 1);

        let removed = store.remove("repo/runtime/state/lanes");
        assert!(removed.is_some());
        assert!(store.is_empty());
    }

    #[test]
    fn test_remove_nonexistent() {
        let mut store = RetainedStore::new();
        let removed = store.remove("repo/debug/log");
        assert!(removed.is_none());
    }

    #[test]
    fn test_clear() {
        let mut store = RetainedStore::new();
        store.set("repo/runtime/state/lanes", make_lanes(None));
        store.set("repo/board/command/show/lead", make_show("main", "Hi"));
        assert_eq!(store.len(), 2);

        store.clear();
        assert!(store.is_empty());
    }

    #[test]
    fn test_get_matching_exact() {
        let mut store = RetainedStore::new();
        store.set("repo/board/command/show/lead", make_show("main", "A"));
        store.set("repo/board/command/show/side", make_show("side", "B"));
        store.set("repo/runtime/state/lanes", make_lanes(None));

        let pattern = TopicPattern::parse("repo/board/command/#");
        let results = store.get_matching(&pattern);
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn test_get_matching_single_wildcard() {
        let mut store = RetainedStore::new();
        store.set("repo/runtime/state/lanes", make_lanes(None));
        store.set(
            "repo/board/state/board/lane/lead",
            RepoMessage::BoardUpdated {
                scope: "lane".to_string(),
                lane: None,
                items: vec![],
                cursor: None,
            },
        );
        store.set("repo/board/command/show/lead", make_show("main", "X"));

        let pattern = TopicPattern::parse("repo/+/state/#");
        let results = store.get_matching(&pattern);
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn test_get_matching_no_results() {
        let mut store = RetainedStore::new();
        store.set("repo/runtime/state/lanes", make_lanes(None));

        let pattern = TopicPattern::parse("repo/debug/#");
        let results = store.get_matching(&pattern);
        assert!(results.is_empty());
    }

    #[test]
    fn test_default() {
        let store = RetainedStore::default();
        assert!(store.is_empty());
    }
}
