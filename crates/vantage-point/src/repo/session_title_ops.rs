//! session の自動命名の受け口（repo control）。
//!
//! - `session_auto_title` — `vp lane rename --auto` / handoff の種まき / `session:title` Chain の各 stage。
//! - `session_title_tick` — TUI / wire で進む session の「1 ターン進んだ」合図（Claude の `UserPromptSubmit`
//!   hook から daemon 経由で届く）。transcript の末尾から命名窓を組み、GUI の pump と同じ規則で裏推論する。
//!
//! GUI chat の session は pump が live event で命名するので、tick は GUI mode の session を無視する（二重に数えない）。

use std::path::PathBuf;
use std::sync::Arc;

use crate::lane::session_registry::{self, SessionEntry, SessionKey, SessionMode};
use crate::repo::lane::LaneAddress;
use crate::repo::session_title_watcher::{
    self as watcher, AutoTitleOutcome, CompletedTurnSnapshot, SessionTitleHandle,
    SessionTitleTarget,
};
use crate::repo::state::RepoState;

/// `session:title` Chain の stage（`scripts/chains/session-title.luau` の 3 phase に対応）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TitleStage {
    /// 文脈を集めて量を返すだけ（推論しない）。
    Collect,
    /// 推論して候補を返す（保存しない）。
    Infer,
    /// 推論して保存する。
    Apply,
    /// 1 回で全部（`vp lane rename --auto` の既定）。航跡は handle が自分で記録する。
    All,
}

impl TitleStage {
    pub(crate) fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).unwrap_or("all") {
            "" | "all" => Ok(Self::All),
            "collect" => Ok(Self::Collect),
            "infer" => Ok(Self::Infer),
            "apply" => Ok(Self::Apply),
            other => Err(format!(
                "session_auto_title: stage は collect / infer / apply / all（got: {other}）"
            )),
        }
    }
}

