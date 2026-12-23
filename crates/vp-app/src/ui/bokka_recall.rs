//! Bokka Recall — ローカル文脈のインメモリ収集と `<vp_recall_context>` プロンプト生成。
//!
//! ブロッキング I/O や外部通信を行わず、[`VpShell`] と [`BokkaOverview`] が既に保持している
//! インメモリ状態だけから根拠のある事実を抽出し、Bokka Chat の Recall → Answer 認知ループへ渡す。

use std::cmp::Reverse;
use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use vp_bokka::overview::{BokkaOverview, ModelPill};
use vp_bokka::resident::ResidentState;
use vp_chains::{ChainRun, ChainRunState};

use super::VpShell;
use super::bokka_bot::TITLE_CHAIN_ID;
use super::bokka_models::model_lab_key;
use crate::pane::SidebarState;

/// `<vp_recall_context>` ブロック全体（タグと指示文を含む）の文字数上限。
pub(crate) const MAX_RECALL_CHARS: usize = 1_200;

const MAX_RUNNING_REPOS: usize = 6;
const MAX_ACTIVE_MODELS: usize = 6;
const MAX_RECENT_CHAINS: usize = 5;
const MAX_CHAIN_LABEL_CHARS: usize = 48;

const RECALL_OPEN_TAG: &str = "<vp_recall_context>";
const RECALL_CLOSE_TAG: &str = "</vp_recall_context>";
const RECALL_INSTRUCTION: &str = "回答前にこの文脈を確認し、根拠がある事実のみを短く具体的に答えること。文脈に無いことは推測せず確認すること。";

/// UI 表示および永続化用の 1 項目（ラベルと値の組）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RecallItem {
    pub(crate) label: String,
    pub(crate) value: String,
}

/// 送信時点で抽出したローカル文脈スナップショット。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RecallSnapshot {
    pub(crate) summary: String,
    pub(crate) items: Vec<RecallItem>,
    pub(crate) prompt_block: String,
}

/// 既存のインメモリ状態のみからローカル文脈を抽出する（ブロッキング I/O ゼロ）。
#[must_use]
pub(crate) fn capture_recall_snapshot(shell: &VpShell, overview: &BokkaOverview) -> RecallSnapshot {
    build_recall_snapshot(
        &shell.ui.sidebar_state,
        overview,
        &shell.rrail_ui.chains.runs,
    )
}

/// 純粋な Recall スナップショット構築（テスト容易性のため分離）。
#[must_use]
pub(crate) fn build_recall_snapshot(
    sidebar: &SidebarState,
    overview: &BokkaOverview,
    chain_runs: &[ChainRun],
) -> RecallSnapshot {
    let mut items = Vec::new();

    let (active_repo, active_item) = extract_active_context(sidebar);
    if let Some(item) = active_item {
        items.push(item);
    }

    let (running_count, running_item) = extract_running_repos(sidebar);
    if let Some(item) = running_item {
        items.push(item);
    }

    let (active_model_count, resident_present, bokka_items) = extract_bokka_state(overview);
    items.extend(bokka_items);

    let (recent_chain_count, chain_item) = extract_recent_chains(chain_runs);
    if let Some(item) = chain_item {
        items.push(item);
    }

    if items.is_empty() {
        return RecallSnapshot::default();
    }

    let summary = build_summary(
        active_repo.as_deref(),
        running_count,
        active_model_count,
        recent_chain_count,
        resident_present,
    );
    let prompt_block = format_prompt_block(&items);

    RecallSnapshot {
        summary,
        items,
        prompt_block,
    }
}

/// ベース system prompt に Recall ブロックを合成する。
#[must_use]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn build_system_prompt(base_prompt: &str, recall: Option<&RecallSnapshot>) -> String {
    let block = recall.map(|r| r.prompt_block.as_str());
    build_system_prompt_with_block(base_prompt, block)
}

/// ベース system prompt に文字列ブロックを安全に連結する（空・空白のみならそのまま返す）。
#[must_use]
pub(crate) fn build_system_prompt_with_block(
    base_prompt: &str,
    prompt_block: Option<&str>,
) -> String {
    match prompt_block.map(str::trim).filter(|s| !s.is_empty()) {
        Some(block) => format!("{base_prompt}\n\n{block}"),
        None => base_prompt.to_string(),
    }
}

