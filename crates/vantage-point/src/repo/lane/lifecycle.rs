use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::info::Diff;
use super::{LaneAddress, LaneInfo, LaneState, SystemEvent};
use crate::repo::state::RepoState;

/// `publish_lanes` の指紋が毎回変わらないよう、`created_at` は now() でなく ground dir の時刻から決定的に求める。
fn ground_created_at(path: &str) -> String {
    let Ok(meta) = std::fs::metadata(path) else {
        return String::new();
    };
    meta.created()
        .or_else(|_| meta.modified())
        .ok()
        .map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339())
        .unwrap_or_default()
}

pub async fn build_lanes_snapshot(state: &RepoState) -> Vec<LaneInfo> {
    let pool = state.lane_pool.read().await;
    let mut lanes = pool.list();
    drop(pool); // git subprocess 中の lock を保たない (sub_status は数 100ms かかる事あり)

    // repo 再起動直後で pool にまだ居ない disk 上の sub を Spawning(pid=null) で載せる。
    // 載せないと vp-app が sub を「消えた」と判定して console を teardown する。
    let repo = state.repo_name.clone();
    let present: std::collections::HashSet<String> =
        lanes.iter().map(|l| l.address.to_string()).collect();
    let default_agent = crate::settings_file::default_lane_agent();
    // ⚠️ placeholder の field は呼ぶたびに変えない。`publish_lanes` は指紋が変わった時だけ push する。
    if !state.repo_dir.is_empty() {
        for entry in
            crate::lane::commands::list_subs_for_repo(std::path::Path::new(&state.repo_dir))
        {
            let address = crate::repo::lane::LaneAddress::sub(repo.clone(), entry.name.clone());
            if present.contains(&address.to_string()) {
                continue;
            }
            let agent = crate::lane::agent_store::last(&repo, &entry.name)
                .unwrap_or_else(|| default_agent.clone());
            lanes.push(LaneInfo {
                id: crate::lane::lane_id::load_or_create(&repo, &entry.name),
                address,
                state: crate::repo::lane::LaneState::Spawning,
                agent,
                created_at: ground_created_at(&entry.path),
                pid: None,
                cwd: entry.path,
                sub_status: None,
                branch: None,
                cc_session_id: None,
                sessions: None,
                engine_session_id: None,
                agent_name: None,
                flow_state: None,
            });
        }
    }

    // 下の loop は git subprocess を含み長いので、lock 内で先に集めて保持と適用を分離する。
    let (activity, acp_configs, claude_catalogs) = {
        let pool = state.lane_pool.read().await;
        (
            lanes
                .iter()
                .map(|l| (l.address.to_string(), pool.session_activity(&l.address)))
                .collect::<std::collections::HashMap<_, _>>(),
            lanes
                .iter()
                .map(|l| (l.address.to_string(), pool.acp_configs(&l.address)))
                .collect::<std::collections::HashMap<_, _>>(),
            lanes
                .iter()
                .map(|l| (l.address.to_string(), pool.claude_catalog(&l.address)))
                .collect::<std::collections::HashMap<_, _>>(),
        )
    };

    for lane in lanes.iter_mut() {
        let path = std::path::Path::new(&lane.cwd);
        if path.exists() && path.join(".git").exists() {
            if lane.address.is_root() {
                lane.branch = crate::lane::commands::get_branch(path);
            } else {
                let status = crate::lane::commands::sub_status(path);
                lane.branch = status.branch.clone();
                lane.sub_status = Some(status);
            }
        }
        super::enrich::refresh_engine_session_id(lane);
        if let Some(act) = activity.get(&lane.address.to_string()) {
            super::enrich::apply_session_activity(lane, act);
        }
        if let Some(configs) = acp_configs.get(&lane.address.to_string()) {
            super::enrich::apply_acp_configs(lane, configs);
        }
        if let Some(catalog) = claude_catalogs.get(&lane.address.to_string()) {
            super::enrich::apply_claude_catalog(lane, catalog.as_ref());
        }
        apply_conversation_progress(state, lane);
    }

    // 並び順はここで最後に適用する（lanes_list と QUIC snapshot で並びを揃えるため）。
    crate::host::ledger::sort_lanes_by_ledger(state.vpdb.as_ref(), &state.repo_dir, &mut lanes)
        .await;

    lanes
}

/// repo 起動時に engine を起こし直す lane と、起こさずに置いておく軽量 worktree の振り分け。
#[derive(Debug, Default)]
pub(crate) struct StartupSpawnPlan {
    pub spawn: Vec<(crate::lane::commands::InactiveSubEntry, String)>,
    pub idle: Vec<crate::lane::commands::InactiveSubEntry>,
}

// agent の記録は daemon が lane を作った時だけ付き、`vp lane rm` / cleanup で消える。
// 記録が無い = engine を持たない軽量 worktree（`vp lane new` / 素の `git worktree add`）なので起こさない。
pub(crate) fn startup_spawn_plan(
    subs: Vec<crate::lane::commands::InactiveSubEntry>,
    recorded_agent: impl Fn(&str) -> Option<String>,
) -> StartupSpawnPlan {
    let mut plan = StartupSpawnPlan::default();
    for entry in subs {
        match recorded_agent(&entry.name) {
            Some(agent) => plan.spawn.push((entry, agent)),
            None => plan.idle.push(entry),
        }
    }
    plan
}

