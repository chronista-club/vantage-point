//! engine usage meter の vp-app 側（daemon の `vantage_point::usage::model` の手写し）。
//! `severity` / `source` は文字列で受ける（daemon が値を増やしても decode で落ちない）。epoch ms は ts-rs で bigint にしない。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct UsageSnapshot {
    #[serde(default)]
    pub engines: Vec<EngineUsage>,
    #[serde(default)]
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct EngineUsage {
    pub engine: String,
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub windows: Vec<UsageWindow>,
    #[serde(default)]
    pub fetched_at_ms: Option<u64>,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct UsageWindow {
    pub id: String,
    pub label: String,
    pub used_pct: f32,
    #[serde(default)]
    pub resets_at_ms: Option<u64>,
    #[serde(default)]
    pub severity: String,
    #[serde(default)]
    pub scope: Option<String>,
}

pub fn short_name(engine: &str) -> &str {
    match engine {
        "claude" => "CC",
        "codex" => "Cdx",
        "agy" => "Gem",
        "grok" => "Grk",
        "muse" => "Muse",
        other => other,
    }
}

pub fn display_name(engine: &str) -> &str {
    match engine {
        "claude" => "Claude",
        "codex" => "Codex",
        "agy" => "Gemini (agy)",
        "grok" => "Grok",
        "muse" => "Muse",
        other => other,
    }
}

/// 同率は先に並んでいる方 — webview の `summaryWindow` と同じ規則でないと tray と MachineStrip で別の窓を出す。
pub fn summary_window(usage: &EngineUsage) -> Option<&UsageWindow> {
    let worst = |scoped: bool| {
        first_max(
            usage.windows.iter().filter(|w| w.scope.is_some() == scoped),
            |w| w.used_pct,
        )
    };
    worst(false).or_else(|| worst(true))
}

/// 最大値のうち最初の 1 つ（`Iterator::max_by` は同率で最後を返すので使わない）。
fn first_max<T>(items: impl Iterator<Item = T>, key: impl Fn(&T) -> f32) -> Option<T> {
    items.fold(None, |best, item| match best {
        Some(b) if key(&b) >= key(&item) => Some(b),
        _ => Some(item),
    })
}

fn pct_text(used_pct: f32) -> String {
    format!("{}", used_pct.round() as i64)
}

pub(crate) const USAGE_ENGINES: [&str; 5] = ["claude", "codex", "agy", "grok", "muse"];
type UsageRow<'a> = (&'a str, Option<&'a EngineUsage>);

/// 使用率は engine 単位。Chat と Console の両方を隠したときだけ外す。
/// 未取得の行はトレイの取得案内に使い、Bottom Edge は取得済みの行だけ描く。
pub(crate) fn usage_rows<'a>(
    snapshot: &'a UsageSnapshot,
    prefs: Option<&crate::pane::NewPanePrefs>,
) -> Vec<UsageRow<'a>> {
    let mut rows: Vec<_> = snapshot
        .engines
        .iter()
        .map(|e| (e.engine.as_str(), Some(e)))
        .collect();
    for engine in USAGE_ENGINES {
        if !rows.iter().any(|r| r.0 == engine) {
            rows.push((engine, None));
        }
    }
    if let Some(prefs) = prefs {
        rows.retain(|(engine, _)| {
            !["gui", "tui"].iter().all(|mode| {
                prefs
                    .hidden
                    .iter()
                    .any(|slot| slot.engine == *engine && slot.mode == *mode)
            })
        });
        rows.sort_by_key(|(engine, _)| {
            prefs
                .order
                .iter()
                .position(|e| e == engine)
                .unwrap_or(usize::MAX)
        });
    }
    rows
}

pub(crate) fn visible_title(rows: &[UsageRow<'_>]) -> String {
    title_for(rows.iter().filter_map(|r| r.1)).unwrap_or_default()
}

pub fn tray_title(snapshot: &UsageSnapshot) -> Option<String> {
    title_for(snapshot.engines.iter())
}

fn title_for<'a>(engines: impl Iterator<Item = &'a EngineUsage>) -> Option<String> {
    first_max(
        engines.filter_map(|e| summary_window(e).map(|w| (e, w))),
        |(_, w)| w.used_pct,
    )
    .map(|(e, w)| format!("{} {}%", short_name(&e.engine), pct_text(w.used_pct)))
}

pub fn format_reset_at(resets_at_ms: u64, offset: chrono::FixedOffset) -> Option<String> {
    let at = chrono::DateTime::from_timestamp_millis(i64::try_from(resets_at_ms).ok()?)?;
    Some(at.with_timezone(&offset).format("%m/%d %H:%M").to_string())
}

