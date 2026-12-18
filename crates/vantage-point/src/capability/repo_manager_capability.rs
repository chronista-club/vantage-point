use crate::capability::core::{Capability, CapabilityContext, CapabilityError, CapabilityResult};
use crate::capability::{CapabilityEvent, CapabilityInfo, CapabilityState};
use crate::config::Config;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::any::Any;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{RwLock, Semaphore};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoInfo {
    pub name: String,
    pub path: PathBuf,
    pub process_status: RepoStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_lane: Option<String>,
    /// Lanes `ATLASES` 昇格のローカル設定（`repos.kdl` の `atlas` 属性）。`None` = `.vp.kdl` に従う、
    /// `Some("")` = 明示的に解除、それ以外 = その Atlas 指定（カンマ区切りで複数所属、先頭 = Primary）で昇格
    /// （[`crate::repos_file::AtlasOverride`]）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub atlas: Option<String>,
}

fn default_enabled() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoStatus {
    Stopped,
    Starting,
    Running,
    Stopping,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunningRepo {
    pub repo_name: String,
    pub port: u16,
    pub pid: u32,
    pub repo_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoPresenceState {
    Unregistered,
    Connected,
}

impl RepoPresenceState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unregistered => "unregistered",
            Self::Connected => "connected",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RepoHealthInfo {
    pub repo: String,
    pub path: String,
    pub presence: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

pub fn normalize_path_key(path: &std::path::Path) -> String {
    Config::normalize_path(path)
}

fn config_repos_to_entries(config: &Config) -> Vec<crate::repos_file::RepoEntry> {
    config
        .repos
        .iter()
        .map(|p| crate::repos_file::RepoEntry {
            name: p.name.clone(),
            path: p.path.clone(),
            enabled: if p.enabled { None } else { Some(false) },
            atlas: p.atlas.clone(),
        })
        .collect()
}

#[derive(Clone)]
pub struct RepoManagerCapability {
    state: CapabilityState,
    repos: Arc<RwLock<HashMap<String, RepoInfo>>>,
    repo_order: Arc<RwLock<Vec<String>>>,
    running_repos: Arc<RwLock<HashMap<String, RunningRepo>>>,
    #[allow(clippy::type_complexity)]
    lane_registry: Arc<RwLock<HashMap<String, Vec<crate::repo::lane::LaneInfo>>>>,
    config: Option<Config>,
    vpdb: Option<crate::db::SharedVpDb>,
    repo_runtimes: Option<Arc<crate::repo::repo_registry::RepoRuntimes>>,
    process_lifecycle_tx:
        Option<tokio::sync::broadcast::Sender<crate::daemon::protocol::ProcessLifecycleEvent>>,
    active_lanes: Arc<RwLock<HashMap<String, String>>>,
    process_presence: Arc<RwLock<HashMap<String, RepoPresenceState>>>,
    spawn_semaphore: Arc<Semaphore>,
}

/// `Semaphore::new(0)` は永久 block するので `.max(1)` で下限を保証する。
fn spawn_cap() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .saturating_sub(2)
        .max(1)
}

impl RepoManagerCapability {
    pub fn new() -> Self {
        Self {
            state: CapabilityState::Uninitialized,
            repos: Arc::new(RwLock::new(HashMap::new())),
            repo_order: Arc::new(RwLock::new(Vec::new())),
            running_repos: Arc::new(RwLock::new(HashMap::new())),
            lane_registry: Arc::new(RwLock::new(HashMap::new())),
            config: None,
            vpdb: None,
            repo_runtimes: None,
            process_lifecycle_tx: None,
            active_lanes: Arc::new(RwLock::new(HashMap::new())),
            process_presence: Arc::new(RwLock::new(HashMap::new())),
            spawn_semaphore: Arc::new(Semaphore::new(spawn_cap())),
        }
    }

    pub(crate) fn set_repo_runtimes(
        &mut self,
        runtimes: Arc<crate::repo::repo_registry::RepoRuntimes>,
    ) {
        self.repo_runtimes = Some(runtimes);
    }

    pub(crate) fn set_process_lifecycle_tx(
        &mut self,
        tx: tokio::sync::broadcast::Sender<crate::daemon::protocol::ProcessLifecycleEvent>,
    ) {
        self.process_lifecycle_tx = Some(tx);
    }

    pub fn set_vpdb(&mut self, vpdb: crate::db::SharedVpDb) {
        self.vpdb = Some(vpdb);
    }

    /// 帳簿は surrealkv の OS 排他ロックで daemon が専有するので、CLI からは daemon 経由でしか触れない。
    pub fn vpdb(&self) -> Option<&crate::db::SharedVpDb> {
        self.vpdb.as_ref()
    }

    pub fn running_processes_ref(&self) -> Arc<RwLock<HashMap<String, RunningRepo>>> {
        self.running_repos.clone()
    }

    pub fn repos_ref(&self) -> Arc<RwLock<HashMap<String, RepoInfo>>> {
        self.repos.clone()
    }

    #[allow(clippy::type_complexity)]
    pub fn lane_registry_ref(
        &self,
    ) -> Arc<RwLock<HashMap<String, Vec<crate::repo::lane::LaneInfo>>>> {
        self.lane_registry.clone()
    }

    pub fn process_presence_ref(&self) -> Arc<RwLock<HashMap<String, RepoPresenceState>>> {
        self.process_presence.clone()
    }

    pub async fn set_presence(&self, path_key: &str, state: RepoPresenceState) {
        self.process_presence
            .write()
            .await
            .insert(path_key.to_string(), state);
    }

    /// ロック順序: repos → running_repos → process_presence（deadlock 回避）。
    pub async fn presence_snapshot(&self) -> Vec<RepoHealthInfo> {
        let repos = self.repos.read().await;
        let running = self.running_repos.read().await;
        let presence = self.process_presence.read().await;
        let mut out: Vec<RepoHealthInfo> = repos
            .iter()
            .map(|(path_key, info)| {
                let state = presence
                    .get(path_key)
                    .copied()
                    .unwrap_or(RepoPresenceState::Unregistered);
                let live = running.get(path_key);
                RepoHealthInfo {
                    repo: info.name.clone(),
                    path: path_key.clone(),
                    presence: state.as_str(),
                    port: live.map(|p| p.port),
                    pid: live.map(|p| p.pid),
                }
            })
            .collect();
        out.sort_by(|a, b| a.repo.cmp(&b.repo));
        out
    }

    pub async fn load_config(&mut self) -> CapabilityResult<()> {
        let config = Config::load().map_err(|e| {
            CapabilityError::InitializationFailed(format!("Failed to load config: {}", e))
        })?;

        let entries: Vec<crate::repos_file::RepoEntry> = if let Some(db) = &self.vpdb {
            let mut entries = db.export_repos().await.map_err(|e| {
                CapabilityError::InitializationFailed(format!("DB repos 取得失敗: {}", e))
            })?;
            if entries.is_empty() && !config.repos.is_empty() {
                let seed = config_repos_to_entries(&config);
                db.import_repos(&seed).await.map_err(|e| {
                    CapabilityError::InitializationFailed(format!(
                        "DB repos 復旧 import 失敗: {}",
                        e
                    ))
                })?;
                tracing::info!(
                    "repos を repos.kdl から db/machine に復旧 ({} 件)",
                    seed.len()
                );
                entries = db.export_repos().await.map_err(|e| {
                    CapabilityError::InitializationFailed(format!("DB repos 再取得失敗: {}", e))
                })?;
            }
            entries
        } else {
            config_repos_to_entries(&config)
        };

        let mut repos = self.repos.write().await;
        let mut order = self.repo_order.write().await;
        repos.clear();
        order.clear();

        for e in &entries {
            // db 由来の entry は `ReposFile::load` を経ないので、Windows の verbatim prefix (`\\?\C:\...`) をここで落とす。
            let path = crate::config::strip_verbatim_prefix(&e.path);
            let key = normalize_path_key(&PathBuf::from(path));
            order.push(key.clone());
            repos.insert(
                key,
                RepoInfo {
                    name: e.name.clone(),
                    path: PathBuf::from(path),
                    process_status: RepoStatus::Stopped,
                    port: None,
                    enabled: e.is_enabled(),
                    active_lane: None,
                    atlas: e.atlas.clone(),
                },
            );
        }
        drop(repos);
        drop(order);

        if let Some(db) = &self.vpdb {
            match db.list_active_lanes().await {
                Ok(rows) => {
                    let mut al = self.active_lanes.write().await;
                    al.clear();
                    for (path, addr) in rows {
                        al.insert(path, addr);
                    }
                }
                Err(e) => tracing::warn!("active_lane の load 失敗 (空で継続): {}", e),
            }

            match db.list_lanes().await {
                Ok(rows) => {
                    let mut lr = self.lane_registry.write().await;
                    lr.clear();
                    for (path, info) in rows {
                        lr.entry(path).or_default().push(info);
                    }
                }
                Err(e) => tracing::warn!("lane の boot load 失敗 (空で継続): {}", e),
            }
        }

        self.reconcile_lanes().await;

        self.config = Some(config);
        Ok(())
    }

    async fn reconcile_lanes(&self) {
        use crate::repo::lane::LaneLifecycle;
        let Some(db) = &self.vpdb else { return };
        let lifecycles = match db.list_lane_lifecycles().await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("reconcile: lane_lifecycle load 失敗 (skip): {}", e);
                return;
            }
        };
        if lifecycles.is_empty() {
            return;
        }

        // lane_registry が空のまま進むと全 lane が ground 無しと見なされ dead に誤判定されるので skip する。
        let cwd_map: std::collections::HashMap<(String, String), String> = {
            let lr = self.lane_registry.read().await;
            if lr.is_empty() {
                tracing::warn!(
                    "reconcile: lane_lifecycle はあるが lane_registry 空 → skip (lane boot load 失敗の可能性)"
                );
                return;
            }
            lr.iter()
                .flat_map(|(p, lanes)| {
                    lanes
                        .iter()
                        .map(move |l| ((p.clone(), l.address.to_string()), l.cwd.clone()))
                })
                .collect()
        };

        for (repo_path, address, lifecycle_str) in lifecycles {
            let lifecycle = LaneLifecycle::parse(&lifecycle_str);
            if lifecycle == LaneLifecycle::Dead {
                continue;
            }
            let ground_exists = cwd_map
                .get(&(repo_path.clone(), address.clone()))
                .map(|c| std::path::Path::new(c).exists())
                .unwrap_or(false);

            let healed = match (lifecycle, ground_exists) {
                (LaneLifecycle::Provisioning, true) => Some(LaneLifecycle::Ready),
                (LaneLifecycle::Provisioning, false) => Some(LaneLifecycle::Dead),
                (LaneLifecycle::Ready, false) => Some(LaneLifecycle::Dead),
                (LaneLifecycle::Ready, true) | (LaneLifecycle::Dead, _) => None,
            };

            if let Some(new_lc) = healed {
                match db
                    .upsert_lane_lifecycle(&repo_path, &address, new_lc.as_str())
                    .await
                {
                    Ok(()) => tracing::info!(
                        "reconcile heal: {} {} {} → {}",
                        repo_path,
                        address,
                        lifecycle.as_str(),
                        new_lc.as_str()
                    ),
                    Err(e) => tracing::warn!(
                        "reconcile heal の永続失敗 ({} {}): {}",
                        repo_path,
                        address,
                        e
                    ),
                }
            }
        }
    }

    async fn persist_repos(&self) -> CapabilityResult<()> {
        self.persist_repos_inner().await?;
        if let Some(ref tx) = self.process_lifecycle_tx {
            let _ = tx.send(crate::daemon::protocol::ProcessLifecycleEvent::ReposChanged);
        }
        Ok(())
    }

    async fn persist_repos_inner(&self) -> CapabilityResult<()> {
        // read guard は entries 構築のみで解放する（DB / file の await 中は lock を持たない）。
        let entries: Vec<crate::repos_file::RepoEntry> = {
            let repos = self.repos.read().await;
            let order = self.repo_order.read().await;
            order
                .iter()
                .filter_map(|key| {
                    repos.get(key).map(|p| crate::repos_file::RepoEntry {
                        name: p.name.clone(),
                        path: p.path.to_string_lossy().to_string(),
                        enabled: if p.enabled { None } else { Some(false) },
                        atlas: p.atlas.clone(),
                    })
                })
                .collect()
        };

        if let Some(db) = &self.vpdb {
            db.replace_all_repos(&entries).await.map_err(|e| {
                CapabilityError::InitializationFailed(format!("DB repos 全置換失敗: {}", e))
            })?;
            // repos.kdl は DB のミラー。entries をそのまま書き、DB から export し直さない（DELETE→export 間の割り込みで誤った内容を焼く窓を作らない）。
            let pf = crate::repos_file::ReposFile { repos: entries };
            pf.save().map_err(|e| {
                CapabilityError::InitializationFailed(format!("repos.kdl export 失敗: {}", e))
            })
        } else {
            let pf = crate::repos_file::ReposFile { repos: entries };
            pf.save().map_err(|e| {
                CapabilityError::InitializationFailed(format!("repos.kdl 書き込み失敗: {}", e))
            })
        }
    }

    async fn resolve_key_by_name(&self, repo_name: &str) -> Option<String> {
        let repos = self.repos.read().await;
        repos
            .iter()
            .find(|(_, info)| info.name == repo_name)
            .map(|(key, _)| key.clone())
    }

    pub async fn list_repos(&self) -> Vec<RepoInfo> {
        let repos = self.repos.read().await;
        let order = self.repo_order.read().await;
        let active = self.active_lanes.read().await;
        order
            .iter()
            .filter_map(|key| {
                repos.get(key).cloned().map(|mut p| {
                    p.active_lane = active.get(key).cloned();
                    p
                })
            })
            .collect()
    }

    /// 記録された active lane の address（`<repo>/lane/<name>`）。repo 登録の順、未登録の path は path 順で後ろ。
    /// `list_repos` と違い、repos に無い path の記録も落とさない。lock 順は `list_repos` の部分列（order → active）。
    pub async fn active_lane_addresses(&self) -> Vec<String> {
        let order = self.repo_order.read().await;
        let active = self.active_lanes.read().await;
        let mut rows: Vec<(usize, &String, &String)> = active
            .iter()
            .map(|(key, addr)| {
                let pos = order.iter().position(|o| o == key).unwrap_or(usize::MAX);
                (pos, key, addr)
            })
            .collect();
        rows.sort();
        rows.into_iter().map(|(_, _, addr)| addr.clone()).collect()
    }

    pub async fn list_running_processes(&self) -> Vec<RunningRepo> {
        let procs = self.running_repos.read().await;
        procs.values().cloned().collect()
    }

    pub async fn reload_config(&self) {
        let Ok(config) = Config::load() else {
            return;
        };

        // running process の key を先に取得する（repos/order の write lock との入れ子回避）。
        let running: std::collections::HashSet<String> = {
            let procs = self.running_repos.read().await;
            procs.keys().cloned().collect()
        };

        {
            let mut repos = self.repos.write().await;
            let mut order = self.repo_order.write().await;

            let kdl_keys: std::collections::HashSet<String> = config
                .repos
                .iter()
                .map(|p| normalize_path_key(&PathBuf::from(&p.path)))
                .collect();

            for repo in &config.repos {
                let key = normalize_path_key(&PathBuf::from(&repo.path));
                repos
                    .entry(key.clone())
                    .and_modify(|p| {
                        p.name = repo.name.clone();
                        p.enabled = repo.enabled;
                        p.atlas = repo.atlas.clone();
                    })
                    .or_insert_with(|| RepoInfo {
                        name: repo.name.clone(),
                        path: repo.path.clone().into(),
                        process_status: RepoStatus::Stopped,
                        port: None,
                        enabled: repo.enabled,
                        active_lane: None,
                        atlas: repo.atlas.clone(),
                    });
                if !order.contains(&key) {
                    order.push(key);
                }
            }

            repos.retain(|key, _| kdl_keys.contains(key) || running.contains(key));
            order.retain(|key| repos.contains_key(key));

            tracing::info!("Config reloaded: {} repos", repos.len());
        } // persist は await するので write guard を先に解放する

        if self.vpdb.is_some()
            && let Err(e) = self.persist_repos().await
        {
            tracing::warn!("reload_config: DB 同期失敗: {}", e);
        }
    }

    pub async fn add_repo(&self, name: &str, path: &str) -> CapabilityResult<RepoInfo> {
        if name.trim().is_empty() {
            return Err(CapabilityError::Other(
                "Repo name cannot be empty".to_string(),
            ));
        }

        let pb = PathBuf::from(path);
        if !pb.is_dir() {
            return Err(CapabilityError::Other(format!(
                "Path is not a directory: {}",
                path
            )));
        }

        let key = normalize_path_key(&pb);

        let info = RepoInfo {
            name: name.to_string(),
            path: path.into(),
            process_status: RepoStatus::Stopped,
            port: None,
            enabled: true,
            active_lane: None,
            atlas: None,
        };

        {
            let mut repos = self.repos.write().await;
            if repos.contains_key(&key) {
                return Err(CapabilityError::Other(format!(
                    "Repo already exists: {}",
                    path
                )));
            }
            repos.insert(key.clone(), info.clone());
        }
        self.repo_order.write().await.push(key.clone());

        self.persist_repos().await?;

        Ok(info)
    }

    pub async fn remove_repo(&self, path: &str) -> CapabilityResult<()> {
        let key = normalize_path_key(&PathBuf::from(path));

        {
            let procs = self.running_repos.read().await;
            if procs.contains_key(&key) {
                return Err(CapabilityError::Other(
                    "Cannot remove running repo. Stop it first.".to_string(),
                ));
            }
        }

        {
            let mut repos = self.repos.write().await;
            if repos.remove(&key).is_none() {
                return Err(CapabilityError::Other(format!("Repo not found: {}", path)));
            }
        }
        self.repo_order.write().await.retain(|k| k != &key);

        self.active_lanes.write().await.remove(&key);
        if let Some(db) = &self.vpdb
            && let Err(e) = db.delete_active_lane(&key).await
        {
            tracing::warn!(
                "active_lane の db/machine 削除に失敗 (in-memory は削除済): {}",
                e
            );
        }
        // 残すと同 path で再登録した時に旧 lane の UUID を指す孤児ポインタが復活し、起点が `Dangling` に落ちる。
        if let Some(db) = &self.vpdb {
            if let Err(e) = db.delete_host_origin(&key).await {
                tracing::warn!("host_origin の db/machine 削除に失敗: {}", e);
            }
            if let Err(e) = db.delete_lane_order_for_repo(&key).await {
                tracing::warn!("host_lane_order の db/machine 削除に失敗: {}", e);
            }
            if let Err(e) = db.delete_farewell_entries_for_repo(&key).await {
                tracing::warn!("host_farewell の db/machine 削除に失敗: {}", e);
            }
        }
        self.process_presence.write().await.remove(&key);

        let removed_lanes = self
            .lane_registry
            .write()
            .await
            .remove(&key)
            .unwrap_or_default();
        if let Some(db) = &self.vpdb {
            if let Err(e) = db.delete_lanes_for_repo(&key).await {
                tracing::warn!("lane の db/machine 削除に失敗 (in-memory は削除済): {}", e);
            }
            if let Err(e) = db.delete_lane_lifecycles_for_repo(&key).await {
                tracing::warn!("lane_lifecycle の db/machine 削除に失敗: {}", e);
            }
            // nudger は `to` の全員が ack するまで再掲示するので、消えた宛先を残すと同報 command が他の受信者にも鳴り続ける。
            // 単一 lane 削除（`delete_lane_orchestrated`）と対の後始末 — lane が消える入口は 2 つある。
            leave_wire_threads_for_lanes(db, &removed_lanes).await;
        }

        // main は cwd = repo root（user の repo そのもの）なので絶対に消さない。sub のみ。
        let sub_names: Vec<String> = removed_lanes
            .iter()
            .filter(|l| !l.address.is_root())
            .map(|l| l.address.name.clone())
            .collect();
        if !sub_names.is_empty() {
            let repo_root = PathBuf::from(&key);
            // git worktree remove は blocking subprocess なので spawn_blocking で executor を塞がない。
            let _ = tokio::task::spawn_blocking(move || {
                for name in sub_names {
                    match crate::lane::commands::remove_sub_in(&repo_root, &name) {
                        Ok(()) => tracing::info!(
                            "sub worktree reclaim: name={} repo={}",
                            name,
                            repo_root.display()
                        ),
                        Err(e) => tracing::warn!(
                            "sub worktree reclaim 失敗 (best-effort、 skip): name={} err={}",
                            name,
                            e
                        ),
                    }
                }
            })
            .await;
        }

        self.persist_repos().await?;

        Ok(())
    }

    pub async fn create_lane(
        &self,
        repo_path: &str,
        name: &str,
        branch: &str,
        agent: &str,
    ) -> CapabilityResult<crate::repo::lane::LaneInfo> {
        let name = name.trim();
        crate::lane::config::validate_sub_name(name).map_err(CapabilityError::Other)?;

        let key = normalize_path_key(&PathBuf::from(repo_path));
        let runtimes = self.repo_runtimes.as_ref().ok_or_else(|| {
            CapabilityError::Other(
                "repo runtimes 未設定 — daemon mode 以外では lane を作れない".to_string(),
            )
        })?;
        let state = runtimes.get(&key).await.ok_or_else(|| {
            CapabilityError::Other(format!(
                "repo 未起動のため lane を作れない (key={key}) — 先に repo を起動する"
            ))
        })?;

        let req = crate::repo::lane::lifecycle::build_create_lane_req(name, branch, agent);
        crate::repo::lane::lifecycle::create_sub_orchestrated(&state, req)
            .await
            .map_err(CapabilityError::Other)
    }

    pub async fn rename_repo(&self, path: &str, new_name: &str) -> CapabilityResult<()> {
        if new_name.trim().is_empty() {
            return Err(CapabilityError::Other(
                "Repo name cannot be empty".to_string(),
            ));
        }

        let key = normalize_path_key(&PathBuf::from(path));

        {
            let mut repos = self.repos.write().await;
            if let Some(p) = repos.get_mut(&key) {
                p.name = new_name.to_string();
            } else {
                return Err(CapabilityError::Other(format!("Repo not found: {}", path)));
            }
        }

        self.persist_repos().await?;

        Ok(())
    }

    pub async fn set_repo_enabled(&self, path: &str, enabled: bool) -> CapabilityResult<()> {
        let key = normalize_path_key(&PathBuf::from(path));

        {
            let mut repos = self.repos.write().await;
            if let Some(p) = repos.get_mut(&key) {
                p.enabled = enabled;
            } else {
                return Err(CapabilityError::Other(format!("Repo not found: {}", path)));
            }
        }

        self.persist_repos().await?;
        tracing::info!("Repo enabled={}: {}", enabled, path);

        Ok(())
    }

    /// repo の Atlas 昇格のローカル設定を書き換えて永続化する（`repos.kdl` の `atlas` 属性）。
    /// `atlas` は運び形のまま受ける（`None` = `.vp.kdl` に戻す、`Some("")` = 解除、それ以外 = 昇格）。
    /// 保存前に正規化する（カンマ区切りの trim・空要素除去・大小文字を無視した重複除去）。
    pub async fn set_repo_atlas(&self, path: &str, atlas: Option<&str>) -> CapabilityResult<()> {
        let key = normalize_path_key(&PathBuf::from(path));
        let next = crate::repos_file::AtlasOverride::from_raw(atlas).into_raw();

        {
            let mut repos = self.repos.write().await;
            if let Some(p) = repos.get_mut(&key) {
                p.atlas = next.clone();
            } else {
                return Err(CapabilityError::Other(format!("Repo not found: {}", path)));
            }
        }

        self.persist_repos().await?;
        tracing::info!("Repo atlas={:?}: {}", next, path);

        Ok(())
    }

    pub async fn reorder_repos(&self, paths: &[String]) -> CapabilityResult<()> {
        let normalized: Vec<String> = paths
            .iter()
            .map(|p| normalize_path_key(&PathBuf::from(p)))
            .collect();
        *self.repo_order.write().await = normalized.clone();

        self.persist_repos().await?;

        Ok(())
    }

    pub async fn set_active_lane(
        &self,
        repo_path: &str,
        lane_address: &str,
    ) -> CapabilityResult<()> {
        let key = normalize_path_key(&PathBuf::from(repo_path));
        self.active_lanes
            .write()
            .await
            .insert(key.clone(), lane_address.to_string());
        if let Some(db) = &self.vpdb
            && let Err(e) = db.upsert_active_lane(&key, lane_address).await
        {
            tracing::warn!(
                "active_lane の db/machine 永続に失敗 (in-memory は更新済): {}",
                e
            );
        }
        Ok(())
    }

    pub async fn sync_repos(&self) -> CapabilityResult<crate::repos_file::SyncOutcome> {
        let mut outcome = crate::repos_file::SyncOutcome::default();

        // ロック順序 repos → running_repos を守る。
        let ghosts: Vec<(String, String)> = {
            let repos = self.repos.read().await;
            let running: std::collections::HashSet<String> = {
                let procs = self.running_repos.read().await;
                procs.keys().cloned().collect()
            };
            repos
                .iter()
                .filter(|(key, p)| !p.path.is_dir() && !running.contains(*key))
                .map(|(key, p)| (key.clone(), p.name.clone()))
                .collect()
        };
        for (key, name) in ghosts {
            if self.remove_repo(&key).await.is_ok() {
                outcome.removed.push(name);
            }
        }

        Ok(outcome)
    }

    async fn find_running_sp_at_path(&self, repo_path: &std::path::Path) -> Option<RunningRepo> {
        let target_key = normalize_path_key(repo_path);
        self.running_repos.read().await.get(&target_key).cloned()
    }

    pub async fn start_process(&self, repo_name: &str) -> CapabilityResult<RunningRepo> {
        let key = match self.resolve_key_by_name(repo_name).await {
            Some(k) => k,
            None => {
                self.reload_config().await;
                self.resolve_key_by_name(repo_name).await.ok_or_else(|| {
                    CapabilityError::Other(format!("Repo not found: {}", repo_name))
                })?
            }
        };

        let repo = {
            let repos = self.repos.read().await;
            repos.get(&key).cloned()
        }
        .ok_or_else(|| CapabilityError::Other(format!("Repo not found: {}", repo_name)))?;

        {
            let procs = self.running_repos.read().await;
            if procs.contains_key(&key) {
                return Err(CapabilityError::Other(format!(
                    "Process already running for repo: {}",
                    repo_name
                )));
            }
        }

        if let Some(existing) = self.find_running_sp_at_path(&repo.path).await {
            tracing::info!(
                "start_process: dedup check で既存 repo 発見 → spawn skip + re-register \
                 (repo={}, port={}, pid={})",
                repo_name,
                existing.port,
                existing.pid
            );
            {
                let mut repos = self.repos.write().await;
                if let Some(p) = repos.get_mut(&key) {
                    p.process_status = RepoStatus::Running;
                }
            }
            {
                let mut procs = self.running_repos.write().await;
                procs.insert(key.clone(), existing.clone());
            }
            return Ok(existing);
        }

        if self.spawn_semaphore.available_permits() == 0 {
            tracing::debug!(
                "start_process: spawn permit 全 in-flight、'{}' は空き待ち (spawn cap 平滑化)",
                repo_name
            );
        }
        let _spawn_permit = self
            .spawn_semaphore
            .clone()
            .acquire_owned()
            .await
            .expect("spawn_semaphore は close されない");

        {
            let mut repos = self.repos.write().await;
            if let Some(p) = repos.get_mut(&key) {
                p.process_status = RepoStatus::Starting;
            }
        }

        let repo_path_str = repo.path.to_string_lossy().to_string();
        let runtimes = self.repo_runtimes.clone().ok_or_else(|| {
            CapabilityError::Other(
                "repo runtimes 未設定 — daemon mode 以外では repo を起動できない".to_string(),
            )
        })?;
        let started = runtimes
            .start(&repo_path_str)
            .await
            .map_err(|e| CapabilityError::Other(format!("repo 起動失敗 ({}): {}", repo_name, e)))?;
        if !started {
            tracing::info!("repo は既に起動済み → skip (repo={})", repo_name);
        }
        // repo は daemon と同一プロセスで動くので pid は daemon 自身、port は不在を表す 0。
        let running_process = RunningRepo {
            repo_name: repo_name.to_string(),
            port: 0,
            pid: std::process::id(),
            repo_path: repo.path.clone(),
        };

        {
            let mut repos = self.repos.write().await;
            if let Some(p) = repos.get_mut(&key) {
                p.process_status = RepoStatus::Running;
            }
        }

        // ここで insert しないと registry が永久に空になり、`vp ps` が空を返し `stop_process` も自身の gate で止められなくなる。
        {
            let mut procs = self.running_repos.write().await;
            procs.insert(key.clone(), running_process.clone());
        }
        self.set_presence(&key, RepoPresenceState::Connected).await;

        if let Some(ref tx) = self.process_lifecycle_tx {
            let _ = tx.send(crate::daemon::protocol::ProcessLifecycleEvent::Add {
                repo_path: key.clone(),
                repo_name: repo_name.to_string(),
                port: running_process.port,
                pid: running_process.pid,
            });
        }

        tracing::info!(
            repo = repo_name,
            port = running_process.port,
            pid = running_process.pid,
            "Process started"
        );

        Ok(running_process)
    }

    pub async fn stop_process(&self, repo_name: &str) -> CapabilityResult<()> {
        let key = self
            .resolve_key_by_name(repo_name)
            .await
            .ok_or_else(|| CapabilityError::Other(format!("Repo not found: {}", repo_name)))?;

        let running = {
            let procs = self.running_repos.read().await;
            procs.get(&key).cloned()
        };

        let _running = running.ok_or_else(|| {
            CapabilityError::Other(format!("No running Process for repo: {}", repo_name))
        })?;

        {
            let mut repos = self.repos.write().await;
            if let Some(p) = repos.get_mut(&key) {
                p.process_status = RepoStatus::Stopping;
            }
        }

        if let Some(runtimes) = self.repo_runtimes.as_ref() {
            if !runtimes.stop(&key).await {
                tracing::info!(
                    "停止対象の repo は既に不在 (repo={}) — registry の後始末のみ実施",
                    repo_name
                );
            }
        } else {
            tracing::warn!(
                "repo runtimes 未設定のため停止をスキップ (repo={}) — registry からは remove",
                repo_name
            );
        }

        // ロック順序: repos → running_repos
        {
            let mut repos = self.repos.write().await;
            if let Some(p) = repos.get_mut(&key) {
                p.process_status = RepoStatus::Stopped;
            }
        }
        {
            let mut procs = self.running_repos.write().await;
            procs.remove(&key);
        }
        self.set_presence(&key, RepoPresenceState::Unregistered)
            .await;

        if let Some(ref tx) = self.process_lifecycle_tx {
            let _ = tx.send(crate::daemon::protocol::ProcessLifecycleEvent::Remove {
                repo_path: key.clone(),
            });
        }

        tracing::info!(repo = repo_name, "Process stopped");

        Ok(())
    }

    pub async fn restart_process(&self, repo_name: &str) -> CapabilityResult<RunningRepo> {
        match self.stop_process(repo_name).await {
            Ok(()) => {
                tracing::info!(repo = repo_name, "Process stopped (for restart)");
                // grace period: shutdown signal の伝播を待つ
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            Err(e) => {
                tracing::info!(
                    repo = repo_name,
                    "stop_process during restart failed (continuing to start): {}",
                    e
                );
            }
        }
        self.start_process(repo_name).await
    }

    /// `start_process` は内部で sleep するので、呼ぶ前に read ガードを clone して解放する。
    pub async fn autostart_enabled_repos(
        daemon: Arc<RwLock<Self>>,
        shutdown: tokio_util::sync::CancellationToken,
    ) {
        let targets: Vec<String> = {
            let w = daemon.read().await;
            let repos = w.repos.read().await;
            let running = w.running_repos.read().await;
            repos
                .values()
                .filter(|p| p.enabled)
                .filter(|p| !running.contains_key(&normalize_path_key(&p.path)))
                .map(|p| p.name.clone())
                .collect()
        };

        if targets.is_empty() {
            tracing::info!("autostart: 起動対象なし（全 enabled repo が稼働中）");
            return;
        }
        tracing::info!(
            "autostart: {} repo の repo を起動: {:?}",
            targets.len(),
            targets
        );

        // abort は `start_repo` の途中で future を drop して spawn 済み task を孤児にするので、
        // repo ごとの境目で cancel を見て自分から降りる。
        for name in &targets {
            if shutdown.is_cancelled() {
                tracing::info!("autostart: daemon 停止のため残りの起動を見送る");
                return;
            }
            let daemon_cap = {
                let w = daemon.read().await;
                w.clone()
            };
            match daemon_cap.start_process(name).await {
                Ok(p) => tracing::info!("autostart: '{}' 起動成功（port {}）", name, p.port),
                Err(e) => tracing::warn!("autostart: '{}' 起動失敗: {}", name, e),
            }
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(std::time::Duration::from_millis(300)) => {}
            }
        }
    }

    /// Remove(_) は全 variant を受ける（Mac FSEvents は RemoveKind の区別が薄い）。
    pub async fn run_lane_watcher(
        daemon: Arc<RwLock<Self>>,
        shutdown_token: tokio_util::sync::CancellationToken,
    ) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<notify::Event>();
        let mut watcher =
            match notify::recommended_watcher(move |res: Result<notify::Event, notify::Error>| {
                if let Ok(event) = res {
                    let _ = tx.send(event);
                }
            }) {
                Ok(w) => w,
                Err(e) => {
                    tracing::warn!("lane watcher: recommended_watcher 構築失敗 (skip): {}", e);
                    return;
                }
            };

        let mut path_map = Self::build_lane_watch_path_map(&daemon).await;
        let mut watched: std::collections::HashSet<std::path::PathBuf> =
            std::collections::HashSet::new();
        for (path, (name, _)) in &path_map {
            if Self::arm_watch_path(&mut watcher, path, name) {
                watched.insert(path.clone());
            }
        }
        tracing::info!(
            "lane watcher 起動 (初期 {} repo arm 済、 mode=NonRecursive、 trigger=Remove → lane_delete)",
            watched.len()
        );

        let mut hot_reload = tokio::time::interval(std::time::Duration::from_secs(5));
        hot_reload.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = shutdown_token.cancelled() => {
                    tracing::info!("lane watcher: shutdown signal、 停止");
                    break;
                }
                _ = hot_reload.tick() => {
                    let new_map = Self::build_lane_watch_path_map(&daemon).await;
                    let new_paths: std::collections::HashSet<std::path::PathBuf> =
                        new_map.keys().cloned().collect();
                    let (to_add, to_remove) = compute_watch_diff(&watched, &new_paths);
                    for path in &to_remove {
                        use notify::Watcher;
                        let _ = watcher.unwatch(path);
                        watched.remove(path);
                        tracing::info!(
                            "lane watcher: repo unwatch (= unregister 検出) path={}",
                            path.display()
                        );
                    }
                    for path in &to_add {
                        let name = new_map
                            .get(path)
                            .map(|(n, _)| n.as_str())
                            .unwrap_or("unknown");
                        if Self::arm_watch_path(&mut watcher, path, name) {
                            watched.insert(path.clone());
                        }
                    }
                    path_map = new_map;
                }
                event_opt = rx.recv() => {
                    let Some(event) = event_opt else { break };
                    match lane_watch_action(&event.kind) {
                        Some(LaneWatchAction::Delete) => {
                            Self::handle_lane_remove_event(&daemon, &path_map, &event).await;
                        }
                        None => {}
                    }
                }
            }
        }

        drop(watcher);
        tracing::info!("lane watcher 終了");
    }

    fn arm_watch_path(
        watcher: &mut notify::RecommendedWatcher,
        path: &std::path::Path,
        repo_name: &str,
    ) -> bool {
        use notify::{RecursiveMode, Watcher};
        if !path.exists()
            && let Err(e) = std::fs::create_dir_all(path)
        {
            tracing::warn!(
                "lane watcher: dir create 失敗 (skip) repo={} path={}: {}",
                repo_name,
                path.display(),
                e
            );
            return false;
        }
        if let Err(e) = watcher.watch(path, RecursiveMode::NonRecursive) {
            tracing::warn!(
                "lane watcher: watch 開始失敗 (skip) repo={} path={}: {}",
                repo_name,
                path.display(),
                e
            );
            return false;
        }
        tracing::info!(
            "lane watcher: repo={} path={} 監視開始",
            repo_name,
            path.display()
        );
        true
    }

    async fn build_lane_watch_path_map(
        daemon: &Arc<RwLock<Self>>,
    ) -> std::collections::HashMap<std::path::PathBuf, (String, String)> {
        let mut map = std::collections::HashMap::new();
        let daemon_read = daemon.read().await;
        let Some(config) = daemon_read.config.as_ref() else {
            return map;
        };
        for proj in &config.repos {
            let repo_root = std::path::PathBuf::from(&proj.path);
            let lanes_dir = repo_root.join(".vp").join("lanes");
            map.insert(lanes_dir, (proj.name.clone(), proj.path.clone()));
        }
        map
    }

    async fn handle_lane_remove_event(
        daemon: &Arc<RwLock<Self>>,
        path_map: &std::collections::HashMap<std::path::PathBuf, (String, String)>,
        event: &notify::Event,
    ) {
        for path in &event.paths {
            let Some((repo_name, repo_path, sub_name)) = resolve_lane_event(path, path_map) else {
                continue;
            };

            let port = {
                let daemon_read = daemon.read().await;
                let procs = daemon_read.running_repos.read().await;
                let key = normalize_path_key(std::path::Path::new(&repo_path));
                procs.get(&key).map(|p| p.port)
            };
            let Some(port) = port else {
                tracing::debug!(
                    "lane watcher: repo not running for repo={} (skip) sub={}",
                    repo_name,
                    sub_name
                );
                continue;
            };

            // repo 経由の削除でも watcher が Remove を拾って二重発火するが、server は "Lane not found" の Err を返すだけなので no-op 扱い。
            let address =
                crate::repo::lane::LaneAddress::new(repo_name.as_str(), sub_name.as_str())
                    .canonical();
            let payload = serde_json::json!({ "address": address, "cleanup": false });
            tracing::info!(
                "lane watcher: dir removed → lane_delete 発火 (repo={}, sub={}, repo_port={})",
                repo_name,
                sub_name,
                port
            );
            match crate::commands::process_client::daemon_repo_request(
                crate::cli::daemon_port(),
                &repo_path,
                "lane_delete",
                payload,
            )
            .await
            {
                Ok(_) => {
                    tracing::info!("lane watcher: lane_delete 成功 ({})", address);
                }
                Err(e) if e.to_string().contains("Lane not found") => {
                    tracing::debug!(
                        "lane watcher: lane_delete no-op (self-loop or already deleted): {}",
                        address
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        "lane watcher: lane_delete 失敗 (repo={}, address={}): {}",
                        repo_name,
                        address,
                        e
                    );
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaneWatchAction {
    Delete,
}

// dir の作成には反応しない。`.vp/lanes/` に置いた素の worktree（`vp lane new` / `git worktree add`）は
// engine を持たない軽量 worktree のまま市民でいられる（2B）。engine 付きの lane は
// `lane_create`（GUI の + / `vp flow handoff` / MCP）が daemon で直接作る。
fn lane_watch_action(kind: &notify::EventKind) -> Option<LaneWatchAction> {
    match kind {
        notify::EventKind::Remove(_) => Some(LaneWatchAction::Delete),
        _ => None,
    }
}

fn resolve_lane_event(
    path: &std::path::Path,
    path_map: &std::collections::HashMap<std::path::PathBuf, (String, String)>,
) -> Option<(String, String, String)> {
    let parent = path.parent()?;
    let (repo_name, repo_path) = path_map.get(parent)?;
    let sub_name = path.file_name()?.to_str()?.to_string();
    if sub_name.is_empty() || sub_name.starts_with('.') {
        return None;
    }
    Some((repo_name.clone(), repo_path.clone(), sub_name))
}

fn compute_watch_diff(
    current: &std::collections::HashSet<std::path::PathBuf>,
    new: &std::collections::HashSet<std::path::PathBuf>,
) -> (Vec<std::path::PathBuf>, Vec<std::path::PathBuf>) {
    let to_add: Vec<_> = new.difference(current).cloned().collect();
    let to_remove: Vec<_> = current.difference(new).cloned().collect();
    (to_add, to_remove)
}

impl Default for RepoManagerCapability {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Capability for RepoManagerCapability {
    fn info(&self) -> CapabilityInfo {
        CapabilityInfo::new(
            "daemon-capability",
            env!("CARGO_PKG_VERSION"),
            "Process Daemon - 複数のProject Processを統括管理",
        )
    }

    fn state(&self) -> CapabilityState {
        self.state
    }

    async fn initialize(&mut self, _ctx: &CapabilityContext) -> CapabilityResult<()> {
        if self.state != CapabilityState::Uninitialized {
            return Err(CapabilityError::AlreadyInitialized);
        }

        self.state = CapabilityState::Initializing;

        if let Err(e) = self.load_config().await {
            tracing::warn!("Failed to load config: {}", e);
        }

        self.state = CapabilityState::Idle;

        let repo_count = self.repos.read().await.len();
        tracing::info!(repos = repo_count, "RepoManagerCapability initialized");

        Ok(())
    }

    async fn shutdown(&mut self) -> CapabilityResult<()> {
        self.state = CapabilityState::Stopped;
        tracing::info!("RepoManagerCapability shutdown");
        Ok(())
    }

    fn subscriptions(&self) -> Vec<String> {
        vec!["process.*".to_string()]
    }

    async fn handle_event(
        &mut self,
        _event: &CapabilityEvent,
        _ctx: &CapabilityContext,
    ) -> CapabilityResult<()> {
        Ok(())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// `WiremsgStore` は持たないので同じ db から都度組み立てる（離脱は `local_seq` を進めないので副作用は無い）。
async fn leave_wire_threads_for_lanes(
    db: &crate::db::SharedVpDb,
    lanes: &[crate::repo::lane::LaneInfo],
) {
    if lanes.is_empty() {
        return;
    }
    let store =
        match crate::capability::WiremsgStore::new(std::sync::Arc::new(db.inner().clone())).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("wire store を開けず離脱を skip（nudge が残りうる）: {e}");
                return;
            }
        };
    for lane in lanes {
        let addr = lane.address.wire_agent_address();
        match store.leave_all_threads(&addr).await {
            Ok(0) => {}
            Ok(n) => tracing::info!("wire: {addr} を {n} thread から離脱させた（repo 削除）"),
            Err(e) => tracing::warn!("wire 離脱に失敗（{addr}、nudge が残りうる）: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_daemon_capability_new() {
        let cap = RepoManagerCapability::new();
        assert_eq!(cap.state(), CapabilityState::Uninitialized);
    }

    #[test]
    fn spawn_cap_is_floored_at_one() {
        assert!(
            spawn_cap() >= 1,
            "spawn_cap() は最低 1 (Semaphore::new(0) の永久 block 回避)"
        );
    }

    #[test]
    fn new_wires_spawn_semaphore_to_cap() {
        let cap = RepoManagerCapability::new();
        assert_eq!(
            cap.spawn_semaphore.available_permits(),
            spawn_cap(),
            "spawn_semaphore は spawn_cap() 本の permit を持つ"
        );
    }

    #[test]
    fn lane_watcher_follows_removal_but_never_adopts_new_dirs() {
        use notify::EventKind;
        use notify::event::{CreateKind, RemoveKind};
        assert_eq!(
            lane_watch_action(&EventKind::Remove(RemoveKind::Folder)),
            Some(LaneWatchAction::Delete),
            "worktree が消えたら lane を畳む"
        );
        for kind in [
            EventKind::Create(CreateKind::Folder),
            EventKind::Create(CreateKind::Any),
        ] {
            assert_eq!(
                lane_watch_action(&kind),
                None,
                "`.vp/lanes/` に dir が増えても engine を起こさない（軽量 worktree の市民権, 2B）: {kind:?}"
            );
        }
    }

    fn make_path_map(
        entries: &[(&str, &str, &str)],
    ) -> std::collections::HashMap<std::path::PathBuf, (String, String)> {
        let mut m = std::collections::HashMap::new();
        for (lanes_dir, repo_name, repo_path) in entries {
            m.insert(
                std::path::PathBuf::from(lanes_dir),
                (repo_name.to_string(), repo_path.to_string()),
            );
        }
        m
    }

    #[test]
    fn resolve_lane_event_happy_path() {
        let map = make_path_map(&[(
            "/Users/makoto/repos/creo-memories/.vp/lanes",
            "creo-memories",
            "/Users/makoto/repos/creo-memories",
        )]);
        let path =
            std::path::Path::new("/Users/makoto/repos/creo-memories/.vp/lanes/or-integration");
        let resolved = resolve_lane_event(path, &map);
        assert_eq!(
            resolved,
            Some((
                "creo-memories".to_string(),
                "/Users/makoto/repos/creo-memories".to_string(),
                "or-integration".to_string(),
            ))
        );
    }

    #[test]
    fn resolve_lane_event_unknown_parent_returns_none() {
        let map = make_path_map(&[(
            "/Users/makoto/repos/creo-memories/.vp/lanes",
            "creo-memories",
            "/Users/makoto/repos/creo-memories",
        )]);
        let path = std::path::Path::new("/Users/makoto/repos/other-repo/.vp/lanes/foo");
        assert_eq!(resolve_lane_event(path, &map), None);
    }

    #[test]
    fn resolve_lane_event_skips_dotfile_sub_name() {
        let map = make_path_map(&[("/repo/.vp/lanes", "repo", "/repo")]);
        let path = std::path::Path::new("/repo/.vp/lanes/.DS_Store");
        assert_eq!(resolve_lane_event(path, &map), None);
    }

    #[test]
    fn resolve_lane_event_skips_when_no_parent() {
        let map = make_path_map(&[("/repo/.vp/lanes", "repo", "/repo")]);
        let path = std::path::Path::new("/");
        assert_eq!(resolve_lane_event(path, &map), None);
    }

    #[test]
    fn resolve_lane_event_multiple_repos_match_correct_one() {
        let map = make_path_map(&[
            ("/repo-a/.vp/lanes", "repo-a", "/repo-a"),
            ("/repo-b/.vp/lanes", "repo-b", "/repo-b"),
        ]);
        let path_b = std::path::Path::new("/repo-b/.vp/lanes/sub-x");
        let resolved = resolve_lane_event(path_b, &map);
        assert_eq!(
            resolved,
            Some((
                "repo-b".to_string(),
                "/repo-b".to_string(),
                "sub-x".to_string()
            ))
        );
    }

    fn make_path_set(paths: &[&str]) -> std::collections::HashSet<std::path::PathBuf> {
        paths.iter().map(std::path::PathBuf::from).collect()
    }

    fn sort_paths(mut v: Vec<std::path::PathBuf>) -> Vec<std::path::PathBuf> {
        v.sort();
        v
    }

    #[test]
    fn compute_watch_diff_initial_arm_all_new() {
        let current = std::collections::HashSet::new();
        let new = make_path_set(&["/a/.vp/lanes", "/b/.vp/lanes"]);
        let (to_add, to_remove) = compute_watch_diff(&current, &new);
        assert_eq!(
            sort_paths(to_add),
            vec![
                std::path::PathBuf::from("/a/.vp/lanes"),
                std::path::PathBuf::from("/b/.vp/lanes"),
            ]
        );
        assert!(to_remove.is_empty());
    }

    #[test]
    fn compute_watch_diff_full_drain_when_new_empty() {
        let current = make_path_set(&["/a/.vp/lanes", "/b/.vp/lanes"]);
        let new = std::collections::HashSet::new();
        let (to_add, to_remove) = compute_watch_diff(&current, &new);
        assert!(to_add.is_empty());
        assert_eq!(
            sort_paths(to_remove),
            vec![
                std::path::PathBuf::from("/a/.vp/lanes"),
                std::path::PathBuf::from("/b/.vp/lanes"),
            ]
        );
    }

    #[test]
    fn compute_watch_diff_steady_state_no_change() {
        let current = make_path_set(&["/a/.vp/lanes", "/b/.vp/lanes"]);
        let new = make_path_set(&["/a/.vp/lanes", "/b/.vp/lanes"]);
        let (to_add, to_remove) = compute_watch_diff(&current, &new);
        assert!(to_add.is_empty());
        assert!(to_remove.is_empty());
    }

    #[test]
    fn compute_watch_diff_mixed_add_and_remove() {
        let current = make_path_set(&["/a/.vp/lanes", "/b/.vp/lanes"]);
        let new = make_path_set(&["/b/.vp/lanes", "/c/.vp/lanes"]);
        let (to_add, to_remove) = compute_watch_diff(&current, &new);
        assert_eq!(to_add, vec![std::path::PathBuf::from("/c/.vp/lanes")]);
        assert_eq!(to_remove, vec![std::path::PathBuf::from("/a/.vp/lanes")]);
    }

    #[test]
    fn compute_watch_diff_both_empty_yields_empty() {
        let current = std::collections::HashSet::new();
        let new = std::collections::HashSet::new();
        let (to_add, to_remove) = compute_watch_diff(&current, &new);
        assert!(to_add.is_empty());
        assert!(to_remove.is_empty());
    }

    #[tokio::test]
    async fn test_lane_registry_ref_returns_shared_arc() {
        let cap = RepoManagerCapability::new();
        let lr1 = cap.lane_registry_ref();
        assert!(
            lr1.read().await.is_empty(),
            "新規 cap の lane_registry は empty"
        );

        lr1.write()
            .await
            .insert("/tmp/test".to_string(), Vec::new());

        let lr2 = cap.lane_registry_ref();
        assert_eq!(lr2.read().await.len(), 1);
        assert!(lr2.read().await.contains_key("/tmp/test"));

        lr1.write().await.remove("/tmp/test");
        assert!(lr2.read().await.is_empty());
    }

    #[test]
    fn test_process_status_serialize() {
        let status = RepoStatus::Running;
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(json, "\"running\"");
    }

    #[test]
    fn test_normalize_path_key_consistency() {
        let key1 = normalize_path_key(&PathBuf::from("/tmp/test-repo"));
        let key2 = normalize_path_key(&PathBuf::from("/tmp/test-repo/"));
        assert!(!key1.is_empty());
        assert!(!key2.is_empty());
    }

    #[test]
    fn test_repo_info_port_serialization() {
        let info = RepoInfo {
            name: "test".to_string(),
            path: "/tmp/test".into(),
            process_status: RepoStatus::Stopped,
            port: Some(33005),
            enabled: true,
            active_lane: None,
            atlas: None,
        };
        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains("33005"));

        let info_no_port = RepoInfo {
            name: "test".to_string(),
            path: "/tmp/test".into(),
            process_status: RepoStatus::Stopped,
            port: None,
            enabled: true,
            active_lane: None,
            atlas: None,
        };
        let json_no_port = serde_json::to_string(&info_no_port).unwrap();
        assert!(!json_no_port.contains("port"));
    }

    fn make_test_cap() -> RepoManagerCapability {
        RepoManagerCapability::new()
    }

    fn test_repo(name: &str, port: Option<u16>) -> RepoInfo {
        RepoInfo {
            name: name.to_string(),
            path: format!("/tmp/{name}").into(),
            process_status: RepoStatus::Stopped,
            port,
            enabled: true,
            active_lane: None,
            atlas: None,
        }
    }

    #[test]
    fn test_process_presence_state_as_str() {
        // /api/health の processes[].presence にそのまま載る文字列（vp-app 描画契約）。
        assert_eq!(RepoPresenceState::Unregistered.as_str(), "unregistered");
        assert_eq!(RepoPresenceState::Connected.as_str(), "connected");
    }

    #[tokio::test]
    async fn test_presence_snapshot_joins_repos_running_and_presence() {
        let cap = make_test_cap();

        {
            let repos = cap.repos_ref();
            let mut projs = repos.write().await;
            projs.insert("/tmp/proj-b".to_string(), test_repo("proj-b", None));
            projs.insert("/tmp/proj-a".to_string(), test_repo("proj-a", Some(33000)));
        }

        {
            let running = cap.running_processes_ref();
            running.write().await.insert(
                "/tmp/proj-a".to_string(),
                RunningRepo {
                    repo_name: "proj-a".to_string(),
                    port: 33000,
                    pid: 4242,
                    repo_path: "/tmp/proj-a".into(),
                },
            );
        }
        cap.set_presence("/tmp/proj-a", RepoPresenceState::Connected)
            .await;
        cap.set_presence("/tmp/proj-b", RepoPresenceState::Unregistered)
            .await;

        let snap = cap.presence_snapshot().await;

        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].repo, "proj-a");
        assert_eq!(snap[1].repo, "proj-b");

        assert_eq!(snap[0].presence, "connected");
        assert_eq!(snap[0].port, Some(33000));
        assert_eq!(snap[0].pid, Some(4242));

        assert_eq!(snap[1].presence, "unregistered");
        assert_eq!(snap[1].port, None);
        assert_eq!(snap[1].pid, None);
    }

    #[tokio::test]
    async fn test_presence_snapshot_defaults_unregistered_without_entry() {
        let cap = make_test_cap();
        cap.repos_ref()
            .write()
            .await
            .insert("/tmp/proj-x".to_string(), test_repo("proj-x", None));
        let snap = cap.presence_snapshot().await;
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].presence, "unregistered");
        assert_eq!(snap[0].port, None);
    }

    #[tokio::test]
    async fn test_set_presence_overwrites_previous_value() {
        let cap = make_test_cap();
        cap.repos_ref()
            .write()
            .await
            .insert("/tmp/proj-r".to_string(), test_repo("proj-r", None));
        cap.set_presence("/tmp/proj-r", RepoPresenceState::Connected)
            .await;
        assert_eq!(cap.presence_snapshot().await[0].presence, "connected");
        cap.set_presence("/tmp/proj-r", RepoPresenceState::Unregistered)
            .await;
        assert_eq!(cap.presence_snapshot().await[0].presence, "unregistered");
    }

    #[tokio::test]
    async fn test_remove_repo_clears_presence() {
        let cap = make_test_cap();
        let dir = std::env::temp_dir();
        let path = dir.to_string_lossy().to_string();
        cap.add_repo("presence-cleanup", &path).await.unwrap();
        let key = normalize_path_key(std::path::Path::new(&path));
        cap.set_presence(&key, RepoPresenceState::Connected).await;
        {
            let presence = cap.process_presence_ref();
            assert!(presence.read().await.contains_key(&key));
        }
        cap.remove_repo(&path).await.unwrap();
        let presence = cap.process_presence_ref();
        assert!(
            !presence.read().await.contains_key(&key),
            "remove_repo は presence entry を回収すべき"
        );
    }

    #[tokio::test]
    async fn test_add_repo_success() {
        let cap = make_test_cap();
        let dir = std::env::temp_dir();
        let path = dir.to_string_lossy().to_string();

        let result = cap.add_repo("test-repo", &path).await;
        assert!(result.is_ok());

        let info = result.unwrap();
        assert_eq!(info.name, "test-repo");
        assert_eq!(info.process_status, RepoStatus::Stopped);
        assert_eq!(info.port, None);
    }

    #[tokio::test]
    async fn test_add_repo_duplicate_path() {
        let cap = make_test_cap();
        let dir = std::env::temp_dir();
        let path = dir.to_string_lossy().to_string();

        cap.add_repo("first", &path).await.unwrap();
        let result = cap.add_repo("second", &path).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("already exists"));
    }

    #[tokio::test]
    async fn test_add_repo_empty_name() {
        let cap = make_test_cap();
        let dir = std::env::temp_dir();
        let path = dir.to_string_lossy().to_string();

        let result = cap.add_repo("", &path).await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("cannot be empty"));
    }

    #[tokio::test]
    async fn test_add_repo_whitespace_name() {
        let cap = make_test_cap();
        let dir = std::env::temp_dir();
        let path = dir.to_string_lossy().to_string();

        let result = cap.add_repo("   ", &path).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_add_repo_nonexistent_path() {
        let cap = make_test_cap();
        let result = cap
            .add_repo("ghost", "/nonexistent/path/that/does/not/exist")
            .await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("not a directory"));
    }

    #[tokio::test]
    async fn test_remove_repo_success() {
        let cap = make_test_cap();
        let dir = std::env::temp_dir();
        let path = dir.to_string_lossy().to_string();

        cap.add_repo("removable", &path).await.unwrap();
        let result = cap.remove_repo(&path).await;
        assert!(result.is_ok());

        let repos = cap.list_repos().await;
        assert!(repos.is_empty());
    }

    #[tokio::test]
    async fn test_remove_repo_not_found() {
        let cap = make_test_cap();
        let result = cap.remove_repo("/nonexistent").await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("not found"));
    }

    #[tokio::test]
    async fn test_remove_repo_reclaims_sub_ground_not_main() {
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};

        let cap = make_test_cap();
        let tmp =
            std::env::temp_dir().join(format!("vp-test-bdestroy-reclaim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let repo_path = tmp.to_string_lossy().to_string();
        cap.add_repo("bdestroy", &repo_path).await.unwrap();

        let sub_dir = tmp.join(".vp").join("lanes").join("foo");
        std::fs::create_dir_all(&sub_dir).unwrap();
        assert!(sub_dir.exists());

        let key = normalize_path_key(&PathBuf::from(&repo_path));
        let mk = |addr: LaneAddress, cwd: &str| LaneInfo {
            id: Default::default(),
            address: addr,
            state: LaneState::Running,
            agent: "claude".to_string(),
            created_at: "2026-06-20T00:00:00Z".to_string(),
            pid: None,
            cwd: cwd.to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        };
        let main = mk(LaneAddress::root("bdestroy"), &repo_path);
        let sub = mk(
            LaneAddress::sub("bdestroy", "foo"),
            &sub_dir.to_string_lossy(),
        );
        cap.lane_registry_ref()
            .write()
            .await
            .insert(key.clone(), vec![main, sub]);

        cap.remove_repo(&repo_path).await.unwrap();

        assert!(
            !sub_dir.exists(),
            "sub ground (worktree) は daemon が reclaim する"
        );
        assert!(
            tmp.exists(),
            "root = repo root は絶対に消さない (user の repo)"
        );
        assert!(
            cap.lane_registry_ref().read().await.get(&key).is_none(),
            "repo remove で lane descriptor も回収される"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn test_sync_does_not_revive_repo_that_had_sub() {
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};

        let cap = make_test_cap();
        let tmp = std::env::temp_dir().join(format!("vp-test-sync-revive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let repo_path = tmp.to_string_lossy().to_string();
        cap.add_repo("hasperf", &repo_path).await.unwrap();

        let key = normalize_path_key(&PathBuf::from(&repo_path));
        let sub = LaneInfo {
            id: Default::default(),
            address: LaneAddress::sub("hasperf", "foo"),
            state: LaneState::Running,
            agent: "claude".to_string(),
            created_at: "2026-07-11T00:00:00Z".to_string(),
            pid: None,
            cwd: tmp.join(".vp/lanes/foo").to_string_lossy().to_string(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        };
        cap.lane_registry_ref()
            .write()
            .await
            .insert(key.clone(), vec![sub]);

        cap.remove_repo(&repo_path).await.unwrap();
        assert!(cap.list_repos().await.is_empty(), "削除で repo は消える");

        let outcome = cap.sync_repos().await.unwrap();
        assert!(outcome.removed.is_empty());
        assert!(
            cap.list_repos().await.is_empty(),
            "sub を抱えていた repo も sync で復活しない (resurrection 回帰)"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn test_create_lane_without_repo_runtime_is_explicit_error() {
        let mut cap = make_test_cap();
        let db = std::sync::Arc::new(crate::db::VpDb::connect_mem().await.unwrap());
        db.define_schema().await.unwrap();
        cap.set_vpdb(db.clone());

        let parent = std::env::temp_dir().join(format!("vp-test-bcreate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        let tmp = parent.join("bcreate");
        std::fs::create_dir_all(&tmp).unwrap();
        let repo_path = tmp.to_string_lossy().to_string();
        cap.add_repo("bcreate", &repo_path).await.unwrap();

        let err = cap
            .create_lane(&repo_path, "foo", "test/foo", "claude")
            .await
            .expect_err("repo runtime 不在では作れない");
        let msg = err.to_string();
        assert!(
            msg.contains("repo"),
            "理由が repo 側にあることが伝わる: {msg}"
        );

        assert!(
            !tmp.join(".vp").join("lanes").join("foo").exists(),
            "拒否された create は worktree を作らない"
        );
        assert!(
            db.list_lanes().await.unwrap().is_empty(),
            "拒否された create は descriptor を書かない"
        );

        let _ = std::fs::remove_dir_all(&parent);
    }

    #[tokio::test]
    async fn test_daemon_entry_and_core_reject_names_identically() {
        let cap = make_test_cap();
        let state = crate::repo::state::build_test_app_state().await;
        let parent = std::env::temp_dir().join(format!("vp-test-parity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        let tmp = parent.join("parity");
        std::fs::create_dir_all(&tmp).unwrap();
        let repo_path = tmp.to_string_lossy().to_string();

        for bad in ["", "   ", "root", "../etc/passwd", "foo bar", "-leading"] {
            let daemon_err = cap
                .create_lane(&repo_path, bad, "test/x", "claude")
                .await
                .expect_err("Daemon 入口は拒否する")
                .to_string();
            let core_err = crate::repo::lane::lifecycle::create_sub_orchestrated(
                &state,
                crate::repo::lane::lifecycle::build_create_lane_req(bad, "test/x", "claude"),
            )
            .await
            .expect_err("core も拒否する");
            assert_eq!(
                daemon_err, core_err,
                "両入口が同じ理由で拒否すること (name={bad:?})"
            );
        }

        let _ = std::fs::remove_dir_all(&parent);
    }

    #[tokio::test]
    async fn test_create_lane_rejects_reserved_name_without_touching_db() {
        // `with_root` は実 PTY を spawn して replay を `vp_state_dir()` に書くので、user の実 state を汚さないよう隔離する。
        let _state = crate::test_env::state_dir_async().await;
        let mut cap = make_test_cap();
        let db = std::sync::Arc::new(crate::db::VpDb::connect_mem().await.unwrap());
        db.define_schema().await.unwrap();
        cap.set_vpdb(db.clone());

        let parent = std::env::temp_dir().join(format!("vp-test-reserved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        let tmp = parent.join("reserved");
        std::fs::create_dir_all(&tmp).unwrap();
        let repo_path = tmp.to_string_lossy().to_string();
        let key = normalize_path_key(&PathBuf::from(&repo_path));

        let main = crate::repo::lane::LanePool::with_root("reserved", repo_path.clone());
        let lead_info = main.list().into_iter().next().expect("root descriptor");
        db.upsert_lane(&key, &lead_info).await.unwrap();
        let addr_str = lead_info.address.to_string();
        assert_eq!(addr_str, "reserved/lane/lead");

        let err = cap
            .create_lane(&repo_path, "lead", "test/x", "claude")
            .await
            .expect_err("予約名は Err");
        assert!(
            err.to_string().contains("reserved"),
            "入口の gate が理由を伝える: {err}"
        );

        let rows = db.list_lanes().await.unwrap();
        let survivor = rows
            .iter()
            .find(|(p, i)| p == &key && i.address.to_string() == addr_str);
        assert!(
            survivor.is_some(),
            "拒否された create は開発起点 descriptor を消してはならない: {rows:?}"
        );
        assert_eq!(rows.len(), 1, "余計な行も作らない: {rows:?}");

        let _ = std::fs::remove_dir_all(&parent);
    }

    #[tokio::test]
    async fn test_reconcile_lanes_heals_lifecycle_by_ground() {
        use crate::repo::lane::{LaneAddress, LaneInfo, LaneState};

        let mut cap = make_test_cap();
        let db = std::sync::Arc::new({
            let d = crate::db::VpDb::connect_mem().await.unwrap();
            d.define_schema().await.unwrap();
            d
        });
        cap.set_vpdb(db.clone());

        let parent = std::env::temp_dir().join(format!("vp-test-reconcile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        let alive_dir = parent.join("proj/.vp/lanes/alive");
        std::fs::create_dir_all(&alive_dir).unwrap();
        let gone_dir = parent.join("proj/.vp/lanes/gone");

        let key = "/test/proj";
        let mk = |name: &str, cwd: &std::path::Path| LaneInfo {
            id: Default::default(),
            address: LaneAddress::sub("proj", name),
            state: LaneState::Spawning,
            agent: "claude".to_string(),
            created_at: "2026-06-20T00:00:00Z".to_string(),
            pid: None,
            cwd: cwd.to_string_lossy().into_owned(),
            sub_status: None,
            branch: None,
            cc_session_id: None,
            sessions: None,
            engine_session_id: None,
            agent_name: None,
            flow_state: None,
        };
        cap.lane_registry_ref().write().await.insert(
            key.to_string(),
            vec![mk("alive", &alive_dir), mk("gone", &gone_dir)],
        );
        db.upsert_lane_lifecycle(key, "proj/lane/alive", "provisioning")
            .await
            .unwrap();
        db.upsert_lane_lifecycle(key, "proj/lane/gone", "ready")
            .await
            .unwrap();

        cap.reconcile_lanes().await;

        let rows = db.list_lane_lifecycles().await.unwrap();
        let get = |a: &str| {
            rows.iter()
                .find(|(_, addr, _)| addr == a)
                .map(|(_, _, lc)| lc.clone())
        };
        assert_eq!(
            get("proj/lane/alive").as_deref(),
            Some("ready"),
            "provisioning + ground 在り → ready (provision 完了)"
        );
        assert_eq!(
            get("proj/lane/gone").as_deref(),
            Some("dead"),
            "ready + ground 外部削除 → dead (user の rm 尊重)"
        );

        let _ = std::fs::remove_dir_all(&parent);
    }

    #[tokio::test]
    async fn test_sync_repos_prunes_ghosts_only() {
        let cap = make_test_cap();
        let real = std::env::temp_dir().to_string_lossy().to_string();
        cap.add_repo("real", &real).await.unwrap();

        let outcome = cap.sync_repos().await.unwrap();
        assert!(outcome.removed.is_empty(), "実在 dir は ghost 除去されない");
        assert_eq!(cap.list_repos().await.len(), 1, "sync は repo を増やさない");
    }

    #[tokio::test]
    async fn test_sync_does_not_revive_removed_repo() {
        let cap = make_test_cap();
        let dir = std::env::temp_dir().to_string_lossy().to_string();

        cap.add_repo("victim", &dir).await.unwrap();
        cap.remove_repo(&dir).await.unwrap();
        assert!(cap.list_repos().await.is_empty(), "削除直後は空");

        let outcome = cap.sync_repos().await.unwrap();
        assert!(outcome.removed.is_empty());
        assert!(
            cap.list_repos().await.is_empty(),
            "sync は削除済 repo を復活させない (resurrection 回帰)"
        );
    }

    #[tokio::test]
    async fn test_rename_repo_success() {
        let cap = make_test_cap();
        let dir = std::env::temp_dir();
        let path = dir.to_string_lossy().to_string();

        cap.add_repo("old-name", &path).await.unwrap();
        let result = cap.rename_repo(&path, "new-name").await;
        assert!(result.is_ok());

        let repos = cap.list_repos().await;
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].name, "new-name");
    }

    #[tokio::test]
    async fn test_rename_repo_empty_name() {
        let cap = make_test_cap();
        let dir = std::env::temp_dir();
        let path = dir.to_string_lossy().to_string();

        cap.add_repo("existing", &path).await.unwrap();
        let result = cap.rename_repo(&path, "").await;
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("cannot be empty"));
    }

    #[tokio::test]
    async fn test_rename_repo_not_found() {
        let cap = make_test_cap();
        let result = cap.rename_repo("/nonexistent", "new").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_resolve_key_by_name() {
        let cap = make_test_cap();
        let dir = std::env::temp_dir();
        let path = dir.to_string_lossy().to_string();

        cap.add_repo("findme", &path).await.unwrap();

        let found = cap.resolve_key_by_name("findme").await;
        assert!(found.is_some());

        let not_found = cap.resolve_key_by_name("nothere").await;
        assert!(not_found.is_none());
    }

    #[tokio::test]
    async fn test_list_repos_empty() {
        let cap = make_test_cap();
        let repos = cap.list_repos().await;
        assert!(repos.is_empty());
    }

    #[tokio::test]
    async fn test_list_running_processes_empty() {
        let cap = make_test_cap();
        let procs = cap.list_running_processes().await;
        assert!(procs.is_empty());
    }

    #[tokio::test]
    async fn stop_process_emits_lifecycle_remove() {
        use crate::daemon::protocol::ProcessLifecycleEvent;

        let cap = make_test_cap();
        let (tx, mut rx) = tokio::sync::broadcast::channel(8);
        // Sender を差し込む前に subscribe しないと、send 時に receiver 不在で取りこぼす。
        {
            let mut c = cap;
            c.set_process_lifecycle_tx(tx);

            c.repos_ref()
                .write()
                .await
                .insert("/tmp/proj-x".to_string(), test_repo("proj-x", Some(33000)));
            c.running_processes_ref().write().await.insert(
                "/tmp/proj-x".to_string(),
                RunningRepo {
                    repo_name: "proj-x".to_string(),
                    port: 33000,
                    pid: 4242,
                    repo_path: "/tmp/proj-x".into(),
                },
            );

            c.stop_process("proj-x").await.expect("stop_process");
        }

        match rx.try_recv() {
            Ok(ProcessLifecycleEvent::Remove { repo_path }) => {
                assert_eq!(repo_path, "/tmp/proj-x");
            }
            other => panic!("Remove イベントが流れるべき: {other:?}"),
        }
    }

    #[tokio::test]
    async fn reorder_repos_emits_repos_changed_once() {
        use crate::daemon::protocol::ProcessLifecycleEvent;

        let mut cap = make_test_cap();
        let (tx, mut rx) = tokio::sync::broadcast::channel(8);
        cap.set_process_lifecycle_tx(tx);
        {
            let repos = cap.repos_ref();
            let mut w = repos.write().await;
            w.insert("/tmp/proj-a".to_string(), test_repo("proj-a", None));
            w.insert("/tmp/proj-b".to_string(), test_repo("proj-b", None));
        }

        cap.reorder_repos(&["/tmp/proj-b".to_string(), "/tmp/proj-a".to_string()])
            .await
            .expect("reorder_repos");

        assert_eq!(
            rx.try_recv().expect("ReposChanged が 1 回流れる"),
            ProcessLifecycleEvent::ReposChanged
        );
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ),
            "1 操作で 2 回流さない"
        );
    }

    #[tokio::test]
    async fn set_repo_atlas_normalizes_three_states_and_emits_repos_changed() {
        use crate::daemon::protocol::ProcessLifecycleEvent;

        let mut cap = make_test_cap();
        let (tx, mut rx) = tokio::sync::broadcast::channel(8);
        cap.set_process_lifecycle_tx(tx);
        cap.repos_ref()
            .write()
            .await
            .insert("/tmp/proj-a".to_string(), test_repo("proj-a", None));
        *cap.repo_order.write().await = vec!["/tmp/proj-a".to_string()];

        let atlas_of =
            |cap: RepoManagerCapability| async move { cap.list_repos().await[0].atlas.clone() };

        cap.set_repo_atlas("/tmp/proj-a", Some(" vantage-point "))
            .await
            .expect("promote");
        assert_eq!(
            atlas_of(cap.clone()).await.as_deref(),
            Some("vantage-point")
        );
        assert_eq!(
            rx.try_recv().expect("昇格で流れる"),
            ProcessLifecycleEvent::ReposChanged
        );

        cap.set_repo_atlas(
            "/tmp/proj-a",
            Some(" creo-memories , plugins,CREO-MEMORIES "),
        )
        .await
        .expect("multi");
        assert_eq!(
            atlas_of(cap.clone()).await.as_deref(),
            Some("creo-memories,plugins"),
            "複数所属は正規化したカンマ区切りで保存する（先頭 = Primary）"
        );

        cap.set_repo_atlas("/tmp/proj-a", Some("  "))
            .await
            .expect("opt out");
        assert_eq!(
            atlas_of(cap.clone()).await.as_deref(),
            Some(""),
            "空白だけは解除"
        );

        cap.set_repo_atlas("/tmp/proj-a", None)
            .await
            .expect("inherit");
        assert_eq!(atlas_of(cap.clone()).await, None);

        assert!(
            cap.set_repo_atlas("/tmp/missing", Some("x")).await.is_err(),
            "未登録の repo は Err"
        );
    }

    #[tokio::test]
    async fn rename_and_set_enabled_emit_repos_changed() {
        use crate::daemon::protocol::ProcessLifecycleEvent;

        let mut cap = make_test_cap();
        let (tx, mut rx) = tokio::sync::broadcast::channel(8);
        cap.set_process_lifecycle_tx(tx);
        cap.repos_ref()
            .write()
            .await
            .insert("/tmp/proj-a".to_string(), test_repo("proj-a", None));
        *cap.repo_order.write().await = vec!["/tmp/proj-a".to_string()];

        cap.rename_repo("/tmp/proj-a", "proj-renamed")
            .await
            .expect("rename_repo");
        assert_eq!(
            rx.try_recv().expect("rename で流れる"),
            ProcessLifecycleEvent::ReposChanged
        );

        cap.set_repo_enabled("/tmp/proj-a", false)
            .await
            .expect("set_repo_enabled");
        assert_eq!(
            rx.try_recv().expect("set_enabled で流れる"),
            ProcessLifecycleEvent::ReposChanged
        );
    }
}