#[derive(Debug, Deserialize)]
pub struct CreateLaneReq {
    pub name: String,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

pub(crate) fn build_create_lane_req(name: &str, branch: &str, agent: &str) -> CreateLaneReq {
    CreateLaneReq {
        name: name.to_string(),
        agent: Some(agent.to_string()),
        cwd: None,
        branch: Some(branch.to_string()),
        base: None,
        model: None,
    }
}

/// `repo_dir` は生パスだが db の `repo_path` と registry key は正規化済パスなので、ここで畳む。
fn lane_db_key(state: &RepoState) -> String {
    crate::capability::normalize_path_key(std::path::Path::new(&state.repo_dir))
}

/// provision の途中で crash しても boot reconcile が heal できるよう、lane clone より先に永続する。
async fn persist_lane_intent(state: &Arc<RepoState>, key: &str, info: &LaneInfo) {
    let Some(db) = &state.vpdb else { return };
    let addr = info.address.to_string();
    if let Err(e) = db.upsert_lane(key, info).await {
        tracing::warn!("lane descriptor の db 永続に失敗 (作成は継続): {}", e);
    }
    if let Err(e) = db
        .upsert_lane_lifecycle(
            key,
            &addr,
            crate::repo::lane::LaneLifecycle::Provisioning.as_str(),
        )
        .await
    {
        tracing::warn!("lane_lifecycle=provisioning の db 永続に失敗: {}", e);
    }
}

/// ⚠️ 永続 descriptor は `Spawning` / `pid=None` に正規化する。`Running` のまま焼くと
/// repo 停止中も「稼働中」を主張し、`vp lane cleanup` の稼働 guard が見送りを止める。
async fn persist_lane_ready(state: &RepoState, key: &str, info: &LaneInfo) {
    let Some(db) = &state.vpdb else { return };
    let addr = info.address.to_string();
    let descriptor = LaneInfo {
        state: LaneState::Spawning,
        pid: None,
        ..info.clone()
    };
    if let Err(e) = db.upsert_lane(key, &descriptor).await {
        tracing::warn!("lane descriptor (確定) の db 永続に失敗: {}", e);
    }
    if let Err(e) = db
        .upsert_lane_lifecycle(key, &addr, crate::repo::lane::LaneLifecycle::Ready.as_str())
        .await
    {
        tracing::warn!("lane_lifecycle=ready の db 永続に失敗: {}", e);
    }
}

fn is_valid_adopt_agent(agent: &str) -> bool {
    crate::conversation::EngineKind::from_agent(agent).is_some() || agent == "shell"
}

/// `LanePool` の外で `.vp/lanes/<name>` に実在する sub worktree の path を返す。
pub(crate) fn find_adoptable_lightweight_sub(
    state: &RepoState,
    addr: &LaneAddress,
) -> Option<std::path::PathBuf> {
    if addr.is_root() || state.repo_dir.is_empty() {
        return None;
    }
    if !state.repo_name.is_empty() && addr.repo != state.repo_name {
        return None;
    }
    crate::lane::commands::find_sub_for_repo(std::path::Path::new(&state.repo_dir), &addr.name)
}

/// `LanePool` に未登録だが `.vp/lanes/<name>` に実在する軽量 worktree を、明示的な操作の時点で昇格登録する。
///
/// 既に `LanePool` に居る、または対象 worktree が実在しない場合は `Ok(false)` を返す（後続の既存経路が
/// `Lane not found: {addr}` を返す）。採用時は後続処理が途中でエラー終了しても未 reconcile / `Dead` 放置に
/// ならないよう、この関数内で `reconcile_lane` と `emit_lane_update` まで完了させる。
pub(crate) async fn ensure_lightweight_sub_adopted(
    state: &RepoState,
    addr: &LaneAddress,
    preferred_agent: Option<&str>,
    initial_root_mode: Option<crate::lane::session_registry::SessionMode>,
) -> Result<bool, String> {
    adopt_lightweight_sub_inner(state, addr, preferred_agent, initial_root_mode, true).await
}

async fn adopt_lightweight_sub_inner(
    state: &RepoState,
    addr: &LaneAddress,
    preferred_agent: Option<&str>,
    initial_root_mode: Option<crate::lane::session_registry::SessionMode>,
    reconcile_now: bool,
) -> Result<bool, String> {
    if state.lane_pool.read().await.contains(addr) {
        return Ok(false);
    }
    let Some(sub_path) = find_adoptable_lightweight_sub(state, addr) else {
        return Ok(false);
    };

    let lane_label = crate::repo::agent_spawner::lane_label(addr);
    let recorded_agent =
        crate::lane::agent_store::last(&addr.repo, &addr.name).filter(|a| is_valid_adopt_agent(a));
    let had_recorded_agent = recorded_agent.is_some();
    let existing_root_agent = crate::lane::session_registry::exists(&addr.repo, lane_label)
        .then(|| crate::lane::session_registry::root_snapshot(&addr.repo, lane_label))
        .flatten()
        .map(|root| root.agent)
        .filter(|a| is_valid_adopt_agent(a));
    let agent = recorded_agent
        .or(existing_root_agent)
        .or_else(|| {
            preferred_agent
                .map(str::trim)
                .filter(|a| is_valid_adopt_agent(a))
                .map(str::to_string)
        })
        .unwrap_or_else(crate::settings_file::default_lane_agent);

    let cwd = sub_path.to_string_lossy().into_owned();
    let created_at = ground_created_at(&cwd);
    let lane_id = crate::lane::lane_id::load_or_create(&addr.repo, &addr.name);

    let info = {
        let mut pool = state.lane_pool.write().await;
        if pool.contains(addr) {
            return Ok(false);
        }
        let mut root_is_gui = false;
        if initial_root_mode == Some(crate::lane::session_registry::SessionMode::Gui) {
            let should_init_root_gui =
                if !crate::lane::session_registry::exists(&addr.repo, lane_label) {
                    crate::conversation::EngineKind::from_agent(&agent)
                        .is_some_and(crate::conversation::EngineKind::chat_capable)
                } else if !had_recorded_agent {
                    // `vp lane new --model` や採用前の `session_set_title` が書いた未起動の単一 root (#1, conversation=None) も
                    // 無駄に TUI として残さず Gui に揃える（設定済みの model / title は set_root_mode が保持する）。
                    let reg = crate::lane::session_registry::load(&addr.repo, lane_label, &agent);
                    reg.sessions.len() == 1
                        && reg.sessions[0].key == reg.root
                        && reg.sessions[0].conversation.is_none()
                        && crate::conversation::EngineKind::from_agent(&reg.sessions[0].agent)
                            .is_some_and(crate::conversation::EngineKind::chat_capable)
                } else {
                    false
                };
            if should_init_root_gui {
                crate::lane::session_registry::set_root_mode(
                    &addr.repo,
                    lane_label,
                    &agent,
                    crate::lane::session_registry::SessionMode::Gui,
                )
                .map_err(|e| format!("軽量 lane の root mode 初期化に失敗（addr={addr}）: {e}"))?;
                root_is_gui = true;
            }
        }
        if !root_is_gui {
            root_is_gui = crate::lane::session_registry::root_mode(&addr.repo, lane_label)
                == crate::lane::session_registry::SessionMode::Gui;
        }
        if !had_recorded_agent {
            // `vp lane new --model` で先に書かれた model は、名指しの指定として残す。
            let prewritten = crate::lane::session_registry::exists(&addr.repo, lane_label)
                .then(|| crate::lane::session_registry::load(&addr.repo, lane_label, &agent))
                .and_then(|reg| reg.sessions.into_iter().find(|s| s.key == reg.root))
                .filter(|root| root.conversation.is_none())
                .and_then(|root| root.settings?.claude()?.model.clone());
            seed_unstarted_root(addr, &agent, prewritten.as_deref())?;
        }
        // TUI root の PTY が `reconcile_lane` で立ち上がるまでの窓で `Dead` と観測されないよう `Spawning` で登録する。
        let initial_state = if root_is_gui {
            LaneState::Running
        } else {
            LaneState::Spawning
        };
        let info = LaneInfo {
            id: lane_id,
            address: addr.clone(),
            state: initial_state,
            agent: agent.clone(),
            created_at,
            pid: None,
            cwd,
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        };
        pool.insert(info.clone());
        info
    };

    if let Err(e) = crate::lane::agent_store::record(&addr.repo, &addr.name, &agent) {
        tracing::warn!(
            "軽量 lane 採用時の agent 永続に失敗（次回起動時は自動 respawn されない）: addr={addr} agent={agent}: {e}"
        );
    }
    persist_lane_ready(state, &lane_db_key(state), &info).await;
    tracing::info!(
        "Lightweight sub adopted on-demand: addr={} agent={} initial_root_mode={:?}",
        addr,
        agent,
        initial_root_mode
    );
    if reconcile_now {
        state.reconcile_lane(addr).await;
        emit_lane_update(state, addr).await;
    }
    Ok(true)
}

/// まだ会話の無い root に、その engine の既定プロファイルを当てる。
///
/// 失敗したら lane を起こさないこと。権限の指定が欠けたまま、engine の緩い既定で始まる。
fn seed_unstarted_root(
    addr: &LaneAddress,
    agent: &str,
    explicit_model: Option<&str>,
) -> Result<(), String> {
    use crate::lane::session_registry as registry;
    let lane_label = crate::repo::agent_spawner::lane_label(addr);
    let reg = registry::load(&addr.repo, lane_label, agent);
    let Some(root) = reg.sessions.iter().find(|s| s.key == reg.root) else {
        return Ok(());
    };
    // 会話が残っていれば続きなので、名指しの model の軸だけを替える。ほかの軸（特に権限の mode）は残す。
    if root.conversation.is_some() {
        let kind = crate::conversation::EngineKind::from_agent(&root.agent)
            .filter(|_| root.agent == agent);
        let model = explicit_model.map(str::trim).filter(|m| !m.is_empty());
        let (Some(kind), Some(model)) = (kind, model) else {
            return Ok(());
        };
        return registry::update_settings(&addr.repo, lane_label, agent, root.key, |current| {
            current
                .and_then(|s| s.with_model(model))
                .or_else(|| crate::conversation::EngineSettings::from_model(kind, model.into()))
                .or_else(|| current.cloned())
        })
        .map(|_| ())
        .map_err(|e| format!("model を保存できません（addr={addr}）: {e}"));
    }
    let seed =
        crate::conversation::engine_profile::seed_for_new_session(&root.agent, explicit_model);
    registry::apply_seed(&addr.repo, lane_label, agent, root.key, seed)
        .map_err(|e| format!("初期設定を保存できないため lane を起動しません（addr={addr}）: {e}"))
}

async fn discard_lane_rows(state: &Arc<RepoState>, key: &str, addr: &LaneAddress) {
    let Some(db) = &state.vpdb else { return };
    let addr_str = addr.to_string();
    let _ = db.delete_lane(key, &addr_str).await;
    let _ = db.delete_lane_lifecycle(key, &addr_str).await;
}

/// ⚠️ `WiremsgStore::new` は独立した採番器を作るので、この局所 store を send に流用しない（第 2 writer になる）。
async fn leave_wire_threads(state: &Arc<RepoState>, addr: &LaneAddress) {
    let Some(db) = &state.vpdb else { return };
    let store =
        match crate::capability::WiremsgStore::new(std::sync::Arc::new(db.inner().clone())).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("wire store を開けず離脱を skip（nudge が残りうる）: {e}");
                return;
            }
        };
    let wire_addr = addr.wire_agent_address();
    match store.leave_all_threads(&wire_addr).await {
        Ok(0) => {}
        Ok(n) => tracing::info!("wire: {wire_addr} を {n} thread から離脱させた（lane 削除）"),
        Err(e) => tracing::warn!("wire 離脱に失敗（lane は削除済、nudge が残りうる）: {e}"),
    }
}

/// create 失敗時に pool の reservation と db の intent を必ず同時に落とす。
async fn abort_lane_creation(state: &Arc<RepoState>, key: &str, addr: &LaneAddress) {
    state.lane_pool.write().await.remove(addr);
    discard_lane_rows(state, key, addr).await;
}

