use std::path::PathBuf;

use anyhow::{Context, Result};
use club_kdl::{KdlDeserialize, KdlSerialize};

const LOG_LEVELS: [&str; 5] = ["trace", "debug", "info", "warn", "error"];

#[derive(Debug, Clone, Default, PartialEq, KdlDeserialize, KdlSerialize)]
#[kdl(document)]
pub struct SettingsFile {
    // EnvFilter は起動時に固定するため、ログ詳細度の変更には daemon の再起動が必要。
    #[kdl(child, name = "log-level", unwrap_arg)]
    pub log_level: Option<String>,

    #[kdl(child, name = "idle-timeout-minutes", unwrap_arg)]
    pub idle_timeout_minutes: Option<u64>,

    #[kdl(child, name = "default-lane")]
    pub default_lane: Option<DefaultLane>,

    #[kdl(child, name = "new-pane")]
    pub new_pane: Option<NewPane>,
}

pub const DEFAULT_IDLE_TIMEOUT_MINUTES: u64 = 5;

/// Rrail `+` メニューの候補と ⌘D（非 Mac は Ctrl+Shift+D）で即追加する枠。
///
/// 隠す枠だけを書く（blacklist）。未設定なら全枠が出て、将来 engine が増えても自動で出る。
/// `quick-pane` の省略は既定（shell · Console）、`quick-pane none` は「割り当てなし」。
#[derive(Debug, Clone, Default, PartialEq, KdlDeserialize, KdlSerialize)]
#[kdl(name = "new-pane")]
pub struct NewPane {
    #[kdl(child, name = "order")]
    pub order: Option<EngineOrder>,
    #[kdl(children)]
    pub hide: Vec<HidePane>,
    #[kdl(child, name = "quick-pane")]
    pub quick_pane: Option<QuickPaneNode>,
}

/// `+` メニューと設定の表の engine の並び（`order "agy" "claude" ...`）。
/// 書かれていない engine は既定順（list_agents()）で末尾に補う。
#[derive(Debug, Clone, Default, PartialEq, KdlDeserialize, KdlSerialize)]
#[kdl(name = "order")]
pub struct EngineOrder {
    #[kdl(arguments)]
    pub engines: Vec<String>,
}

// 手で書かれた値の欠けで settings.kdl 全体が既定に倒れないよう、property は全て Option で受ける。
#[derive(Debug, Clone, Default, PartialEq, KdlDeserialize, KdlSerialize)]
#[kdl(name = "hide")]
pub struct HidePane {
    #[kdl(property)]
    pub engine: Option<String>,
    #[kdl(property)]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, KdlDeserialize, KdlSerialize)]
#[kdl(name = "quick-pane")]
pub struct QuickPaneNode {
    /// `none` のときだけ使う（engine / mode を書かず「割り当てなし」を明示する）。
    /// ⚠️ `Option<String>` の argument は書き出しで `#null` になるので Vec で持つ（空なら何も書かない）。
    #[kdl(arguments)]
    pub value: Vec<String>,
    #[kdl(property)]
    pub engine: Option<String>,
    #[kdl(property)]
    pub mode: Option<String>,
}

pub const QUICK_PANE_NONE: &str = "none";

/// 1 つの枠 = engine × mode（`tui` = Console / `gui` = Chat）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PaneSlot {
    pub engine: String,
    pub mode: String,
}

/// daemon が解決した実効値。client は既定や能力表を複製しない。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct NewPaneEffective {
    /// 全 engine の並び（明示順 → 残りは既定順）。
    pub order: Vec<String>,
    pub hidden: Vec<PaneSlot>,
    /// `None` = 割り当てなし（⌘D を押しても何もしない）。
    pub quick: Option<PaneSlot>,
}

pub fn default_quick_pane() -> PaneSlot {
    PaneSlot {
        engine: "shell".into(),
        mode: "tui".into(),
    }
}

/// 選べる枠の一覧。源は `+` メニューと同じ `list_agents()`（vpcode は非公開、shell は Console のみ、bokka は Chat のみ）。
pub fn new_pane_slots() -> Vec<PaneSlot> {
    let mut out = Vec::new();
    for a in crate::repo::agents::list_agents() {
        let tui_capable = crate::conversation::EngineKind::from_agent(&a.name)
            .is_none_or(crate::conversation::EngineKind::tui_agent_capable);
        if tui_capable {
            out.push(PaneSlot {
                engine: a.name.clone(),
                mode: "tui".into(),
            });
        }
        if a.chat_capable {
            out.push(PaneSlot {
                engine: a.name,
                mode: "gui".into(),
            });
        }
    }
    out
}