/// UTF-8 文字境界を壊さず最大 `max_chars` 文字に切り詰める。
#[must_use]
pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn extract_active_context(sidebar: &SidebarState) -> (Option<String>, Option<RecallItem>) {
    let Some(addr) = sidebar
        .active_lane_address
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return (None, None);
    };

    if let Some(lane) = sidebar
        .lanes_by_repo
        .values()
        .flatten()
        .find(|lane| lane.address.key() == addr)
    {
        let repo = lane.address.repo.trim();
        let lane_name = lane.address.name.trim();
        let branch = lane
            .branch
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let repo_opt = (!repo.is_empty()).then(|| repo.to_string());
        let mut value = match (repo.is_empty(), lane_name.is_empty()) {
            (false, false) => format!("{repo} / {lane_name}"),
            (false, true) => repo.to_string(),
            (true, false) => lane_name.to_string(),
            (true, true) => addr.to_string(),
        };
        if let Some(branch) = branch {
            value.push_str(&format!(" ({branch})"));
        }
        return (
            repo_opt,
            Some(RecallItem {
                label: "アクティブ".to_string(),
                value,
            }),
        );
    }

    let (repo_part, rest) = addr.split_once('/').unwrap_or((addr, ""));
    let repo = repo_part.trim();
    let lane_name = rest.rsplit('/').next().unwrap_or("").trim();
    let repo_opt = (!repo.is_empty()).then(|| repo.to_string());
    let value = if !repo.is_empty() && !lane_name.is_empty() {
        format!("{repo} / {lane_name}")
    } else {
        addr.to_string()
    };
    (
        repo_opt,
        Some(RecallItem {
            label: "アクティブ".to_string(),
            value,
        }),
    )
}

fn extract_running_repos(sidebar: &SidebarState) -> (usize, Option<RecallItem>) {
    let mut seen = HashSet::new();
    let mut total = 0usize;
    let mut names = Vec::new();
    for proc in &sidebar.processes {
        if proc.state.as_deref() != Some("running") {
            continue;
        }
        let name = proc.name.trim();
        if name.is_empty() {
            total += 1;
            continue;
        }
        if !seen.insert(name.to_string()) {
            continue;
        }
        total += 1;
        if names.len() < MAX_RUNNING_REPOS {
            names.push(name.to_string());
        }
    }
    if total == 0 {
        return (0, None);
    }
    let value = if names.is_empty() {
        format!("{total}件")
    } else if total > names.len() {
        format!(
            "{total}件 ({}, ほか{}件)",
            names.join(", "),
            total - names.len()
        )
    } else {
        format!("{total}件 ({})", names.join(", "))
    };
    (
        total,
        Some(RecallItem {
            label: "稼働中 Repo".to_string(),
            value,
        }),
    )
}

fn resident_state_label(state: ResidentState) -> &'static str {
    match state {
        ResidentState::Ready => "Ready",
        ResidentState::Starting => "起動中",
        ResidentState::Idle => "待機",
        ResidentState::Disabled => "休止",
        ResidentState::Stopped => "停止",
        ResidentState::Unavailable => "未準備",
    }
}

fn extract_bokka_state(overview: &BokkaOverview) -> (usize, bool, Vec<RecallItem>) {
    let mut items = Vec::new();
    let resident_present = overview.resident.is_some();

    if let Some(res) = overview.resident.as_ref() {
        let mut parts = vec![resident_state_label(res.state).to_string()];
        let backend = res.backend.trim();
        if !backend.is_empty() {
            parts.push(format!("backend={backend}"));
        }
        if let Some(chat_model) = res
            .chat_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(format!("chat_model={chat_model}"));
        }
        items.push(RecallItem {
            label: "Bokka 常駐".to_string(),
            value: parts.join(" · "),
        });
    }

    let mut seen = HashSet::new();
    let mut total_active = 0usize;
    let mut active_names = Vec::new();
    for row in &overview.models {
        if row.pill != ModelPill::Active {
            continue;
        }
        let key = model_lab_key(row);
        if vp_bokka::resident::chat_model_rank(&key).is_none() {
            continue;
        }
        if !seen.insert(key.clone()) {
            continue;
        }
        total_active += 1;
        if active_names.len() < MAX_ACTIVE_MODELS {
            active_names.push(key);
        }
    }

    if total_active > 0 {
        let value = if total_active > active_names.len() {
            format!(
                "{total_active}件 ({}, ほか{}件)",
                active_names.join(", "),
                total_active - active_names.len()
            )
        } else {
            format!("{total_active}件 ({})", active_names.join(", "))
        };
        items.push(RecallItem {
            label: "Active モデル".to_string(),
            value,
        });
    }

    (total_active, resident_present, items)
}