type ForkFuture = std::pin::Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;

/// 新しい Sub-lane の最初の会話にする、分岐の作り方と設定。
pub(crate) struct ForkSeed {
    /// 新しい worktree の path を受け取り、そこを作業 directory とする会話に分岐して id を返す。
    pub fork: Box<dyn FnOnce(String) -> ForkFuture + Send>,
    pub settings: Option<crate::conversation::EngineSettings>,
}

pub(crate) async fn create_sub_orchestrated(
    state: &Arc<RepoState>,
    req: CreateLaneReq,
) -> Result<LaneInfo, String> {
    create_sub_seeded(state, req, None).await
}

/// 分岐した会話を root session とする Sub-lane を作る。分岐できなければ worktree ごと取り消す。
pub(crate) async fn create_forked_sub(
    state: &Arc<RepoState>,
    req: CreateLaneReq,
    seed: ForkSeed,
) -> Result<LaneInfo, String> {
    create_sub_seeded(state, req, Some(seed)).await
}

/// lane を公開する前に、分岐した会話を root session に記録する。公開が先だと、GUI が会話 id の無い
/// session の engine を起こし、新規の会話で上書きし得る。
async fn seed_forked_session(
    addr: &LaneAddress,
    agent: &str,
    cwd: &str,
    seed: ForkSeed,
) -> Result<(), String> {
    use crate::lane::session_registry as registry;
    let conversation = (seed.fork)(cwd.to_string()).await?;
    let label = crate::repo::agent_spawner::lane_label(addr);
    // 同じ名前の前の lane の台帳が残っていることがある（`git worktree remove` で畳むと消えない）。
    // 作り直さないと、前の lane の root session が開き、分岐した会話はその隣に埋もれる。
    registry::reset_to_single(
        &addr.repo,
        label,
        agent,
        registry::default_mode_for_agent(agent),
        Default::default(),
    )
    .map_err(|e| format!("新しい lane の台帳の作成に失敗: {e}"))?;
    let recorded = registry::set_conversation(&addr.repo, label, agent, 1, Some(&conversation))
        .map_err(|e| format!("分岐した会話の記録に失敗: {e}"))?;
    if !recorded {
        return Err(format!("分岐した会話の id が不正です: {conversation}"));
    }
    if let Some(settings) = seed.settings {
        registry::set_settings(&addr.repo, label, agent, 1, Some(settings))
            .map_err(|e| format!("分岐した会話の設定の記録に失敗: {e}"))?;
    }
    Ok(())
}

async fn create_sub_seeded(
    state: &Arc<RepoState>,
    req: CreateLaneReq,
    seed: Option<ForkSeed>,
) -> Result<LaneInfo, String> {
    if crate::resolve::is_world_dir(&state.repo_dir) {
        return Err("world runtime では git worktree sub-lane を作成できません".into());
    }
    if req.cwd.is_some() {
        crate::lane::config::validate_existing_sub_name(req.name.trim())?;
    } else {
        crate::lane::config::validate_sub_name(req.name.trim())?;
    }
    if let Some(model) = req.model.as_ref().filter(|m| !m.trim().is_empty())
        && !crate::lane::engine_model::is_valid_model(model.trim())
    {
        return Err(format!("model 名が不正です: {:?}", model.trim()));
    }

    let repo_id = state.repo_name.clone();
    let addr = LaneAddress::sub(&repo_id, &req.name);
    let agent: String = req
        .agent
        .as_deref()
        .map(str::to_string)
        .unwrap_or_else(crate::settings_file::default_lane_agent);

    if let Some(model) = req
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        && let Some(kind) = crate::conversation::EngineKind::from_agent(&agent)
            .filter(|kind| kind.takes_model_intent())
    {
        use crate::conversation::engine_profile::{ProfileAxis, validate_axis};
        validate_axis(kind, ProfileAxis::Model, model)?;
    }

    // 二重 create（lane watcher の loopback を含む）を防ぐため、確認と同じ write lock 内で placeholder を insert する。
    // ⚠️ 末尾の実 insert 前に return する全経路で reservation を除去しないと、その addr は二度と作れない。
    let lane_id = crate::lane::lane_id::load_or_create(&addr.repo, &req.name);
    {
        let mut pool = state.lane_pool.write().await;
        if pool.get(&addr).is_some() {
            return Err(format!("Lane {} already exists", addr));
        }
        pool.insert(LaneInfo {
            id: lane_id.clone(),
            address: addr.clone(),
            state: LaneState::Spawning,
            agent: agent.clone(),
            created_at: chrono::Utc::now().to_rfc3339(),
            pid: None,
            cwd: String::new(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        });
    }

    let db_key = lane_db_key(state);
    let intended_cwd = req.cwd.clone().unwrap_or_else(|| {
        crate::lane::config::repo_lanes_dir(std::path::Path::new(&state.repo_dir))
            .join(&req.name)
            .to_string_lossy()
            .into_owned()
    });
    persist_lane_intent(
        state,
        &db_key,
        &LaneInfo {
            id: lane_id.clone(),
            address: addr.clone(),
            state: LaneState::Spawning,
            agent: agent.clone(),
            created_at: chrono::Utc::now().to_rfc3339(),
            pid: None,
            cwd: intended_cwd,
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        },
    )
    .await;

    // spawn 失敗時、lane clone で作った dir は削除し、explicit cwd の dir は保護する。
    let (cwd, was_lane_cloned) = if let Some(c) = req.cwd {
        (c, false)
    } else {
        let branch = req
            .branch
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| crate::lane::config::default_branch_for(req.name.trim()));
        let repo_dir = state.repo_dir.clone();
        let name = req.name.clone();
        let branch_for_log = branch.clone();
        let base = req.base.clone().filter(|s| !s.trim().is_empty());
        let join = tokio::task::spawn_blocking(move || {
            crate::lane::commands::new_sub_in(
                std::path::Path::new(&repo_dir),
                &name,
                &branch,
                false,
                crate::lane::commands::Isolation::Worktree,
                base.as_deref(),
            )
        })
        .await;
        let result = match join {
            Ok(r) => r,
            Err(e) => {
                abort_lane_creation(state, &db_key, &addr).await;
                return Err(format!("lane task join: {}", e));
            }
        };
        // error message はそのまま流す（caller が "already exists" 等を substring 判定する）。
        let path_buf = match result {
            Ok(p) => p,
            Err(e) => {
                abort_lane_creation(state, &db_key, &addr).await;
                return Err(format!(
                    "lane clone failed (branch={}): {}",
                    branch_for_log, e
                ));
            }
        };
        tracing::info!(
            "Sub Lane clone: name={} branch={} dir={}",
            req.name,
            branch_for_log,
            path_buf.display()
        );
        (path_buf.to_string_lossy().into_owned(), true)
    };

    // 分岐した会話は、分岐元の設定を引き継ぐ（既定プロファイルで上書きしない）。
    let prepared = match seed {
        Some(seed) => seed_forked_session(&addr, &agent, &cwd, seed).await,
        // 新しい worktree は新しい会話で始める。同じ名前の前の lane の台帳は、`git worktree remove` では消えない。
        None if was_lane_cloned => crate::lane::session_registry::reset_to_single(
            &addr.repo,
            crate::repo::agent_spawner::lane_label(&addr),
            &agent,
            crate::lane::session_registry::default_mode_for_agent(&agent),
            crate::conversation::engine_profile::seed_for_new_session(&agent, req.model.as_deref()),
        )
        .map_err(|e| format!("初期設定を保存できないため lane を起動しません（addr={addr}）: {e}")),
        None => seed_unstarted_root(&addr, &agent, req.model.as_deref()),
    };
    if let Err(e) = prepared {
        if was_lane_cloned {
            let (repo_dir, name) = (state.repo_dir.clone(), req.name.clone());
            let removed = tokio::task::spawn_blocking(move || {
                crate::lane::commands::remove_sub_in(std::path::Path::new(&repo_dir), &name)
            })
            .await;
            if !matches!(removed, Ok(Ok(()))) {
                tracing::warn!("rollback: 準備に失敗した lane の削除に失敗 cwd={cwd}: {removed:?}");
            }
        }
        abort_lane_creation(state, &db_key, &addr).await;
        return Err(e);
    }

    // registry への永続は実 insert 確定後。spawn 前に書くと rollback が回収せず、同名再作成で engine を取り違える。
    let root_mode = crate::lane::session_registry::default_mode_for_agent(&agent);

    // PtySlot::spawn は openpty 等でブロッキングするので spawn_blocking で包む。
    // chat lane は PTY を立てない（engine は初回 submit で lazy spawn）。
    let (lane_state, pid) = if root_mode == crate::lane::session_registry::SessionMode::Gui {
        tracing::info!(
            "Sub Lane created as chat (PTY skip): addr={} agent={} cwd={}",
            addr,
            agent,
            cwd
        );
        (LaneState::Running, None)
    } else {
        let stand_for_spawn = agent.clone();
        let addr_for_spawn = addr.clone();
        let cwd_for_spawn = cwd.clone();
        let spawn_join = tokio::task::spawn_blocking(move || {
            let cmd = crate::repo::agent_spawner::build_agent_command(
                &stand_for_spawn,
                &addr_for_spawn,
                std::path::Path::new(&cwd_for_spawn),
            );
            crate::repo::agent_spawner::spawn_agent(&cmd, 120, 48)
        })
        .await;
        let spawn_result = match spawn_join {
            Ok(r) => r,
            Err(e) => {
                abort_lane_creation(state, &db_key, &addr).await;
                return Err(format!("PtySlot spawn task join: {}", e));
            }
        };
        match spawn_result {
            Ok((slot, term_rx)) => {
                let pid = slot.pid();
                let mut pool = state.lane_pool.write().await;
                pool.insert_pty_slot(addr.clone(), None, slot, term_rx);
                tracing::info!(
                    "Sub Lane spawned: addr={} agent={} cwd={} pid={}",
                    addr,
                    agent,
                    cwd,
                    pid
                );
                (LaneState::Running, Some(pid))
            }
            Err(e) => {
                // explicit cwd の dir は保護し、Dead で pool に記録する（sidebar に失敗が見える）。
                if was_lane_cloned {
                    tracing::warn!(
                        "Sub Lane spawn failed → rollback (lane clone で作った disk dir を削除): addr={} cwd={}: {}",
                        addr,
                        cwd,
                        e
                    );
                    let cwd_for_rm = cwd.clone();
                    let rm_result =
                        tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&cwd_for_rm))
                            .await;
                    match rm_result {
                        Ok(Ok(())) => tracing::info!("rollback: disk dir 削除成功 cwd={}", cwd),
                        Ok(Err(rm_err)) => tracing::warn!(
                            "rollback: disk dir 削除失敗 (orphan dir 残置) cwd={}: {}",
                            cwd,
                            rm_err
                        ),
                        Err(join_err) => {
                            tracing::warn!("rollback: rm task join 失敗 cwd={}: {}", cwd, join_err)
                        }
                    }
                    abort_lane_creation(state, &db_key, &addr).await;
                    return Err(format!("Sub Lane spawn failed (rollback executed): {}", e));
                }
                tracing::warn!(
                    "Sub Lane spawn failed (explicit cwd、 Dead で record): addr={} cwd={}: {}",
                    addr,
                    cwd,
                    e
                );
                (LaneState::Dead, None)
            }
        }
    };

    let info = LaneInfo {
        id: lane_id,
        address: addr.clone(),
        state: lane_state,
        agent: agent.clone(),
        created_at: chrono::Utc::now().to_rfc3339(),
        pid,
        cwd,
        sub_status: None,
        branch: None,
        cc_session_id: None,
        sessions: None,
        engine_session_id: None,
        agent_name: None,
        flow_state: None,
    };

    {
        let mut pool = state.lane_pool.write().await;
        pool.insert(info.clone());
    }

    // Dead 登録もここで Ready を書く。lifecycle は ground の生死で、dead を書くと boot reconcile が実在 worktree を消えた扱いにする。
    persist_lane_ready(state, &db_key, &info).await;

    // ⚠️ 実 insert 確定後に記録する（失敗した create が既存 lane の永続 agent を上書きしないため）。
    if let Err(e) = crate::lane::agent_store::record(&repo_id, &req.name, &agent) {
        tracing::warn!(
            "lane agent の永続に失敗（記録が無いので repo 再起動後はこの lane の engine を起こさない）: addr={addr} agent={agent}: {e}"
        );
    }

    {
        let lane_label = crate::repo::agent_spawner::lane_label(&addr);
        if let Err(e) =
            crate::lane::session_registry::set_root_mode(&addr.repo, lane_label, &agent, root_mode)
        {
            tracing::warn!(
                "既定レンズの永続失敗（次 boot は Tui 相当に退化）: addr={addr} mode={root_mode:?}: {e}"
            );
        }
    }

    if let Err(e) = state.system_event_tx.send(SystemEvent::Lane(Diff::Add {
        payload: info.clone(),
    })) {
        tracing::warn!(
            "SystemEvent::Lane(Diff::Add) broadcast failed: addr={} err={}",
            addr,
            e
        );
    }

    Ok(info)
}