pub fn tray_line(usage: &EngineUsage, offset: chrono::FixedOffset) -> String {
    let name = display_name(&usage.engine);
    match summary_window(usage) {
        Some(w) => {
            let reset = w
                .resets_at_ms
                .and_then(|ms| format_reset_at(ms, offset))
                .map(|t| format!(" · resets {t}"))
                .unwrap_or_default();
            format!("{name} — {}% {}{reset}", pct_text(w.used_pct), w.label)
        }
        None => match usage.error.as_deref() {
            Some(error) => format!("{name} — {}", truncate(error, 40)),
            None => format!("{name} — (Refresh で取得)"),
        },
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_visibility_follows_order_and_hides_only_both_modes() {
        let snapshot = UsageSnapshot {
            engines: vec![
                engine("claude", vec![window("a", 60., None)]),
                engine("codex", vec![window("a", 60., None)]),
                engine("muse", vec![window("a", 99., None)]),
            ],
            ..Default::default()
        };
        let mut prefs: crate::pane::NewPanePrefs = serde_json::from_value(serde_json::json!({
            "order":["shell","codex","codex","muse","claude"],
            "hidden":[
                {"engine":"muse","mode":"gui"},
                {"engine":"muse","mode":"tui"},
                {"engine":"codex","mode":"tui"},
                {"engine":"claude","mode":"gui"}
            ]
        }))
        .unwrap();
        let rows = usage_rows(&snapshot, Some(&prefs));
        assert_eq!(
            rows.iter().map(|r| r.0).collect::<Vec<_>>(),
            ["codex", "claude", "agy", "grok"]
        );
        assert_eq!(
            rows.iter()
                .filter_map(|r| r.1)
                .map(|e| e.engine.as_str())
                .collect::<Vec<_>>(),
            ["codex", "claude"]
        );
        assert_eq!(visible_title(&rows), "Cdx 60%");
        prefs.hidden.remove(0);
        assert_eq!(
            visible_title(&usage_rows(&snapshot, Some(&prefs))),
            "Muse 99%"
        );
        assert_eq!(visible_title(&usage_rows(&snapshot, None)), "Muse 99%");
    }

    #[test]
    fn usage_visibility_clears_title_and_placeholders_when_all_hidden() {
        let snapshot = UsageSnapshot {
            engines: vec![engine("muse", vec![window("a", 99., None)])],
            ..Default::default()
        };
        let mut prefs = crate::pane::NewPanePrefs::default();
        for engine in ["claude", "codex", "agy", "grok", "muse"] {
            for mode in ["tui", "gui"] {
                prefs.hidden.push(crate::pane::PaneSlot {
                    engine: engine.into(),
                    mode: mode.into(),
                });
            }
        }
        let rows = usage_rows(&snapshot, Some(&prefs));
        assert!(rows.is_empty());
        assert_eq!(visible_title(&rows), "");
        assert!(usage_rows(&UsageSnapshot::default(), Some(&prefs)).is_empty());
    }

    #[test]
    fn muse_uses_its_display_name() {
        assert_eq!(short_name("muse"), "Muse");
        assert_eq!(display_name("muse"), "Muse");
    }

    fn window(id: &str, pct: f32, scope: Option<&str>) -> UsageWindow {
        UsageWindow {
            id: id.into(),
            label: id.into(),
            used_pct: pct,
            resets_at_ms: None,
            severity: "normal".into(),
            scope: scope.map(str::to_string),
        }
    }

    fn engine(name: &str, windows: Vec<UsageWindow>) -> EngineUsage {
        EngineUsage {
            engine: name.into(),
            windows,
            source: "poll".into(),
            ..Default::default()
        }
    }

    fn jst() -> chrono::FixedOffset {
        chrono::FixedOffset::east_opt(9 * 3600).unwrap()
    }

    #[test]
    fn decodes_daemon_snapshot_json() {
        let json = serde_json::json!({
            "engines": [{
                "engine": "claude",
                "plan": "Ultra",
                "tier": "default_claude_max_20x",
                "windows": [{
                    "id": "weekly", "label": "weekly", "used_pct": 88.0,
                    "resets_at_ms": 1_795_654_799_983u64, "severity": "warning", "scope": null
                }, {
                    "id": "model:fable", "label": "weekly · Fable", "used_pct": 100.0,
                    "resets_at_ms": null, "severity": "someday-new", "scope": "Fable"
                }],
                "fetched_at_ms": 1_795_502_717_111u64,
                "source": "cache",
                "error": null,
                "future_field": 1
            }],
            "updated_at_ms": 1_795_502_800_000u64
        });
        let snapshot: UsageSnapshot = serde_json::from_value(json).unwrap();
        let claude = &snapshot.engines[0];
        assert_eq!(claude.plan.as_deref(), Some("Ultra"));
        assert_eq!(claude.windows[1].scope.as_deref(), Some("Fable"));
        assert_eq!(claude.windows[0].resets_at_ms, Some(1_795_654_799_983));
    }

    #[test]
    fn decodes_and_reencodes_the_daemon_wire_fixture() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../vantage-point/src/usage/testdata/snapshot_wire.json");
        let fixture: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let snapshot: UsageSnapshot = serde_json::from_value(fixture.clone()).unwrap();
        assert_eq!(snapshot.engines.len(), 5);
        let muse = snapshot
            .engines
            .iter()
            .find(|e| e.engine == "muse")
            .unwrap();
        assert!(tray_line(muse, chrono::FixedOffset::east_opt(0).unwrap()).starts_with("Muse"));
        assert_eq!(summary_window(muse).unwrap().used_pct, 70.0);
        assert_eq!(
            tray_title(&snapshot).as_deref(),
            Some("Cdx 95%"),
            "Fable 100% は部分枠なのでサマリにしない"
        );
        let prefs = serde_json::from_value(serde_json::json!({
            "order": ["agy","shell","claude","codex","grok","opencode","muse"],
            "hidden": [{"engine":"muse","mode":"tui"},{"engine":"muse","mode":"gui"}]
        }))
        .unwrap();
        let rows = usage_rows(&snapshot, Some(&prefs));
        assert_eq!(
            rows.iter().map(|r| r.0).collect::<Vec<_>>(),
            ["agy", "claude", "codex", "grok"]
        );
        assert_eq!(serde_json::to_value(&snapshot).unwrap(), fixture);
    }

    #[test]
    fn summary_ignores_scoped_windows_unless_nothing_else() {
        let claude = engine(
            "claude",
            vec![
                window("weekly", 88.0, None),
                window("model:fable", 100.0, Some("Fable")),
            ],
        );
        assert_eq!(
            summary_window(&claude).unwrap().id,
            "weekly",
            "Fable だけ使い切っても Claude 全体は 88%"
        );
        let agy = engine(
            "agy",
            vec![
                window("gemini-weekly", 10.0, None),
                window("gemini-5h", 17.3, None),
                window("3p-5h", 100.0, Some("Claude/GPT")),
            ],
        );
        assert_eq!(
            summary_window(&agy).unwrap().id,
            "gemini-5h",
            "全体枠の最悪値"
        );
        let only_scoped = engine(
            "x",
            vec![window("a", 3.0, Some("A")), window("b", 9.0, Some("B"))],
        );
        assert_eq!(summary_window(&only_scoped).unwrap().id, "b");
        assert!(summary_window(&engine("grok", vec![])).is_none());
    }

    #[test]
    fn ties_pick_the_first_like_the_webview() {
        let claude = engine(
            "claude",
            vec![window("5h", 100.0, None), window("weekly", 100.0, None)],
        );
        assert_eq!(summary_window(&claude).unwrap().id, "5h");
        let snapshot = UsageSnapshot {
            engines: vec![claude, engine("codex", vec![window("weekly", 100.0, None)])],
            updated_at_ms: 1,
        };
        assert_eq!(tray_title(&snapshot).as_deref(), Some("CC 100%"));
    }

    #[test]
    fn tray_title_shows_the_most_pressed_engine() {
        let snapshot = UsageSnapshot {
            engines: vec![
                engine("claude", vec![window("weekly", 88.0, None)]),
                engine("codex", vec![window("weekly", 95.0, None)]),
                engine("agy", vec![window("gemini-5h", 17.3, None)]),
                engine("grok", vec![]),
            ],
            updated_at_ms: 1,
        };
        assert_eq!(tray_title(&snapshot).as_deref(), Some("Cdx 95%"));
        assert_eq!(
            tray_title(&UsageSnapshot::default()),
            None,
            "未取得は icon だけ"
        );
        let empty = UsageSnapshot {
            engines: vec![engine("grok", vec![])],
            updated_at_ms: 0,
        };
        assert_eq!(tray_title(&empty), None);
    }

    #[test]
    fn tray_line_formats_pct_label_and_local_reset_time() {
        let mut w = window("weekly", 95.0, None);
        w.resets_at_ms = Some(1_795_986_631_000);
        assert_eq!(
            tray_line(&engine("codex", vec![w]), jst()),
            "Codex — 95% weekly · resets 11/30 06:10"
        );
        assert_eq!(
            tray_line(&engine("agy", vec![window("gemini-5h", 17.3, None)]), jst()),
            "Gemini (agy) — 17% gemini-5h"
        );
    }

    #[test]
    fn tray_line_without_values_is_fail_open() {
        assert_eq!(
            tray_line(&engine("grok", vec![]), jst()),
            "Grok — (Refresh で取得)"
        );
        let failed = EngineUsage {
            error: Some("grok が見つかりません（未インストール）".into()),
            ..engine("grok", vec![])
        };
        assert_eq!(
            tray_line(&failed, jst()),
            "Grok — grok が見つかりません（未インストール）"
        );
        let long = EngineUsage {
            error: Some("あ".repeat(60)),
            ..engine("codex", vec![])
        };
        assert!(tray_line(&long, jst()).ends_with('…'));
    }
}
