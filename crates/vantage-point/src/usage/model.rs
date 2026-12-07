use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UsageEngine {
    Claude,
    Codex,
    Agy,
    Grok,
    Muse,
}

impl UsageEngine {
    pub const ALL: [UsageEngine; 5] =
        [Self::Claude, Self::Codex, Self::Agy, Self::Grok, Self::Muse];

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Grok => "grok",
            Self::Muse => "muse",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.name() == name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    #[default]
    Normal,
    Warning,
    Critical,
}

pub const WARNING_PCT: f32 = 80.0;
pub const CRITICAL_PCT: f32 = 95.0;

impl Severity {
    pub fn from_used_pct(used_pct: f32) -> Self {
        if used_pct >= CRITICAL_PCT {
            Self::Critical
        } else if used_pct >= WARNING_PCT {
            Self::Warning
        } else {
            Self::Normal
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageSource {
    Poll,
    Event,
    Cache,
    #[default]
    None,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageWindow {
    pub id: String,
    pub label: String,
    pub used_pct: f32,
    pub resets_at_ms: Option<u64>,
    pub severity: Severity,
    // model 別の部分枠を混ぜると、engine 全体の枠が使い切られたように見えてしまう。
    pub scope: Option<String>,
}

impl UsageWindow {
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        used_pct: f64,
        resets_at_ms: Option<u64>,
    ) -> Self {
        let used_pct = normalize_pct(used_pct);
        Self {
            id: id.into(),
            label: label.into(),
            used_pct,
            resets_at_ms,
            severity: Severity::from_used_pct(used_pct),
            scope: None,
        }
    }

    pub fn scoped(mut self, scope: impl Into<String>) -> Self {
        self.scope = Some(scope.into());
        self
    }
}

pub fn normalize_pct(used_pct: f64) -> f32 {
    if !used_pct.is_finite() {
        return 0.0;
    }
    let clamped = used_pct.clamp(0.0, 100.0);
    ((clamped * 10.0).round() / 10.0) as f32
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EngineUsage {
    pub engine: String,
    pub plan: Option<String>,
    pub tier: Option<String>,
    pub windows: Vec<UsageWindow>,
    pub fetched_at_ms: Option<u64>,
    pub source: UsageSource,
    pub error: Option<String>,
}

impl EngineUsage {
    pub fn empty(engine: UsageEngine) -> Self {
        Self {
            engine: engine.name().to_string(),
            plan: None,
            tier: None,
            windows: Vec::new(),
            fetched_at_ms: None,
            source: UsageSource::None,
            error: None,
        }
    }

    pub fn failed(engine: UsageEngine, error: impl Into<String>) -> Self {
        Self {
            error: Some(error.into()),
            ..Self::empty(engine)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageSnapshot {
    pub engines: Vec<EngineUsage>,
    pub updated_at_ms: u64,
}

impl Default for UsageSnapshot {
    fn default() -> Self {
        Self {
            engines: UsageEngine::ALL
                .into_iter()
                .map(EngineUsage::empty)
                .collect(),
            updated_at_ms: 0,
        }
    }
}

impl UsageSnapshot {
    pub fn engine(&self, engine: UsageEngine) -> Option<&EngineUsage> {
        self.engines.iter().find(|e| e.engine == engine.name())
    }

    pub fn put(&mut self, usage: EngineUsage) {
        match self.engines.iter_mut().find(|e| e.engine == usage.engine) {
            Some(slot) => *slot = usage,
            None => self.engines.push(usage),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn muse_is_a_known_usage_engine() {
        assert_eq!(
            UsageEngine::from_name("muse").map(UsageEngine::name),
            Some("muse")
        );
        assert_eq!(UsageSnapshot::default().engines.len(), 5);
    }

    #[test]
    fn snapshot_wire_shape_is_pinned() {
        let mut snapshot = UsageSnapshot::default();
        snapshot.put(EngineUsage {
            plan: Some("Ultra".into()),
            tier: Some("default_claude_max_20x".into()),
            windows: vec![
                UsageWindow::new("weekly", "weekly", 88.0, Some(1_795_654_799_983)),
                UsageWindow::new(
                    "model:fable",
                    "weekly · Fable",
                    100.0,
                    Some(1_795_654_799_983),
                )
                .scoped("Fable"),
            ],
            fetched_at_ms: Some(1_795_502_717_111),
            source: UsageSource::Cache,
            ..EngineUsage::empty(UsageEngine::Claude)
        });
        snapshot.put(EngineUsage {
            plan: Some("pro".into()),
            windows: vec![UsageWindow::new(
                "weekly",
                "weekly",
                95.0,
                Some(1_795_986_631_000),
            )],
            fetched_at_ms: Some(1_795_502_800_000),
            source: UsageSource::Event,
            ..EngineUsage::empty(UsageEngine::Codex)
        });
        snapshot.put(EngineUsage {
            windows: vec![UsageWindow::new(
                "gemini-5h",
                "Gemini · 5h",
                17.5,
                Some(1_795_474_554_000),
            )],
            fetched_at_ms: Some(1_795_502_800_000),
            source: UsageSource::Poll,
            ..EngineUsage::empty(UsageEngine::Agy)
        });
        snapshot.put(EngineUsage::failed(
            UsageEngine::Grok,
            "grok が見つかりません（未インストール）",
        ));
        snapshot.put(EngineUsage {
            plan: Some("Muse Code Everyday Usage".into()),
            windows: vec![
                UsageWindow::new("5h", "5h", 70.0, Some(1795792190000)),
                UsageWindow::new("weekly", "weekly", 23.0, Some(1795996800000)),
            ],
            fetched_at_ms: Some(1795775207653),
            source: UsageSource::Poll,
            ..EngineUsage::empty(UsageEngine::Muse)
        });
        snapshot.updated_at_ms = 1_795_502_800_001;

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/usage/testdata/snapshot_wire.json");
        let fixture: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(&snapshot).unwrap(), fixture);
    }
}