#[derive(Debug, Serialize)]
pub struct DeletedLaneInfo {
    pub address: String,
    pub pid: Option<u32>,
    pub cleanup_status: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum DeleteLaneError {
    #[error("lead lane is fixed per repo and cannot be deleted (use repo shutdown instead)")]
    LeadCannotBeDeleted,
    #[error("Lane not found: {0}")]
    LaneNotFound(LaneAddress),
}

pub async fn delete_lane_orchestrated(
    state: &Arc<RepoState>,
    addr: LaneAddress,
    cleanup: bool,
) -> Result<DeletedLaneInfo, DeleteLaneError> {
    if addr.is_root() {
        return Err(DeleteLaneError::LeadCannotBeDeleted);
    }

    // remove() で pool 外へ出た PtySlot の drop で child が kill + wait される。
    let info = {
        let mut pool = state.lane_pool.write().await;
        pool.remove(&addr)
            .ok_or(DeleteLaneError::LaneNotFound(addr.clone()))?
    };
    let pid = info.pid;

    tracing::info!(
        "Lane delete orchestrated: addr={} pid={:?} (PtySlot dropped → child killed)",
        addr,
        pid
    );

    state.reconcile_terminal_pumps(&addr.to_string()).await;

    // state file は cleanup flag に関わらず消す。残すと同名 lane の再作成で旧 session / replay が蘇る。
    let lane_label = crate::repo::agent_spawner::lane_label(&addr).to_string();
    crate::lane::commands::clear_lane_state(&addr.repo, &lane_label);

    discard_lane_rows(state, &lane_db_key(state), &addr).await;

    // nudger は `to` の全員が ack するまで再掲示するので、消えた lane を宛先から退去させないと永久に鳴る。
    // `to` 自体は `reply` の宛先継承が読むので書き換えない。
    leave_wire_threads(state, &addr).await;

    let cleanup_status = if cleanup {
        let name = info.address.name.clone();
        let repo_root = std::path::PathBuf::from(&state.repo_dir);
        let result = tokio::task::spawn_blocking(move || {
            crate::lane::commands::remove_sub_in(&repo_root, &name)
        })
        .await;
        match result {
            Ok(Ok(())) => {
                tracing::info!("lane remove 成功: {}", addr);
                Some("cleaned".to_string())
            }
            Ok(Err(e)) => {
                tracing::warn!(
                    "lane remove 失敗 (lane は削除済、 dir 残置): {}: {}",
                    addr,
                    e
                );
                Some("dir_retained_remove_failed".to_string())
            }
            Err(e) => {
                tracing::warn!("lane task join: {}", e);
                Some("dir_retained_join_failed".to_string())
            }
        }
    } else {
        None
    };

    if let Err(e) = state
        .system_event_tx
        .send(SystemEvent::Lane(Diff::Remove { id: addr.clone() }))
    {
        tracing::warn!(
            "SystemEvent::Lane(Diff::Remove) broadcast failed: addr={} err={}",
            addr,
            e
        );
    }

    Ok(DeletedLaneInfo {
        address: addr.to_string(),
        pid,
        cleanup_status,
    })
}

const RESTART_MAX_ATTEMPTS: u32 = 3;
const RESTART_BACKOFF_MS: [u64; 2] = [200, 500];

pub(crate) async fn emit_lane_update(state: &RepoState, addr: &LaneAddress) {
    let (mut info, activity, acp_configs, claude_catalog) = {
        let pool = state.lane_pool.read().await;
        let Some(info) = pool.get(addr).cloned() else {
            return;
        };
        (
            info,
            pool.session_activity(addr),
            pool.acp_configs(addr),
            pool.claude_catalog(addr),
        )
    };
    super::enrich::refresh_engine_session_id(&mut info);
    super::enrich::apply_session_activity(&mut info, &activity);
    super::enrich::apply_acp_configs(&mut info, &acp_configs);
    super::enrich::apply_claude_catalog(&mut info, claude_catalog.as_ref());
    apply_conversation_progress(state, &mut info);
    if let Err(e) = state
        .system_event_tx
        .send(SystemEvent::Lane(Diff::Update { payload: info }))
    {
        tracing::warn!(
            "SystemEvent::Lane(Diff::Update) broadcast failed: addr={} err={}",
            addr,
            e
        );
    }
}

fn apply_conversation_progress(state: &RepoState, lane: &mut LaneInfo) {
    let address = lane.address.canonical();
    if let Some(view) = lane.sessions.as_mut() {
        for session in &mut view.sessions {
            session.progress = state
                .topic_router
                .conversation_progress
                .view(&address, session.key);
        }
    }
}

pub async fn restart_lane_orchestrated(
    state: &Arc<RepoState>,
    addr: LaneAddress,
) -> Result<serde_json::Value, String> {
    adopt_lightweight_sub_inner(state, &addr, None, None, false).await?;
    // ⚠️ `drop_root_entities` も reconcile も不在で静かに返るので、実在確認はここでしかできない。
    drop_closing_shells(state, &addr, |pool| {
        if !pool.contains(&addr) {
            return Err(format!("Lane not found: {addr}"));
        }
        pool.drop_root_entities(&addr);
        Ok(())
    })
    .await?;
    converge_lane(state, addr).await
}

pub async fn reset_lane_orchestrated(
    state: &Arc<RepoState>,
    addr: LaneAddress,
) -> Result<serde_json::Value, String> {
    adopt_lightweight_sub_inner(state, &addr, None, None, false).await?;
    drop_closing_shells(state, &addr, |pool| pool.reset_lane(&addr))
        .await
        .map_err(|e| e.to_string())?;
    converge_lane(state, addr).await
}

/// engine を落とし、一緒に終わった shell と、出していた次の発話の候補と、待っていた発話を client で閉じる。
/// 意図して落とすと pump も止まるので、`EngineExited` は client に届かない。
pub(crate) async fn drop_closing_shells<T>(
    state: &RepoState,
    addr: &LaneAddress,
    drop_engines: impl FnOnce(&mut super::LanePool) -> T,
) -> T {
    let (result, ended, withdrawn, queues) = {
        let mut pool = state.lane_pool.write().await;
        let mut ended = pool.lane_running_shells(addr);
        let mut withdrawn = pool.lane_prompt_suggestions(addr);
        let mut queues = pool.lane_send_queues(addr);
        let result = drop_engines(&mut pool);
        let alive = pool.lane_running_shells(addr);
        ended.retain(|(key, _)| !alive.iter().any(|(k, _)| k == key));
        withdrawn.retain(|(key, _)| !alive.iter().any(|(k, _)| k == key));
        queues.retain(|(key, _)| !alive.iter().any(|(k, _)| k == key));
        (result, ended, withdrawn, queues)
    };
    // 落としている間に届いた候補も残さないよう、出していたかを問わず取り下げる。
    for (session, suggestions) in withdrawn {
        suggestions.retire();
        crate::repo::conversation_pump::deliver_suggestion(
            &state.topic_router,
            &addr.canonical(),
            session,
            &suggestions,
        )
        .await;
    }
    for (session, queue) in queues {
        queue.clear();
        crate::repo::conversation_pump::deliver_send_queue(
            &state.topic_router,
            &addr.canonical(),
            session,
            &queue,
        )
        .await;
    }
    for (session, shells) in ended {
        for event in shells {
            state
                .topic_router
                .route(crate::protocol::RepoMessage::ConversationEvent {
                    lane: addr.canonical(),
                    session,
                    event: crate::conversation::stopped_shell(event),
                    context_breakdown: Vec::new(),
                    checkpoint: None,
                })
                .await;
        }
    }
    result
}

/// `reconcile_lane` は冪等なので、再試行はもう一度呼ぶだけでよい。
async fn converge_lane(
    state: &Arc<RepoState>,
    addr: LaneAddress,
) -> Result<serde_json::Value, String> {
    let mut last_err: Option<String> = None;
    for attempt in 0..RESTART_MAX_ATTEMPTS {
        let r = state.reconcile_lane(&addr).await;
        if r.failed == 0 {
            let pid = state
                .lane_pool
                .read()
                .await
                .get(&addr)
                .and_then(|i| i.pid)
                .unwrap_or(0);
            let is_chat = {
                let pool = state.lane_pool.read().await;
                pool.contains(&addr)
                    && pool.root_mode(&addr) == crate::lane::session_registry::SessionMode::Gui
            };
            if is_chat {
                let mut pool = state.lane_pool.write().await;
                if let Err(e) = pool
                    .ensure_chat_engine_reported(&addr, None, &state.topic_router)
                    .await
                {
                    tracing::warn!(
                        "restart_lane: chat engine eager spawn 失敗（次 submit で再試行）: {e}"
                    );
                }
            }
            tracing::info!(
                "Lane restart OK: addr={} new_pid={} attempts={}",
                addr,
                pid,
                attempt + 1
            );
            emit_lane_update(state, &addr).await;
            return Ok(serde_json::json!({
                "restarted": addr.to_string(),
                "pid": pid,
                "attempts": attempt + 1,
            }));
        }
        tracing::warn!(
            "Lane restart attempt {}/{} failed: addr={} failed_spawns={}",
            attempt + 1,
            RESTART_MAX_ATTEMPTS,
            addr,
            r.failed
        );
        last_err = Some(
            r.last_error
                .unwrap_or_else(|| format!("{} 件の slot が立ち上がりませんでした", r.failed)),
        );
        if attempt < RESTART_MAX_ATTEMPTS - 1 {
            let backoff = RESTART_BACKOFF_MS[attempt as usize];
            tokio::time::sleep(Duration::from_millis(backoff)).await;
        }
    }

    Err(last_err.unwrap_or_else(|| "unknown restart failure".to_string()))
}

#[cfg(test)]
mod core_tests {