fn chain_priority(run: &ChainRun) -> u8 {
    if run.chain_id == TITLE_CHAIN_ID || run.chain_id.starts_with("bokka:") {
        0
    } else {
        1
    }
}

fn chain_timestamp_ms(run: &ChainRun) -> u64 {
    run.finished_at_ms
        .or(run.started_at_ms)
        .unwrap_or(run.created_at_ms)
}

fn chain_state_label(state: &ChainRunState) -> &'static str {
    match state {
        ChainRunState::Queued => "待機",
        ChainRunState::Running { .. } => "実行中",
        ChainRunState::Reborn { .. } => "一時停止",
        ChainRunState::Succeeded => "成功",
        ChainRunState::Failed { .. } => "失敗",
        ChainRunState::Cancelled => "中断",
    }
}

fn extract_recent_chains(runs: &[ChainRun]) -> (usize, Option<RecallItem>) {
    if runs.is_empty() {
        return (0, None);
    }
    let mut ranked: Vec<&ChainRun> = runs.iter().collect();
    ranked.sort_by_key(|r| (chain_priority(r), Reverse(chain_timestamp_ms(r))));
    ranked.truncate(MAX_RECENT_CHAINS);

    let count = ranked.len();
    let entries: Vec<String> = ranked
        .into_iter()
        .map(|run| {
            let raw_label = if run.label.trim().is_empty() {
                run.chain_id.as_str()
            } else {
                run.label.trim()
            };
            let label = truncate_chars(raw_label, MAX_CHAIN_LABEL_CHARS);
            format!("{label} [{}]", chain_state_label(&run.state))
        })
        .collect();

    (
        count,
        Some(RecallItem {
            label: "直近 Chain".to_string(),
            value: entries.join(" / "),
        }),
    )
}

fn build_summary(
    active_repo: Option<&str>,
    running_count: usize,
    active_model_count: usize,
    recent_chain_count: usize,
    resident_present: bool,
) -> String {
    let mut parts = Vec::new();
    if let Some(repo) = active_repo.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(repo.to_string());
    }
    if running_count > 0 {
        parts.push(format!("{running_count}稼働"));
    }
    if active_model_count > 0 {
        parts.push(format!("モデル{active_model_count}件"));
    }
    if parts.is_empty() {
        if recent_chain_count > 0 {
            parts.push(format!("Chain{recent_chain_count}件"));
        } else if resident_present {
            parts.push("常駐状態".to_string());
        }
    }
    parts.join(" · ")
}