fn str_field<'a>(payload: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    payload
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn bool_field(payload: &serde_json::Value, key: &str) -> bool {
    payload
        .get(key)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// Claude の transcript 末尾から命名窓を組む（読むだけ。会話 ID が不正 / 無ければ `None`）。
pub(crate) fn snapshot_from_transcript(conversation: &str) -> Option<CompletedTurnSnapshot> {
    let path = crate::lane::cc_session::transcript_path(conversation)?;
    let raw = watcher::read_tail(&path, watcher::TRANSCRIPT_TAIL_BYTES)?;
    let events = crate::conversation::transcript::events_from_lines(&raw);
    watcher::snapshot_from_events(&events)
}

/// 対象 lane の情報（pool に居れば pool、居なければ軽量 worktree）。
#[derive(Clone)]
struct LaneTarget {
    addr: LaneAddress,
    label: String,
    default_agent: String,
    cwd: Option<PathBuf>,
    in_pool: bool,
}

async fn resolve_target(state: &RepoState, lane: &str) -> Result<LaneTarget, String> {
    let addr = crate::repo::lane::parse_address(lane)
        .ok_or_else(|| format!("session_auto_title: lane パース失敗: {lane}"))?;
    let label = crate::repo::agent_spawner::lane_label(&addr).to_string();
    let pool = state.lane_pool.read().await;
    if let Some(info) = pool.get(&addr) {
        return Ok(LaneTarget {
            label,
            default_agent: info.agent.clone(),
            cwd: (!info.cwd.is_empty()).then(|| PathBuf::from(&info.cwd)),
            in_pool: true,
            addr,
        });
    }
    drop(pool);
    let sub = crate::repo::lane::lifecycle::find_adoptable_lightweight_sub(state, &addr)
        .ok_or_else(|| format!("session_auto_title: Lane not found: {addr}"))?;
    Ok(LaneTarget {
        label,
        default_agent: crate::settings_file::default_lane_agent(),
        cwd: Some(sub),
        in_pool: false,
        addr,
    })
}

fn load_entry(
    target: &LaneTarget,
    key: Option<SessionKey>,
    prefer_root: bool,
) -> Option<SessionEntry> {
    let reg = session_registry::load_in(
        &crate::config::vp_state_dir(),
        &target.addr.repo,
        &target.label,
        &target.default_agent,
    );
    let key = key.unwrap_or(if prefer_root { reg.root } else { reg.focused });
    reg.sessions.into_iter().find(|s| s.key == key)
}

fn transient_handle(target: &LaneTarget, key: SessionKey, trace: bool) -> SessionTitleHandle {
    let handle = SessionTitleHandle::for_session(
        SessionTitleTarget {
            state_dir: crate::config::vp_state_dir(),
            repo: target.addr.repo.clone(),
            lane: target.label.clone(),
            default_agent: target.default_agent.clone(),
            session: key,
            cwd: target.cwd.clone(),
        },
        None,
    );
    if trace {
        handle
    } else {
        handle.with_chain_store(None)
    }
}

/// 名前を保存した後の後始末: 投影を配り、稼働中の Claude にも渡す。
async fn title_saved(state: &RepoState, addr: &LaneAddress, key: SessionKey) {
    if let Err(e) = state
        .system_event_tx
        .send(crate::repo::lane::SystemEvent::LanesProjectionChanged)
    {
        tracing::debug!("session_auto_title: 再投影の合図を送れず（購読者なし）: {e}");
    }
    state.lane_pool.read().await.sync_claude_title(addr, key);
}

pub(crate) async fn handle_session_auto_title(
    state: &Arc<RepoState>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane =
        str_field(&payload, "lane").ok_or_else(|| "session_auto_title: lane 未指定".to_string())?;
    let session = super::unison_server::payload_session_key("session_auto_title", &payload)?;
    let stage = TitleStage::parse(str_field(&payload, "stage"))?;
    let force = bool_field(&payload, "force");
    let dry_run = bool_field(&payload, "dry_run") || stage == TitleStage::Infer;
    let seed = str_field(&payload, "seed").map(str::to_string);
    let proposed = str_field(&payload, "proposed").map(str::to_string);

    let target = resolve_target(state, lane).await?;
    let entry = {
        let t = target.clone();
        tokio::task::spawn_blocking(move || load_entry(&t, session, false))
            .await
            .map_err(|e| format!("session_auto_title: registry 読み込み失敗: {e}"))?
    }
    .ok_or_else(|| format!("session_auto_title: session が存在しません（lane={lane}）"))?;
    let key = entry.key;

    // ── handoff の種まき: SLM を待たずに種タイトル → 裏で SLM が育てる ──
    if let Some(seed) = seed {
        let naming_enabled = vp_bokka::BokkaEnv::from_env()
            .ok()
            .map(|e| vp_bokka::load_role_states(&e.config_path))
            .unwrap_or_default()
            .is_effective(vp_bokka::BokkaRole::SessionNaming);
        if !naming_enabled {
            return Ok(serde_json::json!({
                "ok": true,
                "lane": target.addr.canonical(),
                "session": key,
                "mode": "seed",
                "seed_title": serde_json::Value::Null,
                "seeded": false,
                "reason": "session-naming disabled",
            }));
        }
        let heuristic = watcher::heuristic_seed_title(&seed);
        let seeded = match heuristic.as_deref() {
            Some(t) if entry.effective_title_origin().is_none() => {
                let (base, repo, label, agent) = (
                    crate::config::vp_state_dir(),
                    target.addr.repo.clone(),
                    target.label.clone(),
                    target.default_agent.clone(),
                );
                let t2 = t.to_string();
                tokio::task::spawn_blocking(move || {
                    session_registry::set_auto_title_in(&base, &repo, &label, &agent, key, &t2)
                })
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(false)
            }
            _ => false,
        };
        if seeded {
            title_saved(state, &target.addr, key).await;
        }
        if let Some(snapshot) = watcher::snapshot_from_seed(&seed) {
            let handle: Arc<SessionTitleHandle> = if target.in_pool {
                state
                    .lane_pool
                    .write()
                    .await
                    .title_handle_for(&target.addr, key)
                    .unwrap_or_else(|| Arc::new(transient_handle(&target, key, true)))
            } else {
                Arc::new(transient_handle(&target, key, true))
            };
            let state2 = Arc::clone(state);
            let addr = target.addr.clone();
            tokio::spawn(async move {
                let out = handle
                    .name_now_background(snapshot, "handoff の種まき")
                    .await;
                if matches!(out, AutoTitleOutcome::Applied(_)) {
                    title_saved(&state2, &addr, key).await;
                }
            });
        }
        return Ok(serde_json::json!({
            "ok": true,
            "lane": target.addr.canonical(),
            "session": key,
            "mode": "seed",
            "seed_title": heuristic,
            "seeded": seeded,
        }));
    }

    // ── Phase 3 (Apply) で前段生成済み候補が渡された時は再推論せずそのまま適用する ──
    if stage == TitleStage::Apply
        && let Some(proposed) = proposed
    {
        let handle = transient_handle(&target, key, false);
        return match handle.apply_proposed_title(&proposed, force, dry_run).await {
            AutoTitleOutcome::Applied(title) => {
                title_saved(state, &target.addr, key).await;
                Ok(serde_json::json!({
                    "ok": true,
                    "lane": target.addr.canonical(),
                    "session": key,
                    "stage": "apply",
                    "title": title,
                    "applied": true,
                    "source": "proposed",
                }))
            }
            AutoTitleOutcome::Proposed(title) => Ok(serde_json::json!({
                "ok": true,
                "lane": target.addr.canonical(),
                "session": key,
                "stage": "apply",
                "title": title,
                "applied": false,
                "source": "proposed",
            })),
            AutoTitleOutcome::Failed(reason) => Err(format!("session_auto_title: {reason}")),
        };
    }

    // ── 文脈を集める（1. live GUI watcher 窓 → 2. Claude transcript → 3. replay_log） ──
    let live_snapshot = if target.in_pool {
        state
            .lane_pool
            .read()
            .await
            .peek_title_snapshot(&target.addr, key)
            .map(|s| ("live:watcher".to_string(), s))
    } else {
        None
    };
    let source_and_snapshot = match live_snapshot {
        Some(pair) => Some(pair),
        None => {
            let conv_opt = entry.conversation.clone();
            let repo_name = target.addr.repo.clone();
            let sess_label = session_registry::session_label(&target.label, key);
            tokio::task::spawn_blocking(move || {
                if let Some(conv) = conv_opt
                    && let Some(snap) = snapshot_from_transcript(&conv)
                {
                    return Some((format!("transcript:{conv}"), snap));
                }
                let replay = crate::conversation::replay_log::load(&repo_name, &sess_label);
                watcher::snapshot_from_events(&replay)
                    .map(|snap| (format!("replay:{sess_label}"), snap))
            })
            .await
            .ok()
            .flatten()
        }
    };
    let Some((source, snapshot)) = source_and_snapshot else {
        return Err(format!(
            "session_auto_title: 命名の文脈がありません（lane={lane} session={key} の会話履歴が見つかりません）"
        ));
    };
    if stage == TitleStage::Collect {
        return Ok(serde_json::json!({
            "ok": true,
            "lane": target.addr.canonical(),
            "session": key,
            "stage": "collect",
            "source": source,
            "context_chars": snapshot.window_text.chars().count(),
            "current_title": entry.title,
        }));
    }

    // stage 指定（Chain の phase から呼ばれる）時は Chain 側が航跡を持つので、handle は記録しない。
    let trace = stage == TitleStage::All;
    let handle: Arc<SessionTitleHandle> = if trace && target.in_pool {
        state
            .lane_pool
            .write()
            .await
            .title_handle_for(&target.addr, key)
            .unwrap_or_else(|| Arc::new(transient_handle(&target, key, trace)))
    } else {
        Arc::new(transient_handle(&target, key, trace))
    };
    let outcome = handle
        .name_now(snapshot, force, dry_run, "vp lane rename --auto")
        .await;
    let stage_label = match stage {
        TitleStage::Infer => "infer",
        TitleStage::Apply => "apply",
        _ => "all",
    };
    match outcome {
        AutoTitleOutcome::Applied(title) => {
            title_saved(state, &target.addr, key).await;
            Ok(serde_json::json!({
                "ok": true,
                "lane": target.addr.canonical(),
                "session": key,
                "stage": stage_label,
                "title": title,
                "applied": true,
                "source": source,
            }))
        }
        AutoTitleOutcome::Proposed(title) => Ok(serde_json::json!({
            "ok": true,
            "lane": target.addr.canonical(),
            "session": key,
            "stage": stage_label,
            "title": title,
            "applied": false,
            "source": source,
        })),
        AutoTitleOutcome::Failed(reason) => Err(format!("session_auto_title: {reason}")),
    }
}

pub(crate) async fn handle_session_title_tick(
    state: &Arc<RepoState>,
    payload: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let lane =
        str_field(&payload, "lane").ok_or_else(|| "session_title_tick: lane 未指定".to_string())?;
    let session = super::unison_server::payload_session_key("session_title_tick", &payload)?;
    let conversation = str_field(&payload, "session_id").map(str::to_string);
    let target = match resolve_target(state, lane).await {
        Ok(t) if t.in_pool => t,
        // engine の居ない軽量 worktree には hook が来ない。来ても何もしない。
        _ => {
            return Ok(
                serde_json::json!({"ok": true, "scheduled": false, "reason": "lane が pool に無い"}),
            );
        }
    };
    let entry = {
        let t = target.clone();
        tokio::task::spawn_blocking(move || load_entry(&t, session, true))
            .await
            .ok()
            .flatten()
    };
    let Some(entry) = entry else {
        return Ok(serde_json::json!({"ok": true, "scheduled": false, "reason": "session が無い"}));
    };
    if entry.mode == SessionMode::Gui {
        return Ok(
            serde_json::json!({"ok": true, "scheduled": false, "reason": "GUI は pump が命名する"}),
        );
    }
    let Some(conv) = conversation.or_else(|| entry.conversation.clone()) else {
        return Ok(serde_json::json!({"ok": true, "scheduled": false, "reason": "会話 ID が無い"}));
    };
    let snapshot = tokio::task::spawn_blocking(move || snapshot_from_transcript(&conv))
        .await
        .ok()
        .flatten();
    let Some(snapshot) = snapshot else {
        return Ok(
            serde_json::json!({"ok": true, "scheduled": false, "reason": "transcript に応答が無い"}),
        );
    };
    let handle = state
        .lane_pool
        .write()
        .await
        .title_handle_for(&target.addr, entry.key);
    let scheduled = handle
        .and_then(|h| h.on_external_snapshot_at(snapshot, watcher::unix_now_secs()))
        .is_some();
    Ok(serde_json::json!({
        "ok": true,
        "lane": target.addr.canonical(),
        "session": entry.key,
        "scheduled": scheduled,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_parse_accepts_chain_phases_and_rejects_unknown() {
        assert_eq!(TitleStage::parse(None).unwrap(), TitleStage::All);
        assert_eq!(
            TitleStage::parse(Some("collect")).unwrap(),
            TitleStage::Collect
        );
        assert_eq!(
            TitleStage::parse(Some(" infer ")).unwrap(),
            TitleStage::Infer
        );
        assert_eq!(TitleStage::parse(Some("apply")).unwrap(), TitleStage::Apply);
        assert!(
            TitleStage::parse(Some("deploy"))
                .unwrap_err()
                .contains("collect")
        );
    }

    #[tokio::test]
    async fn auto_title_requires_lane_and_rejects_unknown_lane() {
        let state = crate::repo::state::build_test_app_state().await;
        let err = handle_session_auto_title(&state, serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(err.contains("lane 未指定"));
        let err = handle_session_auto_title(&state, serde_json::json!({"lane": "vp/lane/nope"}))
            .await
            .unwrap_err();
        assert!(err.contains("Lane not found"), "{err}");
    }

    #[tokio::test]
    async fn tick_is_noop_for_unknown_lane() {
        let state = crate::repo::state::build_test_app_state().await;
        let v = handle_session_title_tick(&state, serde_json::json!({"lane": "vp/lane/nope"}))
            .await
            .unwrap();
        assert_eq!(v["scheduled"], false);
    }
}