    use super::*;

    #[tokio::test]
    async fn spawn_failure_after_restart_reaches_the_conversation_topic() {
        use crate::conversation::ConversationEvent;
        use crate::lane::session_registry::SessionMode;
        use crate::protocol::RepoMessage;

        let isolated = crate::test_env::state_dir_async().await;
        let state = crate::repo::state::build_test_app_state().await;
        let addr =
            crate::repo::state::insert_test_lane(&state, "spawn-restart", SessionMode::Gui).await;
        {
            let mut pool = state.lane_pool.write().await;
            let mut lane = pool.get(&addr).unwrap().clone();
            lane.cwd = isolated
                .path()
                .join("missing-cwd")
                .to_string_lossy()
                .into_owned();
            pool.insert(lane);
        }
        let (_, mut rx) = state
            .topic_router
            .subscribe("repo/conversation/data/spawn-restart~lane~lead/event")
            .await;
        converge_lane(&state, addr.clone()).await.unwrap();
        assert!(
            matches!(rx.try_recv(), Ok((_, RepoMessage::ConversationEvent {
            lane, session: 1, event: ConversationEvent::Error { message }, ..
        })) if lane == addr.canonical() && !message.is_empty())
        );
        assert!(rx.try_recv().is_err());
    }

    fn sub(name: &str) -> crate::lane::commands::InactiveSubEntry {
        crate::lane::commands::InactiveSubEntry {
            name: name.to_string(),
            path: format!("/repo/.vp/lanes/{name}"),
            branch: None,
        }
    }

    #[test]
    fn startup_respawns_only_lanes_the_daemon_created() {
        // agent の記録は daemon が lane を作った時（create_sub_orchestrated）だけ付く。
        // `vp lane new` や素の `git worktree add` で作った軽量 worktree には無い。
        let recorded = |name: &str| (name == "engine-lane").then(|| "codex".to_string());
        let plan = startup_spawn_plan(vec![sub("engine-lane"), sub("bare-worktree")], recorded);

        let spawned: Vec<(&str, &str)> = plan
            .spawn
            .iter()
            .map(|(e, agent)| (e.name.as_str(), agent.as_str()))
            .collect();
        assert_eq!(
            spawned,
            vec![("engine-lane", "codex")],
            "記録された agent で respawn する（既定 agent に化けない）"
        );
        let idle: Vec<&str> = plan.idle.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            idle,
            vec!["bare-worktree"],
            "記録の無い worktree は engine を起こさず、そのまま置いておく"
        );
    }

    fn req(name: &str) -> CreateLaneReq {
        CreateLaneReq {
            name: name.to_string(),
            agent: None,
            cwd: None,
            branch: None,
            base: None,
            model: None,
        }
    }

    #[tokio::test]
    async fn build_lanes_snapshot_empty_when_pool_and_disk_empty() {
        let state = crate::repo::state::build_test_app_state().await;
        let lanes = build_lanes_snapshot(&state).await;
        assert!(
            lanes.is_empty(),
            "LanePool 空 + sub worktree 不在なら snapshot は空 (merge は intended sub 限定)"
        );
    }