pub fn default_engine_order() -> Vec<String> {
    crate::repo::agents::list_agents()
        .into_iter()
        .map(|a| a.name)
        .collect()
}

/// 明示順（未知・重複は落とす）→ 残りは既定順で末尾補完。将来 engine が増えても末尾に出る。
pub fn resolve_engine_order(explicit: &[String]) -> Vec<String> {
    let known = default_engine_order();
    let mut out: Vec<String> = Vec::new();
    for e in explicit.iter().map(|e| e.trim()) {
        if known.iter().any(|k| k == e) && !out.iter().any(|o| o == e) {
            out.push(e.to_string());
        }
    }
    for k in known {
        if !out.contains(&k) {
            out.push(k);
        }
    }
    out
}

pub fn validate_pane_slot(engine: &str, mode: &str) -> Result<PaneSlot, String> {
    let engine = engine.trim();
    let mode = mode.trim();
    if mode != "tui" && mode != "gui" {
        return Err(format!("mode が不正です: {mode:?}（tui | gui）"));
    }
    let agents = crate::repo::agents::list_agents();
    let Some(agent) = agents.iter().find(|a| a.name == engine) else {
        let known = agents
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(" | ");
        return Err(format!("engine が不正です: {engine:?}（{known}）"));
    };
    if mode == "gui" && !agent.chat_capable {
        return Err(format!("{engine} は Chat（gui）を持ちません"));
    }
    if mode == "tui"
        && crate::conversation::EngineKind::from_agent(engine)
            .is_some_and(|k| !k.tui_agent_capable())
    {
        return Err(format!("{engine} は Console（tui）を持ちません"));
    }
    Ok(PaneSlot {
        engine: engine.to_string(),
        mode: mode.to_string(),
    })
}

impl HidePane {
    pub fn of(slot: &PaneSlot) -> Self {
        Self {
            engine: Some(slot.engine.clone()),
            mode: Some(slot.mode.clone()),
        }
    }

    fn valid(&self) -> Option<PaneSlot> {
        validate_pane_slot(self.engine.as_deref()?, self.mode.as_deref()?).ok()
    }
}

impl QuickPaneNode {
    pub fn of(slot: &PaneSlot) -> Self {
        Self {
            value: Vec::new(),
            engine: Some(slot.engine.clone()),
            mode: Some(slot.mode.clone()),
        }
    }

    pub fn none() -> Self {
        Self {
            value: vec![QUICK_PANE_NONE.into()],
            engine: None,
            mode: None,
        }
    }

    /// `Some(None)` = 明示的に割り当てなし、`None` = 読めない（呼び手が既定に倒す）。
    fn resolve(&self) -> Option<Option<PaneSlot>> {
        if let (Some(engine), Some(mode)) = (self.engine.as_deref(), self.mode.as_deref()) {
            return validate_pane_slot(engine, mode).ok().map(Some);
        }
        let is_none = matches!(self.value.as_slice(), [v] if v.trim() == QUICK_PANE_NONE);
        is_none.then_some(None)
    }
}

impl NewPane {
    pub fn order_effective(&self) -> Vec<String> {
        resolve_engine_order(self.order.as_ref().map_or(&[][..], |o| &o.engines))
    }

    pub fn hidden_effective(&self) -> Vec<PaneSlot> {
        let mut out: Vec<PaneSlot> = Vec::new();
        for h in &self.hide {
            match h.valid() {
                Some(slot) if !out.contains(&slot) => out.push(slot),
                Some(_) => {}
                None => tracing::warn!("settings.kdl の new-pane.hide を無視（不正な枠）: {h:?}"),
            }
        }
        out
    }

    pub fn quick_effective(&self) -> Option<PaneSlot> {
        let Some(node) = &self.quick_pane else {
            return Some(default_quick_pane());
        };
        node.resolve().unwrap_or_else(|| {
            tracing::warn!(
                "settings.kdl の new-pane.quick-pane を既定に倒す（不正な枠）: {node:?}"
            );
            Some(default_quick_pane())
        })
    }
}

// model は UI に出さなくても、既存 settings.kdl・CLI・protocol との互換のため保持する。
#[derive(Debug, Clone, Default, PartialEq, KdlDeserialize, KdlSerialize)]
#[kdl(name = "default-lane")]
pub struct DefaultLane {
    #[kdl(property)]
    pub agent: Option<String>,
    #[kdl(property)]
    pub model: Option<String>,
}