fn format_prompt_block(items: &[RecallItem]) -> String {
    if items.is_empty() {
        return String::new();
    }
    let header = format!("{RECALL_OPEN_TAG}\n{RECALL_INSTRUCTION}\n");
    let footer = format!("\n{RECALL_CLOSE_TAG}");
    let body = items
        .iter()
        .map(|it| format!("- {}: {}", it.label, it.value))
        .collect::<Vec<_>>()
        .join("\n");
    let overhead = header.chars().count() + footer.chars().count();
    let budget = MAX_RECALL_CHARS.saturating_sub(overhead);
    let truncated_body = truncate_chars(&body, budget);
    format!("{header}{truncated_body}{footer}")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use vp_bokka::RoleStates;
    use vp_bokka::overview::{ModelRow, role_views};
    use vp_bokka::resident::ResidentStatus;

    use super::*;
    use crate::daemon_wire::LaneInfo;
    use crate::lane_address::LaneAddressWire;
    use crate::pane::RepoPaneState;

    fn empty_overview() -> BokkaOverview {
        BokkaOverview {
            config_path: PathBuf::new(),
            models_dir: PathBuf::new(),
            roles: role_views(RoleStates::default()),
            resident: None,
            models: Vec::new(),
            pins_synced: true,
            config_error: None,
        }
    }

    fn make_chain(
        run_id: &str,
        chain_id: &str,
        label: &str,
        state: ChainRunState,
        finished_at_ms: Option<u64>,
    ) -> ChainRun {
        ChainRun {
            version: 1,
            run_id: run_id.to_string(),
            chain_id: chain_id.to_string(),
            label: label.to_string(),
            repo_root: PathBuf::from("/tmp/repo"),
            slot: "default".to_string(),
            detached: false,
            phases: Vec::new(),
            state,
            created_at_ms: 100,
            started_at_ms: Some(150),
            phase_started_at_ms: Some(150),
            finished_at_ms,
            worker_pid: None,
            launchd_label: None,
            log_path: None,
            notify_to: None,
            lease_until_ms: None,
            links: Vec::new(),
            resume_at: None,
            resumed_at_ms: None,
            link_depth: 0,
            trace: Vec::new(),
        }
    }

    #[test]
    fn truncate_chars_is_utf8_safe_and_respects_limit() {
        assert_eq!(truncate_chars("あいうえお", 10), "あいうえお");
        assert_eq!(truncate_chars("あいうえお", 5), "あいうえお");
        assert_eq!(truncate_chars("あいうえお", 4), "あいう…");
        assert_eq!(truncate_chars("あいうえお", 1), "…");
        assert_eq!(truncate_chars("あいうえお", 0), "");

        let long_jp = "日本語テスト文字列".repeat(300);
        let items = vec![RecallItem {
            label: "長い項目".to_string(),
            value: long_jp,
        }];
        let block = format_prompt_block(&items);
        assert!(block.chars().count() <= MAX_RECALL_CHARS);
        assert!(block.starts_with(RECALL_OPEN_TAG));
        assert!(block.ends_with(RECALL_CLOSE_TAG));
        assert!(block.contains(RECALL_INSTRUCTION));
    }

    #[test]
    fn build_system_prompt_appends_recall_block_only_when_non_empty() {
        let base = "ベースプロンプト";
        assert_eq!(build_system_prompt(base, None), base);

        let empty_snap = RecallSnapshot::default();
        assert_eq!(build_system_prompt(base, Some(&empty_snap)), base);

        let populated = RecallSnapshot {
            summary: "vantage-point · 2稼働".to_string(),
            items: vec![RecallItem {
                label: "アクティブ".to_string(),
                value: "vantage-point / lead".to_string(),
            }],
            prompt_block: "<vp_recall_context>\n文脈\n</vp_recall_context>".to_string(),
        };
        assert_eq!(
            build_system_prompt(base, Some(&populated)),
            "ベースプロンプト\n\n<vp_recall_context>\n文脈\n</vp_recall_context>"
        );
    }

    #[test]
    fn empty_inputs_produce_empty_snapshot_and_summary() {
        let snap = build_recall_snapshot(&SidebarState::default(), &empty_overview(), &[]);
        assert!(snap.summary.is_empty());
        assert!(snap.items.is_empty());
        assert!(snap.prompt_block.is_empty());
    }

    #[test]
    fn captures_active_lane_running_repos_bokka_models_and_prioritized_chains() {
        let mut sidebar = SidebarState {
            active_lane_address: Some("vantage-point/lane/lead".to_string()),
            ..Default::default()
        };
        sidebar.lanes_by_repo.insert(
            "/repos/vantage-point".to_string(),
            vec![LaneInfo {
                address: LaneAddressWire {
                    repo: "vantage-point".to_string(),
                    name: "lead".to_string(),
                    key: "vantage-point/lane/lead".to_string(),
                },
                state: "running".to_string(),
                agent: "agy".to_string(),
                created_at: String::new(),
                pid: None,
                cwd: String::new(),
                sub_status: None,
                branch: Some("wip/bokka-recall-loop".to_string()),
                engine_session_id: None,
                agent_name: None,
                sessions: None,
                flow_state: None,
            }],
        );
        for i in 1..=8 {
            let mut p = RepoPaneState::new(format!("/r/{i}"), format!("repo-{i}"));
            p.state = Some("running".to_string());
            sidebar.processes.push(p);
        }
        let mut stopped = RepoPaneState::new("/r/off", "stopped-repo");
        stopped.state = Some("stopped".to_string());
        sidebar.processes.push(stopped);

        let mut resident = ResidentStatus::new(ResidentState::Ready, "lms", "ok");
        resident.chat_model = Some("plamo-3-8b".to_string());

        let mut overview = empty_overview();
        overview.resident = Some(resident);
        overview.models = vec![
            ModelRow {
                name: "plamo-3-8b".to_string(),
                repo_id: None,
                pill: ModelPill::Active,
                bytes: 0,
                source: "server".to_string(),
            },
            ModelRow {
                name: "qwen3-8b".to_string(),
                repo_id: None,
                pill: ModelPill::Active,
                bytes: 0,
                source: "server".to_string(),
            },
            // Embedding モデルは Active チャットモデル一覧から除外
            ModelRow {
                name: "pfnet/plamo-embedding-1b".to_string(),
                repo_id: None,
                pill: ModelPill::Active,
                bytes: 0,
                source: "server".to_string(),
            },
            // 未ロードモデルは除外
            ModelRow {
                name: "llama-3-8b".to_string(),
                repo_id: None,
                pill: ModelPill::Synced,
                bytes: 0,
                source: "pin".to_string(),
            },
        ];

        let chains = vec![
            make_chain(
                "r-other-new",
                "ci:check",
                "CI check",
                ChainRunState::Succeeded,
                Some(9_000),
            ),
            make_chain(
                "r-title",
                "session:title",
                "Title run",
                ChainRunState::Succeeded,
                Some(500),
            ),
            make_chain(
                "r-bokka",
                "bokka:sync",
                "Sync model",
                ChainRunState::running(0),
                Some(800),
            ),
            make_chain(
                "r-other-1",
                "deploy:a",
                "Deploy A",
                ChainRunState::Failed {
                    phase_index: Some(0),
                    round: None,
                    exit_code: Some(1),
                    error: "err".into(),
                },
                Some(7_000),
            ),
            make_chain(
                "r-other-2",
                "deploy:b",
                "Deploy B",
                ChainRunState::Cancelled,
                Some(6_000),
            ),
            make_chain(
                "r-other-3",
                "deploy:c",
                "Deploy C",
                ChainRunState::Queued,
                Some(5_000),
            ),
        ];

        let snap = build_recall_snapshot(&sidebar, &overview, &chains);
        assert_eq!(snap.summary, "vantage-point · 8稼働 · モデル2件");
        assert!(snap.items.iter().any(|it| {
            it.label == "アクティブ" && it.value == "vantage-point / lead (wip/bokka-recall-loop)"
        }));
        assert!(snap.items.iter().any(|it| {
            it.label == "稼働中 Repo"
                && it.value.contains("8件")
                && it.value.contains("ほか2件")
                && !it.value.contains("stopped-repo")
        }));
        assert!(snap.items.iter().any(|it| {
            it.label == "Bokka 常駐"
                && it.value.contains("backend=lms")
                && it.value.contains("chat_model=plamo-3-8b")
        }));
        assert!(snap.items.iter().any(|it| {
            it.label == "Active モデル"
                && it.value.contains("2件")
                && !it.value.contains("embedding")
                && !it.value.contains("llama-3-8b")
        }));
        let chain_val = &snap
            .items
            .iter()
            .find(|it| it.label == "直近 Chain")
            .unwrap()
            .value;
        let bokka_pos = chain_val.find("Sync model [実行中]").unwrap();
        let title_pos = chain_val.find("Title run [成功]").unwrap();
        let ci_pos = chain_val.find("CI check [成功]").unwrap();
        assert!(bokka_pos < title_pos && title_pos < ci_pos);
        assert!(!chain_val.contains("Deploy C"));
        assert!(snap.prompt_block.starts_with(RECALL_OPEN_TAG));
        assert!(snap.prompt_block.ends_with(RECALL_CLOSE_TAG));
    }
}