    #[tokio::test]
    async fn sidebar_progress_survives_without_conversation_subscribers() {
        use crate::conversation::ConversationEvent;
        let _guard = crate::test_env::state_dir_async().await;
        let state = crate::repo::state::build_test_app_state().await;
        let addr = crate::repo::state::insert_test_lane(
            &state,
            "vp",
            crate::lane::session_registry::SessionMode::Gui,
        )
        .await;
        let (tx, rx) = tokio::sync::broadcast::channel(4);
        let pump = crate::repo::conversation_pump::spawn_lane_conversation_pump(
            addr.canonical(),
            1,
            rx,
            state.topic_router.clone(),
            None,
            std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        tx.send(ConversationEvent::PermissionRequest {
            request_id: "permission-1".into(),
            tool_name: "Bash".into(),
            input: serde_json::json!({"command":"cargo test"}),
            display_name: None,
            description: None,
            tool_use_id: None,
            suggestions: Vec::new(),
        })
        .unwrap();
        drop(tx);
        pump.await.unwrap();
        let lanes = build_lanes_snapshot(&state).await;
        let wire = serde_json::to_value(&lanes[0]).unwrap();
        assert_eq!(
            wire["sessions"]["sessions"][0]["progress"]["phase"],
            "requesting"
        );
        assert!(
            wire["sessions"]["sessions"][0]["progress"]["now"]
                .as_str()
                .unwrap()
                .contains("Bash")
        );
    }

    #[test]
    fn ground_created_at_is_stable_across_calls() {
        let dir = std::env::temp_dir().join(format!("vp-ground-ts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.to_string_lossy().to_string();

        let first = ground_created_at(&path);
        let second = ground_created_at(&path);
        assert!(!first.is_empty(), "実在 dir では値が取れる");
        assert_eq!(
            first, second,
            "呼ぶたびに変わってはいけない（指紋が汚れる）"
        );

        assert!(ground_created_at("/nonexistent/vp-ground-ts").is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn create_rejects_reserved_main_name() {
        let state = crate::repo::state::build_test_app_state().await;
        for reserved in ["lead", "main", "root", "conductor"] {
            let err = create_sub_orchestrated(&state, req(reserved))
                .await
                .expect_err("予約名は Err");
            assert!(
                err.contains(reserved) && err.contains("reserved"),
                "error message が予約名（{reserved}）である旨を伝える: {}",
                err
            );
        }
    }

    #[tokio::test]
    async fn create_rejects_empty_name() {
        let state = crate::repo::state::build_test_app_state().await;
        let err = create_sub_orchestrated(&state, req("   "))
            .await
            .expect_err("name 空白のみは Err");
        assert!(
            err.contains("empty"),
            "error message に name 必須を含む: {}",
            err
        );
    }

    #[tokio::test]
    async fn create_rejects_unsafe_name_at_the_door() {
        let state = crate::repo::state::build_test_app_state().await;
        for bad in ["../etc/passwd", "foo bar", "foo;rm", ".hidden", "-leading"] {
            let err = create_sub_orchestrated(&state, req(bad))
                .await
                .expect_err("不正な名前は Err");
            assert!(
                err.contains("invalid sub name"),
                "入口の gate が弾く ({bad}): {err}"
            );
        }
    }

    #[tokio::test]
    async fn create_rejects_second_when_reservation_present() {
        let mut state = crate::repo::state::build_test_app_state().await;
        // basename ではなく runtime の登録名を衝突判定にも使う。
        Arc::get_mut(&mut state).unwrap().repo_name = "registered-name".into();
        let addr = LaneAddress::sub("registered-name", "dup");
        {
            let mut pool = state.lane_pool.write().await;
            pool.insert(LaneInfo {
                id: Default::default(),
                address: addr.clone(),
                state: LaneState::Spawning,
                agent: "claude".to_string(),
                created_at: "2026-07-13T00:00:00Z".to_string(),
                pid: None,
                cwd: String::new(),
                sub_status: None,
                branch: None,
                cc_session_id: None,
                sessions: None,
                engine_session_id: None,
                agent_name: None,
                flow_state: None,
            });
        }
        let err = create_sub_orchestrated(&state, req("dup"))
            .await
            .expect_err("Spawning reservation 中の同 addr create は Err");
        assert!(
            err.contains("already exists"),
            "reservation 衝突は 'already exists' を返す (clone/spawn 前に弾く): {}",
            err
        );
        let pool = state.lane_pool.read().await;
        assert!(
            pool.get(&addr)
                .is_some_and(|l| l.state == LaneState::Spawning),
            "placeholder は Spawning のまま (2 個目が上書きしていない)"
        );
    }

    #[test]
    fn daemon_entry_maps_args_into_create_req() {
        let req = build_create_lane_req("sub", "mako/sub", "codex");
        assert_eq!(req.name, "sub");
        assert_eq!(req.branch.as_deref(), Some("mako/sub"));
        assert_eq!(req.agent.as_deref(), Some("codex"));
        assert!(req.cwd.is_none(), "Daemon 入口は cwd を受け取らない");
        assert!(req.base.is_none(), "Daemon 入口は base を受け取らない");
        assert!(req.model.is_none(), "Daemon 入口は model を受け取らない");
    }

    #[tokio::test]
    async fn world_refuses_sub_creation_before_any_side_effect() {
        let _state_dir = crate::test_env::state_dir_async().await;
        let dir = crate::config::Config::normalize_path(&vp_paths::vp_config_dir());
        let state = crate::repo::state::build_test_app_state_with(&dir, None).await;
        // cwd 指定でも同じ門を通る。session 追加は別の既存 API。
        let mut request = req("world-child");
        request.cwd = Some("/nonexistent/world-child".into());
        let error = create_sub_orchestrated(&state, request).await.unwrap_err();
        assert!(error.contains("world runtime"), "{error}");
        assert!(state.lane_pool.read().await.list().is_empty());
    }

    #[tokio::test]
    async fn failed_create_leaves_no_lane_rows() {
        // session_registry の検査が vp_state_dir() を読むため隔離する。
        let _state_dir = crate::test_env::state_dir_async().await;
        let db = std::sync::Arc::new(crate::db::VpDb::connect_mem().await.unwrap());
        db.define_schema().await.unwrap();

        let repo = std::env::temp_dir().join(format!("vp-test-rollback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(&repo).unwrap();
        let repo_dir = repo.to_string_lossy().to_string();

        let state =
            crate::repo::state::build_test_app_state_with(&repo_dir, Some(db.clone())).await;

        let res = create_sub_orchestrated(&state, req("ghost")).await;
        assert!(
            res.is_err(),
            "git repo でない repo の clone は失敗する: {res:?}"
        );

        assert!(
            db.list_lanes().await.unwrap().is_empty(),
            "失敗した create の descriptor は db に残らない"
        );
        assert!(
            db.list_lane_lifecycles().await.unwrap().is_empty(),
            "失敗した create の lane_lifecycle は db に残らない"
        );
        assert!(
            !crate::lane::config::repo_lanes_dir(&repo)
                .join("ghost")
                .exists(),
            "失敗した create の worktree dir は残らない"
        );
        assert!(
            state.lane_pool.read().await.list().is_empty(),
            "失敗した create の Spawning placeholder は残らない"
        );
        let repo_id = repo.file_name().unwrap().to_string_lossy();
        assert!(
            !crate::lane::session_registry::exists(&repo_id, "ghost"),
            "失敗した create は session_registry file を残さない"
        );

        let _ = std::fs::remove_dir_all(&repo);
    }

    #[tokio::test]
    async fn lane_intent_bracket_writes_then_clears_rows() {
        let db = std::sync::Arc::new(crate::db::VpDb::connect_mem().await.unwrap());
        db.define_schema().await.unwrap();
        let state =
            crate::repo::state::build_test_app_state_with("/tmp/vp-intent", Some(db.clone())).await;
        let key = lane_db_key(&state);
        let addr = LaneAddress::sub("vp-intent", "sub");

        let mut info = LaneInfo {
            id: Default::default(),
            address: addr.clone(),
            state: LaneState::Spawning,
            agent: "claude".to_string(),
            created_at: "2026-07-22T00:00:00Z".to_string(),
            pid: None,
            cwd: "/tmp/vp-intent/.vp/lanes/sub".to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        };

        persist_lane_intent(&state, &key, &info).await;
        let rows = db.list_lanes().await.unwrap();
        assert_eq!(rows.len(), 1, "descriptor が永続される: {rows:?}");
        assert_eq!(rows[0].1.address, addr);
        let lifecycles = db.list_lane_lifecycles().await.unwrap();
        assert_eq!(lifecycles.len(), 1);
        assert_eq!(lifecycles[0].2, "provisioning", "enter は provisioning");

        info.cwd = "/tmp/vp-intent/.vp/lanes/sub-real".to_string();
        info.state = LaneState::Running;
        info.pid = Some(4242);
        persist_lane_ready(&state, &key, &info).await;
        let rows = db.list_lanes().await.unwrap();
        assert_eq!(rows.len(), 1, "行は増えない (upsert): {rows:?}");
        assert_eq!(rows[0].1.cwd, info.cwd, "確定 cwd で上書きされる");
        assert_eq!(
            rows[0].1.state,
            LaneState::Spawning,
            "descriptor は稼働を主張しない"
        );
        assert!(rows[0].1.pid.is_none(), "descriptor に pid を焼かない");
        assert_eq!(
            db.list_lane_lifecycles().await.unwrap()[0].2,
            "ready",
            "exit は ready"
        );

        discard_lane_rows(&state, &key, &addr).await;
        assert!(
            db.list_lanes().await.unwrap().is_empty()
                && db.list_lane_lifecycles().await.unwrap().is_empty(),
            "回収後は行が残らない"
        );
    }

    #[tokio::test]
    async fn delete_lane_clears_persisted_rows() {
        let db = std::sync::Arc::new(crate::db::VpDb::connect_mem().await.unwrap());
        db.define_schema().await.unwrap();
        let state =
            crate::repo::state::build_test_app_state_with("/tmp/vp-delete", Some(db.clone())).await;
        let addr = LaneAddress::sub("vp-delete", "sub");
        let info = LaneInfo {
            id: Default::default(),
            address: addr.clone(),
            state: LaneState::Running,
            agent: "claude".to_string(),
            created_at: "2026-07-22T00:00:00Z".to_string(),
            pid: None,
            cwd: "/tmp/vp-delete/.vp/lanes/sub".to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        };
        state.lane_pool.write().await.insert(info.clone());
        persist_lane_ready(&state, &lane_db_key(&state), &info).await;
        assert_eq!(db.list_lanes().await.unwrap().len(), 1, "前提: 行がある");

        delete_lane_orchestrated(&state, addr, false)
            .await
            .expect("delete 成功");

        assert!(
            db.list_lanes().await.unwrap().is_empty(),
            "lane 削除で descriptor が回収される (ghost 行を残さない)"
        );
        assert!(
            db.list_lane_lifecycles().await.unwrap().is_empty(),
            "lane 削除で lifecycle も回収される"
        );
    }

    #[tokio::test]
    async fn delete_lane_leaves_wire_threads() {
        let db = std::sync::Arc::new(crate::db::VpDb::connect_mem().await.unwrap());
        db.define_schema().await.unwrap();
        let state =
            crate::repo::state::build_test_app_state_with("/tmp/vp-wire-leave", Some(db.clone()))
                .await;

        let addr = LaneAddress::sub("vp-wire-leave", "sub");
        let doomed = addr.wire_agent_address();
        assert_eq!(
            doomed, "agent@vp-wire-leave/sub",
            "前提: 離脱させる宛先の形"
        );

        let store = crate::capability::WiremsgStore::new(std::sync::Arc::new(db.inner().clone()))
            .await
            .expect("wire store");

        let cmd = store
            .send_root(
                "agent@vp-wire-leave",
                &["agent@vpcode/lead".to_string(), doomed.clone()],
                serde_json::json!({"category": "command", "text": "設計これで進めます"}),
            )
            .await
            .expect("command send");
        store.ack(&cmd.id, "agent@vpcode/lead").await.expect("ack");

        let other = store
            .send_root(
                "agent@vp-wire-leave",
                &["agent@other/lane".to_string()],
                serde_json::json!({"category": "command", "text": "別件"}),
            )
            .await
            .expect("other send");

        let pending = store.unacked_commands().await.expect("unacked");
        assert_eq!(pending.len(), 2, "前提: 2 件とも未 ack で残っている");
        let doomed_pending: Vec<_> = pending
            .iter()
            .find(|(m, _)| m.id == cmd.id)
            .expect("対象 command")
            .1
            .clone();
        assert_eq!(
            doomed_pending,
            vec![doomed.clone()],
            "前提: 消える宛先だけが未 ack で残り、nudge が止まらない"
        );

        let info = LaneInfo {
            id: Default::default(),
            address: addr.clone(),
            state: LaneState::Running,
            agent: "claude".to_string(),
            created_at: "2026-09-10T00:00:00Z".to_string(),
            pid: None,
            cwd: "/tmp/vp-wire-leave/.vp/lanes/sub".to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        };
        state.lane_pool.write().await.insert(info.clone());
        persist_lane_ready(&state, &lane_db_key(&state), &info).await;

        delete_lane_orchestrated(&state, addr, false)
            .await
            .expect("delete 成功");

        let after = store.unacked_commands().await.expect("unacked after");
        assert!(
            !after.iter().any(|(m, _)| m.id == cmd.id),
            "削除した lane 宛の command は pending から外れる（= nudge が止まる）"
        );
        let other_pending = after
            .iter()
            .find(|(m, _)| m.id == other.id)
            .expect("無関係な command は pending に残る");
        assert_eq!(
            other_pending.1,
            vec!["agent@other/lane".to_string()],
            "離脱は宛先単位 — 無関係な未 ack を薙がない"
        );

        let hist = store.history_for_agent(&doomed, 10).await.expect("history");
        let kept = hist
            .iter()
            .find(|m| m.id == cmd.id)
            .expect("削除後も履歴からは引ける");
        assert!(
            kept.to.contains(&doomed),
            "`to` は書き換えない（履歴であり reply の宛先継承が読む）"
        );

        let before = store.unacked_commands().await.expect("unacked before root");
        delete_lane_orchestrated(&state, LaneAddress::root("vp-wire-leave"), false)
            .await
            .expect_err("root は削除できない");
        let after_root = store.unacked_commands().await.expect("unacked after root");
        assert_eq!(
            before.len(),
            after_root.len(),
            "root 削除の early return は wire を触らない（conductor を巻き添えにしない）"
        );
    }

    #[tokio::test]
    async fn a_new_sub_starts_from_the_profile_or_not_at_all() {
        let isolated = crate::test_env::state_dir_async().await;
        crate::settings_file::set_for_test(concat!(
            "engine-profiles {\n",
            "    profile engine=claude model=opus effort=high mode=plan\n",
            "}\n",
        ));
        let tmp = tempfile::tempdir().unwrap();
        let state =
            crate::repo::state::build_test_app_state_with(&tmp.path().to_string_lossy(), None)
                .await;
        let request = |name: &str, model: Option<&str>| {
            let cwd = tmp.path().join(name);
            std::fs::create_dir_all(&cwd).unwrap();
            CreateLaneReq {
                cwd: Some(cwd.to_string_lossy().into()),
                model: model.map(Into::into),
                ..build_create_lane_req(name, "wip/x", "claude")
            }
        };
        let root = |name: &str| {
            let entry = crate::lane::session_registry::load(&state.repo_name, name, "claude")
                .sessions
                .remove(0);
            (
                serde_json::to_value(entry.settings).unwrap(),
                entry.permission_mode,
            )
        };
        create_sub_orchestrated(&state, request("plain", None))
            .await
            .expect("作れる");
        assert_eq!(
            root("plain"),
            (
                serde_json::json!({"claude": {"model": "opus", "effort": "high"}}),
                Some("plan".into())
            )
        );
        create_sub_orchestrated(&state, request("named", Some("sonnet")))
            .await
            .expect("作れる");
        assert_eq!(root("named").0["claude"]["model"], "sonnet");
        assert_eq!(root("named").1.as_deref(), Some("plan"));

        // 作りかけで終わった同名の lane の設定は引き継がない。
        crate::lane::session_registry::reset_to_single(
            &state.repo_name,
            "again",
            "claude",
            crate::lane::session_registry::SessionMode::Gui,
            crate::conversation::SessionSeed {
                settings: crate::conversation::EngineSettings::from_model(
                    crate::conversation::EngineKind::Claude,
                    "old".into(),
                ),
                permission_mode: Some("auto".into()),
                start_model: None,
            },
        )
        .unwrap();
        create_sub_orchestrated(&state, request("again", None))
            .await
            .expect("作れる");
        assert_eq!(root("again"), root("plain"));

        // 台帳の置き場を塞ぐ。
        let sessions = crate::config::vp_state_dir().join("conversation_sessions");
        assert!(sessions.starts_with(isolated.path()));
        std::fs::remove_dir_all(&sessions).unwrap();
        std::fs::write(&sessions, "").unwrap();
        let err = create_sub_orchestrated(&state, request("unsaved", None))
            .await
            .unwrap_err();
        assert!(err.contains("初期設定"), "{err}");
        let addr = LaneAddress::sub(&state.repo_name, "unsaved");
        assert!(
            !state.lane_pool.read().await.contains(&addr),
            "権限の指定を失った lane を残さない"
        );
    }

    #[tokio::test]
    async fn naming_a_model_for_a_continued_root_keeps_its_other_axes() {
        use crate::lane::session_registry as registry;
        let _state_dir = crate::test_env::state_dir_async().await;
        let repo = "vptest-continued";
        let continued = |lane: &str, agent: &str, settings: serde_json::Value, id: &str| {
            registry::reset_to_single(
                repo,
                lane,
                agent,
                registry::SessionMode::Gui,
                crate::conversation::SessionSeed {
                    settings: Some(serde_json::from_value(settings).unwrap()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(registry::set_conversation(repo, lane, agent, 1, Some(id)).unwrap());
        };
        let saved = |lane: &str| {
            let root = registry::load(repo, lane, "claude").sessions.remove(0);
            serde_json::to_value(root.settings).unwrap()
        };
        let claude_id = "11111111-1111-1111-1111-111111111111";
        continued(
            "c",
            "claude",
            serde_json::json!({"claude": {"model": "opus", "effort": "high", "output_style": "Concise"}}),
            claude_id,
        );
        seed_unstarted_root(&LaneAddress::sub(repo, "c"), "claude", Some("sonnet")).unwrap();
        assert_eq!(
            saved("c"),
            serde_json::json!({"claude": {"model": "sonnet", "effort": "high", "output_style": "Concise"}})
        );

        continued(
            "a",
            "agy",
            serde_json::json!({"agy": {"model": "x", "thought_level": "high", "mode": "plan"}}),
            "conv-1",
        );
        seed_unstarted_root(&LaneAddress::sub(repo, "a"), "agy", Some("y")).unwrap();
        assert_eq!(
            saved("a"),
            serde_json::json!({"agy": {"model": "y", "thought_level": "high", "mode": "plan"}}),
            "権限の指定を失わない"
        );

        let before = saved("c");
        seed_unstarted_root(&LaneAddress::sub(repo, "c"), "agy", Some("gemini")).unwrap();
        assert_eq!(saved("c"), before, "別の engine の model を当てない");
    }

    #[tokio::test]
    async fn a_spoken_leftover_neither_blocks_a_new_sub_nor_loses_a_continued_one() {
        use crate::lane::session_registry as registry;
        let _state_dir = crate::test_env::state_dir_async().await;
        crate::settings_file::set_for_test(
            "engine-profiles {\n    profile engine=claude effort=high mode=plan\n}\n",
        );
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("vptest-leftover");
        std::fs::create_dir_all(repo.join(".vp")).unwrap();
        for args in [
            &["init", "-q", "-b", "nightly"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        ] {
            crate::lane::commands::run_git_in(&repo, args).unwrap();
        }
        std::fs::write(repo.join(".vp.kdl"), "base-ref \"nightly\"\n").unwrap();
        let state =
            crate::repo::state::build_test_app_state_with(&repo.to_string_lossy(), None).await;
        let old = "11111111-1111-1111-1111-111111111111";
        let request = |name: &str| CreateLaneReq {
            model: Some("sonnet".into()),
            ..build_create_lane_req(
                name,
                &crate::lane::config::default_branch_for(name),
                "claude",
            )
        };
        let root = |name: &str| {
            let reg = registry::load(&state.repo_name, name, "claude");
            assert_eq!(reg.sessions.len(), 1);
            reg.sessions.into_iter().next().unwrap()
        };
        for name in ["fresh", "kept"] {
            registry::reset_to_single(
                &state.repo_name,
                name,
                "claude",
                registry::SessionMode::Gui,
                Default::default(),
            )
            .unwrap();
            registry::set_conversation(&state.repo_name, name, "claude", 1, Some(old)).unwrap();
        }

        create_sub_orchestrated(&state, request("fresh"))
            .await
            .expect("作れる");
        let entry = root("fresh");
        assert_eq!(
            entry.conversation, None,
            "新しい worktree は新しい会話で始める"
        );
        assert_eq!(entry.permission_mode.as_deref(), Some("plan"));
        assert_eq!(
            serde_json::to_value(entry.settings).unwrap(),
            serde_json::json!({"claude": {"model": "sonnet", "effort": "high"}})
        );

        let cwd = tmp.path().join("kept");
        std::fs::create_dir_all(&cwd).unwrap();
        create_sub_orchestrated(
            &state,
            CreateLaneReq {
                cwd: Some(cwd.to_string_lossy().into()),
                ..request("kept")
            },
        )
        .await
        .expect("作れる");
        let entry = root("kept");
        assert_eq!(entry.conversation.as_deref(), Some(old), "続きは会話を保つ");
        assert_eq!(entry.permission_mode, None);
        assert_eq!(
            serde_json::to_value(entry.settings).unwrap(),
            serde_json::json!({"claude": {"model": "sonnet"}}),
            "名指しの model は続きにも当てる"
        );
    }

    #[tokio::test]
    async fn forked_sub_starts_from_the_branch_and_rolls_back_when_it_fails() {
        let _state_dir = crate::test_env::state_dir_async().await;
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("vptest-forked-sub");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [
            &["init", "-q", "-b", "nightly"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        ] {
            crate::lane::commands::run_git_in(&repo, args).unwrap();
        }
        std::fs::create_dir_all(repo.join(".vp")).unwrap();
        std::fs::write(repo.join(".vp.kdl"), "base-ref \"nightly\"\n").unwrap();
        let state =
            crate::repo::state::build_test_app_state_with(&repo.to_string_lossy(), None).await;
        let request = |name: &str| {
            build_create_lane_req(name, &crate::lane::config::default_branch_for(name), "agy")
        };
        let seen = Arc::new(std::sync::Mutex::new(None));
        let seed = |result: Result<String, String>| {
            let seen = Arc::clone(&seen);
            ForkSeed {
                fork: Box::new(move |cwd| {
                    let exists = std::path::Path::new(&cwd).join(".git").exists();
                    *seen.lock().unwrap() = Some((cwd, exists));
                    Box::pin(async move { result })
                }),
                settings: None,
            }
        };

        // 同じ名前の、前に畳んだ lane の台帳が残っている（`git worktree remove` では消えない）。
        for conversation in ["old-1", "old-2"] {
            let key = crate::lane::session_registry::create_root(
                &state.repo_name,
                "a-fork",
                "claude",
                "agy",
                crate::lane::session_registry::SessionMode::Gui,
            )
            .unwrap();
            crate::lane::session_registry::set_conversation(
                &state.repo_name,
                "a-fork",
                "claude",
                key,
                Some(conversation),
            )
            .unwrap();
        }

        let info = create_forked_sub(&state, request("a-fork"), seed(Ok("fork-1".into())))
            .await
            .expect("作れる");
        let (cwd, existed) = seen.lock().unwrap().take().unwrap();
        assert_eq!(cwd, info.cwd, "新しい worktree の中で分岐する");
        assert!(existed, "worktree ができてから分岐する");
        let root = crate::lane::session_registry::root_snapshot(&info.address.repo, "a-fork")
            .expect("root session");
        assert_eq!(root.conversation.as_deref(), Some("fork-1"));
        assert_eq!(root.agent, "agy");
        let registry = crate::lane::session_registry::load(&info.address.repo, "a-fork", "agy");
        assert_eq!(
            registry.sessions.len(),
            1,
            "前の lane の session を混ぜない"
        );
        assert_eq!((registry.root, registry.focused), (1, 1));
        assert_eq!(
            crate::lane::session_registry::root_mode(&info.address.repo, "a-fork"),
            crate::lane::session_registry::SessionMode::Gui
        );

        for (name, result) in [
            ("b-fork", Err("分岐できない".to_string())),
            ("c-fork", Ok("../不正".to_string())),
        ] {
            create_forked_sub(&state, request(name), seed(result))
                .await
                .expect_err("分岐できなければ lane も作らない");
            assert!(
                !crate::lane::config::repo_lanes_dir(&repo)
                    .join(name)
                    .exists()
            );
            assert!(
                state
                    .lane_pool
                    .read()
                    .await
                    .get(&LaneAddress::sub(&state.repo_name, name))
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn reservation_removed_after_failed_create() {
        let state = crate::repo::state::build_test_app_state().await;
        let addr = LaneAddress::sub("unknown", "fail");
        let res = create_sub_orchestrated(&state, req("fail")).await;
        assert!(res.is_err(), "repo_dir 不在での clone は失敗する: {res:?}");
        let pool = state.lane_pool.read().await;
        assert!(
            pool.get(&addr).is_none(),
            "失敗した create の Spawning placeholder は pool から除去されている (leak なし)"
        );
    }
}