pub const SELECTABLE_AGENTS: [&str; 4] = ["claude", "codex", "agy", "grok"];

pub const DEFAULT_AGENT: &str = "claude";

impl DefaultLane {
    pub fn agent_effective(&self) -> &str {
        self.agent
            .as_deref()
            .map(str::trim)
            .filter(|a| SELECTABLE_AGENTS.contains(a))
            .unwrap_or(DEFAULT_AGENT)
    }

    // agent を見ずに model を採用すると、別 engine の model 名を session に書いてしまう。
    pub fn model_effective(&self) -> Option<&str> {
        if !agent_accepts_model(self.agent_effective()) {
            return None;
        }
        self.model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .filter(|m| crate::lane::engine_model::is_valid_model(m))
    }
}

pub fn default_lane_agent() -> String {
    SettingsFile::load()
        .default_lane
        .unwrap_or_default()
        .agent_effective()
        .to_string()
}

pub fn default_lane_pair() -> (String, Option<String>) {
    let lane = SettingsFile::load().default_lane.unwrap_or_default();
    (
        lane.agent_effective().to_string(),
        lane.model_effective().map(str::to_string),
    )
}

pub fn agent_accepts_model(agent: &str) -> bool {
    crate::conversation::engine::EngineKind::from_agent(agent)
        .is_some_and(crate::conversation::engine::EngineKind::takes_model_intent)
}

pub fn settings_file_path() -> PathBuf {
    crate::config::config_dir().join("settings.kdl")
}

impl SettingsFile {
    pub fn load() -> Self {
        let path = settings_file_path();
        if !path.exists() {
            return Self::default();
        }
        match std::fs::read_to_string(&path) {
            Ok(s) => match Self::from_kdl(&s) {
                Ok(f) => f,
                Err(e) => {
                    tracing::warn!(
                        "settings.kdl のパースに失敗（既定で続行）: {} — {e}",
                        path.display()
                    );
                    Self::default()
                }
            },
            Err(e) => {
                tracing::warn!(
                    "settings.kdl の読み込みに失敗（既定で続行）: {} — {e}",
                    path.display()
                );
                Self::default()
            }
        }
    }

    pub fn from_kdl(s: &str) -> Result<Self> {
        if s.trim().is_empty() {
            return Ok(Self::default());
        }
        club_kdl::from_str(s).context("settings.kdl パース失敗")
    }

    pub fn to_kdl(&self) -> Result<String> {
        club_kdl::to_string_pretty(self).context("settings.kdl シリアライズ失敗")
    }

    // 不正な directive は全ログを止めうるため、EnvFilter に渡す前に検証する。
    pub fn log_level_valid(&self) -> Option<&str> {
        self.log_level
            .as_deref()
            .map(str::trim)
            .filter(|v| LOG_LEVELS.contains(&v.to_ascii_lowercase().as_str()))
    }

    pub fn idle_timeout_minutes_effective(&self) -> u64 {
        self.idle_timeout_minutes
            .filter(|m| *m > 0)
            .unwrap_or(DEFAULT_IDLE_TIMEOUT_MINUTES)
    }

    pub fn new_pane_effective(&self) -> NewPaneEffective {
        let np = self.new_pane.clone().unwrap_or_default();
        NewPaneEffective {
            order: np.order_effective(),
            hidden: np.hidden_effective(),
            quick: np.quick_effective(),
        }
    }

    /// `quick-pane` が書かれていない（= 組み込み既定の shell · Console）か。
    pub fn quick_pane_is_default(&self) -> bool {
        self.new_pane
            .as_ref()
            .is_none_or(|np| np.quick_pane.is_none())
    }

    #[cfg(test)]
    pub fn save(&self) -> Result<()> {
        Ok(())
    }

    #[cfg(not(test))]
    pub fn save(&self) -> Result<()> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};

        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

        let path = settings_file_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("config dir 作成失敗: {}", parent.display()))?;
        }
        let body = self.to_kdl()?;

        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("kdl.tmp{}.{seq}", std::process::id()));
        {
            let mut f = std::fs::File::create(&tmp)
                .with_context(|| format!("settings.kdl temp 作成失敗: {}", tmp.display()))?;
            f.write_all(HEADER.as_bytes())?;
            f.write_all(body.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &path)
            .with_context(|| format!("settings.kdl rename 失敗: {}", path.display()))?;
        tracing::info!("settings.kdl 保存: {}", path.display());
        Ok(())
    }
}

const HEADER: &str = "\
// VP の user 設定（好み）— VP が読み書きします。手で編集しても構いません。
//
// ここに置くのは「あなたに属する設定」です。マシン固有の環境（claude-cli-path /
// hub-addr）は config.kdl の担当で、キーは重複しません。
// 優先順位: 環境変数 > このファイル > 組み込み既定。
//
// log-level の変更の反映には daemon の再起動が要ります（vp daemon restart）。
// new-pane（Rrail の + メニューと ⌘D）は daemon 再起動なしで反映されます（GUI 設定からは即時、手編集・CLI からは + メニューは次回展開時、開いている GUI の ⌘D は次の health poll で追随）。
//
// new-pane の書き方（mode は tui = Console / gui = Chat）:
//   new-pane {
//       order agy claude shell            // 並び（書かなかった engine は既定順で後ろに続く）
//       hide engine=codex mode=gui        // + メニューから隠す枠（書かなければ全部出る）
//       quick-pane engine=shell mode=tui  // ⌘D で追加する枠。`quick-pane none` で割り当てなし
//   }

";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_or_missing_yields_default() {
        assert_eq!(SettingsFile::from_kdl("").unwrap(), SettingsFile::default());
        assert_eq!(
            SettingsFile::from_kdl("   \n  ").unwrap(),
            SettingsFile::default()
        );
    }

    #[test]
    fn log_level_roundtrips_through_kdl() {
        let f = SettingsFile {
            log_level: Some("debug".to_string()),
            ..Default::default()
        };
        let kdl = f.to_kdl().unwrap();
        assert!(kdl.contains("log-level"), "kdl: {kdl}");
        assert_eq!(SettingsFile::from_kdl(&kdl).unwrap(), f);
    }

    #[test]
    fn invalid_log_level_degrades_to_none() {
        let f = SettingsFile {
            log_level: Some("verbose".to_string()),
            ..Default::default()
        };
        assert_eq!(f.log_level_valid(), None);
    }

    #[test]
    fn log_level_is_case_insensitive() {
        let f = SettingsFile {
            log_level: Some("DEBUG".to_string()),
            ..Default::default()
        };
        assert_eq!(f.log_level_valid(), Some("DEBUG"));
    }

    #[test]
    fn log_level_trims_surrounding_whitespace() {
        let f = SettingsFile {
            log_level: Some("  info  ".to_string()),
            ..Default::default()
        };
        assert_eq!(f.log_level_valid(), Some("info"));
    }

    #[test]
    fn default_lane_falls_back_to_claude() {
        assert_eq!(DefaultLane::default().agent_effective(), "claude");
        let odd = DefaultLane {
            agent: Some("nonexistent".into()),
            model: None,
        };
        assert_eq!(odd.agent_effective(), "claude");
    }

    #[test]
    fn selectable_agents_are_claude_codex_agy_and_grok() {
        assert_eq!(SELECTABLE_AGENTS, ["claude", "codex", "agy", "grok"]);
        for a in SELECTABLE_AGENTS {
            let l = DefaultLane {
                agent: Some(a.into()),
                model: None,
            };
            assert_eq!(l.agent_effective(), a, "agent={a}");
        }
        for rejected in ["opencode", "vpcode", "nonexistent"] {
            let l = DefaultLane {
                agent: Some(rejected.into()),
                model: None,
            };
            assert_eq!(
                l.agent_effective(),
                "claude",
                "対象外 agent={rejected} は claude に fallback"
            );
        }
    }

    #[test]
    fn model_is_dropped_when_the_agent_cannot_take_one() {
        for agent in ["codex", "grok"] {
            let bad = DefaultLane {
                agent: Some(agent.into()),
                model: Some("claude-opus-5".into()),
            };
            assert_eq!(bad.agent_effective(), agent);
            assert_eq!(
                bad.model_effective(),
                None,
                "{agent} は model を受け付けないので落とす"
            );
        }
    }

    #[test]
    fn model_survives_for_an_agent_that_takes_one() {
        let good_claude = DefaultLane {
            agent: Some("claude".into()),
            model: Some("claude-opus-5".into()),
        };
        assert_eq!(good_claude.model_effective(), Some("claude-opus-5"));

        let good_agy = DefaultLane {
            agent: Some("agy".into()),
            model: Some("gemini-3-pro".into()),
        };
        assert_eq!(good_agy.model_effective(), Some("gemini-3-pro"));
    }

    #[test]
    fn malformed_model_is_dropped() {
        let injected = DefaultLane {
            agent: Some("claude".into()),
            model: Some("opus; rm -rf /".into()),
        };
        assert_eq!(injected.model_effective(), None);
    }

    #[test]
    fn default_lane_roundtrips_through_kdl() {
        let f = SettingsFile {
            default_lane: Some(DefaultLane {
                agent: Some("claude".into()),
                model: Some("claude-opus-5".into()),
            }),
            ..Default::default()
        };
        let kdl = f.to_kdl().unwrap();
        assert!(kdl.contains("default-lane"), "kdl: {kdl}");
        assert_eq!(SettingsFile::from_kdl(&kdl).unwrap(), f);
    }

    fn compat_sample() -> SettingsFile {
        SettingsFile {
            log_level: Some("debug".into()),
            idle_timeout_minutes: Some(7),
            default_lane: Some(DefaultLane {
                agent: Some("claude".into()),
                model: Some("claude-opus-5".into()),
            }),
            new_pane: None,
        }
    }

    fn slot(engine: &str, mode: &str) -> PaneSlot {
        PaneSlot {
            engine: engine.into(),
            mode: mode.into(),
        }
    }

    #[test]
    fn unset_new_pane_shows_every_slot_and_quick_adds_shell_console() {
        let eff = SettingsFile::default().new_pane_effective();
        assert!(eff.hidden.is_empty(), "未設定なら全 13 枠 ON");
        assert_eq!(eff.quick, Some(slot("shell", "tui")));
        assert!(SettingsFile::default().quick_pane_is_default());
    }

    #[test]
    fn new_pane_slots_cover_eight_engines_and_fourteen_slots() {
        let slots = new_pane_slots();
        assert_eq!(
            slots.len(),
            14,
            "shell は Console のみ・bokka は Chat のみ: {slots:?}"
        );
        assert!(slots.contains(&slot("shell", "tui")));
        assert!(!slots.contains(&slot("shell", "gui")));
        assert!(slots.contains(&slot("bokka", "gui")));
        assert!(!slots.contains(&slot("bokka", "tui")));
        assert!(
            !slots.iter().any(|s| s.engine == "vpcode"),
            "list_agents() で非公開の vpcode は対象外"
        );
    }

    #[test]
    fn explicit_none_is_distinct_from_unset_quick_pane() {
        let f = SettingsFile {
            new_pane: Some(NewPane {
                quick_pane: Some(QuickPaneNode::none()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(f.new_pane_effective().quick, None, "none = 割り当てなし");
        assert!(!f.quick_pane_is_default());
        let kdl = f.to_kdl().unwrap();
        assert_eq!(SettingsFile::from_kdl(&kdl).unwrap(), f, "kdl: {kdl}");
    }

    #[test]
    fn new_pane_roundtrips_through_kdl_in_a_hand_editable_shape() {
        let f = SettingsFile {
            new_pane: Some(NewPane {
                order: None,
                hide: vec![
                    HidePane::of(&slot("codex", "gui")),
                    HidePane::of(&slot("shell", "tui")),
                ],
                quick_pane: Some(QuickPaneNode::of(&slot("claude", "gui"))),
            }),
            ..Default::default()
        };
        let kdl = f.to_kdl().unwrap();
        assert!(kdl.contains("new-pane"), "kdl: {kdl}");
        assert!(kdl.contains("hide engine=codex mode=gui"), "kdl: {kdl}");
        assert!(
            kdl.contains("quick-pane engine=claude mode=gui"),
            "kdl: {kdl}"
        );
        assert_eq!(SettingsFile::from_kdl(&kdl).unwrap(), f);
        let eff = f.new_pane_effective();
        assert_eq!(eff.hidden, vec![slot("codex", "gui"), slot("shell", "tui")]);
        assert_eq!(eff.quick, Some(slot("claude", "gui")));
    }

    #[test]
    fn hand_written_new_pane_block_parses() {
        let f = SettingsFile::from_kdl(
            "new-pane {\n    hide engine=grok mode=tui\n    quick-pane none\n}\n",
        )
        .unwrap();
        let eff = f.new_pane_effective();
        assert_eq!(eff.hidden, vec![slot("grok", "tui")]);
        assert_eq!(eff.quick, None);
    }

    #[test]
    fn hand_edited_invalid_entries_degrade_without_losing_other_settings() {
        let f = SettingsFile::from_kdl(concat!(
            "log-level debug\n",
            "new-pane {\n",
            "    hide engine=nonexistent mode=tui\n",
            "    hide engine=shell mode=gui\n",
            "    hide engine=codex\n",
            "    hide engine=codex mode=gui\n",
            "    hide engine=codex mode=gui\n",
            "    quick-pane engine=shell mode=gui\n",
            "}\n",
        ))
        .unwrap();
        assert_eq!(f.log_level.as_deref(), Some("debug"));
        let eff = f.new_pane_effective();
        assert_eq!(eff.hidden, vec![slot("codex", "gui")], "不正・重複は落とす");
        assert_eq!(
            eff.quick,
            Some(slot("shell", "tui")),
            "不正な quick-pane は既定に倒す"
        );
    }

    #[test]
    fn engine_order_defaults_to_list_agents_and_fills_the_tail() {
        let default = SettingsFile::default().new_pane_effective().order;
        assert_eq!(
            default,
            vec![
                "claude", "codex", "grok", "opencode", "agy", "muse", "bokka", "shell"
            ]
        );
        let partial = resolve_engine_order(&[
            "shell".into(),
            "nonexistent".into(),
            "agy".into(),
            "shell".into(),
        ]);
        assert_eq!(
            partial,
            vec![
                "shell", "agy", "claude", "codex", "grok", "opencode", "muse", "bokka"
            ],
            "明示順 → 未知・重複は落とし → 残りは既定順で末尾補完"
        );
    }

    #[test]
    fn engine_order_roundtrips_through_kdl() {
        let f = SettingsFile {
            new_pane: Some(NewPane {
                order: Some(EngineOrder {
                    engines: vec!["agy".into(), "shell".into()],
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let kdl = f.to_kdl().unwrap();
        assert!(kdl.contains("order agy shell"), "kdl: {kdl}");
        assert_eq!(SettingsFile::from_kdl(&kdl).unwrap(), f);
        assert_eq!(
            SettingsFile::from_kdl("new-pane {\n    order \"muse\" \"claude\"\n}\n")
                .unwrap()
                .new_pane_effective()
                .order[..2],
            ["muse", "claude"]
        );
    }

    #[test]
    fn validate_pane_slot_rejects_unknown_engine_and_chat_on_shell() {
        assert_eq!(
            validate_pane_slot("claude", "gui"),
            Ok(slot("claude", "gui"))
        );
        assert_eq!(
            validate_pane_slot(" shell ", "tui"),
            Ok(slot("shell", "tui"))
        );
        let err = validate_pane_slot("shell", "gui").unwrap_err();
        assert!(err.contains("shell"), "err={err}");
        assert!(validate_pane_slot("nonexistent", "tui").is_err());
        assert!(validate_pane_slot("vpcode", "tui").is_err());
        assert!(validate_pane_slot("claude", "web").is_err());
    }

    // club-kdl 0.12.0 が書き出した互換性検証用の実物（HEADER より前）。
    const WRITTEN_BY_CLUB_KDL_012: &str = concat!(
        "log-level debug\n",
        "idle-timeout-minutes 7\n",
        "default-lane agent=claude model=claude-opus-5\n",
    );

    #[test]
    fn reads_settings_kdl_written_by_club_kdl_012() {
        assert_eq!(
            SettingsFile::from_kdl(&format!("{HEADER}{WRITTEN_BY_CLUB_KDL_012}")).unwrap(),
            compat_sample()
        );
    }

    #[test]
    fn settings_kdl_output_matches_club_kdl_012() {
        assert_eq!(compat_sample().to_kdl().unwrap(), WRITTEN_BY_CLUB_KDL_012);
    }

    #[test]
    fn agent_accepts_model_follows_the_engine_capability() {
        assert!(agent_accepts_model("claude"));
        assert!(
            !agent_accepts_model("codex"),
            "codex は model 単独指定を受け付けない"
        );
        assert!(agent_accepts_model("agy"), "agy は model 指定を受け付ける");
        assert!(
            !agent_accepts_model("grok"),
            "grok は engine 側で model を選択する"
        );
        assert!(!agent_accepts_model("nonexistent"));
    }

    #[test]
    fn all_known_levels_are_accepted() {
        for lv in LOG_LEVELS {
            let f = SettingsFile {
                log_level: Some(lv.to_string()),
                ..Default::default()
            };
            assert_eq!(f.log_level_valid(), Some(lv), "level={lv}");
        }
    }
}
