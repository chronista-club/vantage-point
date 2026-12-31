//! 常駐ローカル推論の supervisor（action）— daemon / `vp bokka serve` が 1 本だけ回す。
//!
//! 1 tick ごとに「役割 → 観測 → 計画（[`super::plan_backend`]）→ 実行 → 状態ファイル」を回す。
//!
//! - 「セッションの命名」が OFF なら常駐を降ろして `disabled`。
//! - 既存の loopback サーバー（`VP_BOKKA_INFER_URL` / LM Studio / 前回の常駐）があればそれを使う。
//! - 無ければ `llama-server` で `.gguf`（PLaMo 第一）を loopback 専用ポートに起こし、常時ウォームに保つ。
//! - `VP_BOKKA_IDLE_TTL_SECS` > 0 の時だけ、最後の推論からその秒数で降ろす（次の推論で起き直す）。
//! - 予定の実行（[`crate::scheduler`]）は、ロックを持っている間だけ別 task で回す。常駐の見回りは待たせない。
//! - 自分で起こした子は `kill_on_drop`。daemon が落ちて孤児になった常駐は、次の起動で `Resident` として拾う。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio::process::{Child, Command};
use tokio::sync::watch;

use super::{
    BackendPlan, ExistingSource, GgufCandidate, PROBE_PORTS, PlanInputs, ProbeResult,
    ResidentSettings, ResidentState, ResidentStatus, detect_llama_server, detect_lms,
    discover_gguf, gguf_candidate_from_path, llama_server_args, loopback_base_for_port,
    plan_backend, probe_models, probe_resident_metrics, publish_endpoint, publish_status,
    read_status, select_chat_model, select_embed_model, server_log_path, write_status,
};
use crate::roles::{BokkaRole, load_role_states};

const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// 起こした後、モデル読み込みを待つ上限。
const READY_TIMEOUT: Duration = Duration::from_secs(180);
/// 落ちた子を起こし直すまでの待ち（連続失敗で伸ばす上限）。
const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// 状態に変化が無くても書き直す間隔（`updated_at` の鮮度）。
const HEARTBEAT: Duration = Duration::from_secs(120);
/// 自前 `llama-server` 稼働中に外部サーバー（LM Studio 等）を再プローブする最小間隔。
const EXTERNAL_PROBE_INTERVAL: Duration = Duration::from_secs(12);

/// supervisor の設定。
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    pub state_dir: PathBuf,
    /// 育つ常駐 Bokka の置き場（予定の実行に使う）。
    pub data_dir: PathBuf,
    pub config_path: PathBuf,
    pub models_dir: Option<PathBuf>,
    pub home: Option<PathBuf>,
    pub settings: ResidentSettings,
    pub poll_interval: Duration,
}

impl SupervisorConfig {
    /// 環境変数と既定の置き場から組み立てる。
    #[must_use]
    pub fn from_env(state_dir: PathBuf) -> Self {
        let env = crate::BokkaEnv::from_env().ok();
        Self {
            state_dir,
            data_dir: vp_paths::vp_data_dir(),
            config_path: env.as_ref().map_or_else(
                || vp_paths::vp_config_dir().join("bokka.kdl"),
                |e| e.config_path.clone(),
            ),
            models_dir: env.map(|e| e.models_dir),
            home: dirs::home_dir(),
            settings: ResidentSettings::from_env(),
            poll_interval: Duration::from_secs(15),
        }
    }
}

struct Managed {
    child: Child,
    base: String,
    model: GgufCandidate,
    explicit_gguf: bool,
    started: Instant,
    ready: bool,
}

/// 稼働中の `llama-server` を `bokka.kdl` / env の `.gguf` 変更で入れ替えるべきか判定する（純関数）。
fn should_restart_for_gguf(
    running_path: &Path,
    running_explicit: bool,
    desired: &crate::config::ResidentGgufSetting,
) -> bool {
    match desired {
        crate::config::ResidentGgufSetting::Set(want) => {
            want != running_path && gguf_candidate_from_path(want).is_some()
        }
        crate::config::ResidentGgufSetting::Unset => running_explicit,
        // 編集中の一時的な構文エラーでは稼働中のサーバーを止めない。
        crate::config::ResidentGgufSetting::Invalid => false,
    }
}

/// 自前 `llama-server` 実行中に見つかった外部サーバー（LM Studio 等）へ切り替えるべきか判定する（純関数）。
fn should_switch_to_external(
    override_url: Option<&str>,
    managed_base: &str,
    candidate: &ProbeResult,
) -> bool {
    let has_override = override_url.map(str::trim).is_some_and(|s| !s.is_empty());
    if has_override {
        return false;
    }
    candidate.ok
        && candidate.endpoint != managed_base
        && select_chat_model(&candidate.models).is_some()
}

/// 状態のうち「変わったら書く」部分。
#[derive(Debug, PartialEq, Eq)]
struct SignificantStatus<'a> {
    state: ResidentState,
    backend: &'a str,
    endpoint: Option<&'a str>,
    chat_model: Option<&'a str>,
    available_models: BTreeSet<&'a str>,
    pid: Option<u32>,
    message: &'a str,
}

fn significant(s: &ResidentStatus) -> SignificantStatus<'_> {
    SignificantStatus {
        state: s.state,
        backend: &s.backend,
        endpoint: s.endpoint.as_deref(),
        chat_model: s.chat_model.as_deref(),
        available_models: s
            .available_models
            .iter()
            .map(|m| m.trim())
            .filter(|m| !m.is_empty())
            .collect(),
        pid: s.pid,
        message: &s.message,
    }
}

struct Supervisor {
    cfg: SupervisorConfig,
    child: Option<Managed>,
    failures: u32,
    next_spawn_at: Option<Instant>,
    lms_attempted: bool,
    idle_at_secs: Option<u64>,
    last_written: Option<(ResidentStatus, Instant)>,
    last_external_probe_at: Option<Instant>,
}

/// supervisor 単一所有ロックファイルの置き場（daemon と `vp bokka serve` の二重稼働防止）。
#[must_use]
pub fn supervisor_lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join("bokka").join("supervisor.lock")
}

/// OS ファイルロック（プロセス終了・クラッシュ時にカーネルが自動解放する）。
pub struct SupervisorLock(#[allow(dead_code)] std::fs::File);

/// supervisor の単一所有ロックを非ブロッキングで取得する。
/// 既に別プロセス／タスクが保持していれば `Ok(None)` を返す。
pub fn try_acquire_lock(state_dir: &Path) -> crate::Result<Option<SupervisorLock>> {
    let lock_path = supervisor_lock_path(state_dir);
    if let Some(dir) = lock_path.parent() {
        std::fs::create_dir_all(dir).map_err(|source| crate::BokkaError::Io {
            context: format!("create {}", dir.display()),
            source,
        })?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|source| crate::BokkaError::Io {
            context: format!("open {}", lock_path.display()),
            source,
        })?;
    match file.try_lock() {
        Ok(()) => Ok(Some(SupervisorLock(file))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(source)) => Err(crate::BokkaError::Io {
            context: format!("lock {}", lock_path.display()),
            source,
        }),
    }
}

/// supervisor を回す。`shutdown` が `true` になったら子を降ろして `stopped` を書いて戻る。
pub async fn run(cfg: SupervisorConfig, shutdown: watch::Receiver<bool>) {
    run_with_lock(cfg, None, shutdown).await;
}

/// 事前取得済みの [`SupervisorLock`]（`vp bokka serve` 等）または遅延ロック取得（daemon）で supervisor を回す。
/// 別プロセスが既にロックを保持している間は、状態ファイルも子プロセスも触らず待機し、相手が降りたら引き継ぐ。
pub async fn run_with_lock(
    cfg: SupervisorConfig,
    mut held_lock: Option<SupervisorLock>,
    mut shutdown: watch::Receiver<bool>,
) {
    if !cfg.settings.enabled {
        let lock = match held_lock.take() {
            Some(l) => Some(l),
            None => try_acquire_lock(&cfg.state_dir).ok().flatten(),
        };
        if let Some(_guard) = lock {
            let st = ResidentStatus::new(
                ResidentState::Stopped,
                "none",
                "VP_BOKKA_RESIDENT=off のため常駐を管理しません",
            );
            let _ = write_status(&cfg.state_dir, &st);
        }
        return;
    }
    let poll = cfg.poll_interval;
    let mut sup = Supervisor {
        cfg,
        child: None,
        failures: 0,
        next_spawn_at: None,
        lms_attempted: false,
        idle_at_secs: None,
        last_written: None,
        last_external_probe_at: None,
    };
    // drop / shutdown で、走っている HTTP / CLI ごと止まる。
    let mut schedules = tokio::task::JoinSet::new();
    loop {
        if *shutdown.borrow() {
            break;
        }
        if held_lock.is_none() {
            match try_acquire_lock(&sup.cfg.state_dir) {
                Ok(Some(lock)) => {
                    held_lock = Some(lock);
                }
                Ok(None) => {
                    // 別 supervisor（`vp bokka serve` 等）が稼働中: 相手の Ready endpoint だけ同期して譲る
                    let ext_ep = read_status(&sup.cfg.state_dir)
                        .filter(|s| s.state == ResidentState::Ready)
                        .filter(|s| s.supervisor_pid.and_then(super::pid_alive) != Some(false))
                        .and_then(|s| s.endpoint);
                    publish_endpoint(ext_ep);
                }
                Err(e) => {
                    tracing::debug!("bokka-resident: supervisor.lock 取得エラー: {e}");
                }
            }
        }
        if held_lock.is_some() {
            if let Some(Err(e)) = schedules.try_join_next() {
                tracing::error!("bokka-schedule: 異常終了したため起こし直します: {e}");
            }
            if schedules.is_empty() {
                schedules.spawn(crate::scheduler::run(
                    sup.cfg.data_dir.clone(),
                    sup.cfg.state_dir.clone(),
                ));
            }
            tokio::select! {
                biased;
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                () = sup.tick() => {}
            }
        }
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(poll) => {}
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
        if *shutdown.borrow() {
            break;
        }
    }
    // ロックを放す前に止め切る（次の持ち主と重ならないように）。
    schedules.shutdown().await;
    if let Some(_guard) = held_lock {
        sup.stop_child().await;
        publish_endpoint(None);
        let st = ResidentStatus::new(ResidentState::Stopped, "none", "supervisor を停止しました");
        publish_status(Some(st.clone()));
        let _ = write_status(&sup.cfg.state_dir, &st);
    } else {
        publish_endpoint(None);
        publish_status(None);
    }
}

impl Supervisor {
    fn write(&mut self, mut status: ResidentStatus) {
        status.idle_ttl_secs = self.cfg.settings.idle_ttl_secs;
        // メモリ内キャッシュは毎 tick 更新する（`/api/health` がカウンタ変化を I/O ゼロで読める）。
        // disk 書き込みのみ significant + HEARTBEAT で抑える。
        publish_status(Some(status.clone()));
        let changed = self.last_written.as_ref().is_none_or(|(prev, at)| {
            significant(prev) != significant(&status) || at.elapsed() >= HEARTBEAT
        });
        if !changed {
            return;
        }
        if let Err(e) = write_status(&self.cfg.state_dir, &status) {
            tracing::debug!("bokka-resident: 状態ファイルの書き込みに失敗: {e}");
        }
        self.last_written = Some((status, Instant::now()));
    }

    async fn stop_child(&mut self) {
        if let Some(mut m) = self.child.take() {
            let _ = m.child.start_kill();
            let _ = tokio::time::timeout(Duration::from_millis(1500), m.child.wait()).await;
        }
    }

    fn ready_status(
        backend: &str,
        source: Option<ExistingSource>,
        probe: &ProbeResult,
        model_path: Option<String>,
        pid: Option<u32>,
    ) -> ResidentStatus {
        let chat_model = select_chat_model(&probe.models);
        let message = if chat_model.is_some() {
            "推論先が応答しています"
        } else {
            "推論先が応答しています（汎用チャットモデルは未ロード）"
        };
        let mut st = ResidentStatus::new(ResidentState::Ready, backend, message);
        st.source = source;
        st.endpoint = Some(probe.endpoint.clone());
        st.chat_model = chat_model;
        st.embed_model = select_embed_model(&probe.models);
        st.available_models = probe.models.clone();
        st.latency_ms = probe.latency_ms;
        st.model_path = model_path;
        st.pid = pid;
        st
    }

    /// `StartLms` / `Unavailable` でも、実際には `PROBE_PORTS` が `ok && !models.is_empty()` で
    /// 応答していた（翻訳 / Embedding のみロード中）場合は虚偽の「応答しません」を防ぎ
    /// `Ready`（`chat_model: None`、`available_models` 保持）で記録する。
    fn fallback_loaded_non_chat_probe<'a>(
        plan: &BackendPlan,
        probed: Option<&'a ProbeResult>,
    ) -> Option<&'a ProbeResult> {
        if !matches!(
            plan,
            BackendPlan::StartLms { .. } | BackendPlan::Unavailable { .. }
        ) {
            return None;
        }
        probed.filter(|p| p.ok && !p.models.is_empty())
    }

    async fn tick(&mut self) {
        let roles = load_role_states(&self.cfg.config_path);
        if !roles.is_effective(BokkaRole::SessionNaming) {
            self.stop_child().await;
            publish_endpoint(None);
            self.idle_at_secs = None;
            self.write(ResidentStatus::new(
                ResidentState::Disabled,
                "none",
                "「セッションの命名」が OFF のため常駐させていません",
            ));
            return;
        }

        if self.child.is_some() {
            self.tick_managed().await;
            return;
        }

        // アイドルで降ろした後は、次の推論（touch）が来るまで眠らせておく。
        if let Some(idle_at) = self.idle_at_secs {
            if super::last_use_secs() <= idle_at {
                self.write(ResidentStatus::new(
                    ResidentState::Idle,
                    "none",
                    "アイドル自動アンロード中（次の推論で起き直します）",
                ));
                return;
            }
            self.idle_at_secs = None;
        }

        let (inputs, probe, explicit_gguf) = self.observe().await;
        let plan = plan_backend(&inputs);
        if let Some(probe) = Self::fallback_loaded_non_chat_probe(&plan, probe.as_ref()) {
            publish_endpoint(None);
            self.failures = 0;
            self.write(Self::ready_status(
                "existing",
                Some(ExistingSource::Probed),
                probe,
                None,
                None,
            ));
            return;
        }
        match plan {
            BackendPlan::Existing { base_url, source } => {
                let probe = match &probe {
                    Some(p) if p.endpoint == base_url => p.clone(),
                    _ => probe_models(&base_url, PROBE_TIMEOUT).await,
                };
                if select_chat_model(&probe.models).is_some() {
                    publish_endpoint(Some(base_url));
                } else {
                    publish_endpoint(None);
                }
                self.failures = 0;
                self.write(Self::ready_status(
                    "existing",
                    Some(source),
                    &probe,
                    None,
                    None,
                ));
            }
            BackendPlan::SpawnLlama { bin, model, port } => {
                if let Some(at) = self.next_spawn_at
                    && Instant::now() < at
                {
                    let mut st = ResidentStatus::new(
                        ResidentState::Unavailable,
                        "llama-server",
                        format!(
                            "llama-server が落ちたため再起動を待っています（{} 回目）",
                            self.failures
                        ),
                    );
                    st.next_step = Some(format!(
                        "ログを確認: {}",
                        server_log_path(&self.cfg.state_dir).display()
                    ));
                    self.write(st);
                    return;
                }
                self.spawn_llama(bin, model, port, explicit_gguf);
            }
            BackendPlan::StartLms { bin } => {
                if self.lms_attempted {
                    let mut st = ResidentStatus::new(
                        ResidentState::Unavailable,
                        "lms",
                        "lms server start の後も :1234 が応答しません",
                    );
                    st.next_step = Some(
                        "LM Studio でチャットモデル（PLaMo 推奨）を読み込むか、brew install llama.cpp で llama-server を入れてください"
                            .to_string(),
                    );
                    self.write(st);
                    return;
                }
                self.lms_attempted = true;
                let out = tokio::time::timeout(
                    Duration::from_secs(30),
                    Command::new(&bin)
                        .args(["server", "start", "--port", &PROBE_PORTS[0].to_string()])
                        .kill_on_drop(true)
                        .output(),
                )
                .await;
                tracing::info!("bokka-resident: lms server start を試行 ({out:?})");
                self.write(ResidentStatus::new(
                    ResidentState::Starting,
                    "lms",
                    "LM Studio のサーバーを起動しています",
                ));
            }
            BackendPlan::Unavailable { reason, next_step } => {
                publish_endpoint(None);
                let mut st = ResidentStatus::new(ResidentState::Unavailable, "none", reason);
                st.next_step = Some(next_step);
                self.write(st);
            }
        }
    }

    fn configured_gguf(&self) -> crate::config::ResidentGgufSetting {
        if let Some(path) = self.cfg.settings.gguf_override.clone() {
            return crate::config::ResidentGgufSetting::Set(path);
        }
        crate::config::load_resident_gguf_state(&self.cfg.config_path)
    }

    /// 計画の材料を集める（probe と探索）。2 つ目は再利用 probe、3 つ目は `inputs.gguf` を明示指定から組んだか。
    async fn observe(&self) -> (PlanInputs, Option<ProbeResult>, bool) {
        let s = &self.cfg.settings;
        let mut inputs = PlanInputs {
            override_url: s.override_url.clone(),
            resident_port: s.port,
            ..PlanInputs::default()
        };
        let mut reuse = None;
        if let Some(raw) = s
            .override_url
            .as_deref()
            .map(str::trim)
            .filter(|x| !x.is_empty())
        {
            if super::validate_loopback_url(raw).is_some() {
                let p = probe_models(raw, PROBE_TIMEOUT).await;
                inputs.override_alive = p.ok;
                if p.ok {
                    reuse = Some(p);
                }
            }
            return (inputs, reuse, false);
        }
        let resident_base = loopback_base_for_port(s.port);
        let resident = probe_models(&resident_base, PROBE_TIMEOUT).await;
        for port in PROBE_PORTS {
            let candidate_base = loopback_base_for_port(*port);
            if candidate_base == resident_base {
                continue;
            }
            let p = probe_models(&candidate_base, PROBE_TIMEOUT).await;
            // 汎用チャットモデルが載っているサーバーを最優先で採用する。
            if p.ok && select_chat_model(&p.models).is_some() {
                inputs.probed_url = Some(p.endpoint.clone());
                reuse = Some(p);
                break;
            }
            // 翻訳専用 / Embedding モデルのみロード中でも応答自体は保持する。
            if p.ok && !p.models.is_empty() && reuse.is_none() {
                reuse = Some(p);
            }
        }
        // 孤児 Resident 稼働中でも、自己ポート以外の PROBE_PORTS にチャット対応サーバーがあれば優先する。
        if inputs.probed_url.is_none() && resident.ok {
            inputs.resident_alive = true;
            return (inputs, Some(resident), false);
        }
        let exists = |p: &std::path::Path| p.is_file();
        inputs.llama_server = detect_llama_server(|k| std::env::var(k).ok(), exists);
        inputs.lms = detect_lms(self.cfg.home.as_deref(), exists);
        let configured = self.configured_gguf();
        let explicit_gguf = matches!(configured, crate::config::ResidentGgufSetting::Set(_));
        inputs.gguf = match configured {
            crate::config::ResidentGgufSetting::Set(p) => tokio::task::spawn_blocking(move || {
                gguf_candidate_from_path(&p).into_iter().collect()
            })
            .await
            .unwrap_or_default(),
            crate::config::ResidentGgufSetting::Unset
            | crate::config::ResidentGgufSetting::Invalid => {
                let roots = super::default_gguf_roots(
                    self.cfg.home.as_deref(),
                    self.cfg.models_dir.as_deref(),
                );
                tokio::task::spawn_blocking(move || discover_gguf(&roots))
                    .await
                    .unwrap_or_default()
            }
        };
        (inputs, reuse, explicit_gguf)
    }

    fn spawn_llama(&mut self, bin: PathBuf, model: GgufCandidate, port: u16, explicit_gguf: bool) {
        let log_path = server_log_path(&self.cfg.state_dir);
        if let Some(dir) = log_path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let (out, err) = match std::fs::File::create(&log_path) {
            Ok(f) => match f.try_clone() {
                Ok(f2) => (std::process::Stdio::from(f), std::process::Stdio::from(f2)),
                Err(_) => (std::process::Stdio::null(), std::process::Stdio::null()),
            },
            Err(_) => (std::process::Stdio::null(), std::process::Stdio::null()),
        };
        let spawned = Command::new(&bin)
            .args(llama_server_args(&model, port))
            .stdin(std::process::Stdio::null())
            .stdout(out)
            .stderr(err)
            .kill_on_drop(true)
            .spawn();
        match spawned {
            Ok(child) => {
                let pid = child.id();
                tracing::info!(
                    "bokka-resident: llama-server を起動 (pid={pid:?}, model={}, port={port})",
                    model.path.display()
                );
                let mut st = ResidentStatus::new(
                    ResidentState::Starting,
                    "llama-server",
                    format!("{} を読み込み中", model.alias()),
                );
                st.endpoint = Some(loopback_base_for_port(port));
                st.model_path = Some(model.path.display().to_string());
                st.pid = pid;
                self.child = Some(Managed {
                    child,
                    base: loopback_base_for_port(port),
                    model,
                    explicit_gguf,
                    started: Instant::now(),
                    ready: false,
                });
                self.write(st);
            }
            Err(e) => {
                self.note_failure();
                let mut st = ResidentStatus::new(
                    ResidentState::Unavailable,
                    "llama-server",
                    format!("llama-server を起動できません: {e}"),
                );
                st.next_step = Some(format!("{} を確認してください", bin.display()));
                self.write(st);
            }
        }
    }

    fn note_failure(&mut self) {
        self.failures = self.failures.saturating_add(1);
        let secs = 15u64.saturating_mul(1u64 << self.failures.min(5));
        self.next_spawn_at = Some(Instant::now() + Duration::from_secs(secs).min(MAX_BACKOFF));
    }

    async fn tick_managed(&mut self) {
        let Some(m) = self.child.as_mut() else {
            return;
        };
        if let Ok(Some(code)) = m.child.try_wait() {
            tracing::warn!("bokka-resident: llama-server が終了しました ({code})");
            self.child = None;
            publish_endpoint(None);
            self.note_failure();
            let mut st = ResidentStatus::new(
                ResidentState::Unavailable,
                "llama-server",
                format!("llama-server が終了しました（{code}）"),
            );
            st.next_step = Some(format!(
                "ログを確認: {}",
                server_log_path(&self.cfg.state_dir).display()
            ));
            self.write(st);
            return;
        }
        let desired_gguf = self.configured_gguf();
        let (restart_for_gguf, running_path, base) = {
            let Some(m) = self.child.as_ref() else {
                return;
            };
            (
                should_restart_for_gguf(&m.model.path, m.explicit_gguf, &desired_gguf),
                m.model.path.clone(),
                m.base.clone(),
            )
        };
        if restart_for_gguf {
            tracing::info!(
                "bokka-resident: 設定変更のため llama-server を入れ替えます (from={}, to={:?})",
                running_path.display(),
                desired_gguf
            );
            self.stop_child().await;
            publish_endpoint(None);
            self.failures = 0;
            self.next_spawn_at = None;
            self.idle_at_secs = None;
            self.write(ResidentStatus::new(
                ResidentState::Starting,
                "llama-server",
                "設定変更のためモデルを入れ替えています",
            ));
            return;
        }
        // override 未設定時は後から起動した LM Studio 等（:1234）を検出し、見つかったら切り替える。
        let no_override = self
            .cfg
            .settings
            .override_url
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty);
        if no_override
            && self
                .last_external_probe_at
                .is_none_or(|at| at.elapsed() >= EXTERNAL_PROBE_INTERVAL)
        {
            self.last_external_probe_at = Some(Instant::now());
            for port in PROBE_PORTS {
                let candidate_base = loopback_base_for_port(*port);
                if candidate_base == base {
                    continue;
                }
                let ext = probe_models(&candidate_base, PROBE_TIMEOUT).await;
                if should_switch_to_external(self.cfg.settings.override_url.as_deref(), &base, &ext)
                {
                    tracing::info!(
                        "bokka-resident: 外部推論サーバー {} を検出したため自前 llama-server を停止して切り替えます",
                        ext.endpoint
                    );
                    publish_endpoint(Some(ext.endpoint.clone()));
                    self.failures = 0;
                    self.idle_at_secs = None;
                    self.next_spawn_at = None;
                    let st = Self::ready_status(
                        "existing",
                        Some(ExistingSource::Probed),
                        &ext,
                        None,
                        None,
                    );
                    self.write(st);
                    self.stop_child().await;
                    return;
                }
            }
        }
        let probe = probe_models(&base, PROBE_TIMEOUT).await;
        let Some(m) = self.child.as_mut() else {
            return;
        };
        if probe.ok {
            m.ready = true;
            self.failures = 0;
            let ttl = self.cfg.settings.idle_ttl_secs;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let started_secs = now.saturating_sub(m.started.elapsed().as_secs());
            let last = super::last_use_secs().max(started_secs);
            if ttl > 0 && now.saturating_sub(last) >= ttl {
                tracing::info!("bokka-resident: アイドル {ttl} 秒で常駐を降ろします");
                self.stop_child().await;
                publish_endpoint(None);
                self.idle_at_secs = Some(now);
                self.write(ResidentStatus::new(
                    ResidentState::Idle,
                    "none",
                    "アイドル自動アンロード中（次の推論で起き直します）",
                ));
                return;
            }
            let pid = m.child.id();
            let path = Some(m.model.path.display().to_string());
            // endpoint は metrics probe 待ちの前に公開し、/slots・/metrics の遅延が推論先解決に波及しないようにする。
            publish_endpoint(Some(base.clone()));
            let metrics = probe_resident_metrics(&base, PROBE_TIMEOUT).await;
            let mut st = Self::ready_status("llama-server", None, &probe, path, pid);
            st.metrics = metrics;
            self.write(st);
            return;
        }
        if !m.ready && m.started.elapsed() < READY_TIMEOUT {
            let mut st = ResidentStatus::new(
                ResidentState::Starting,
                "llama-server",
                format!("{} を読み込み中", m.model.alias()),
            );
            st.endpoint = Some(base);
            st.pid = m.child.id();
            self.write(st);
            return;
        }
        // 読み込みが終わらない / Ready だったのに応答しない → 降ろして起こし直す。
        tracing::warn!("bokka-resident: llama-server が応答しないため再起動します");
        self.stop_child().await;
        publish_endpoint(None);
        self.note_failure();
        self.write(ResidentStatus::new(
            ResidentState::Unavailable,
            "llama-server",
            "llama-server が応答しないため再起動を待っています",
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resident::read_status;

    fn test_cfg(dir: &std::path::Path) -> SupervisorConfig {
        SupervisorConfig {
            state_dir: dir.join("state"),
            data_dir: dir.join("data"),
            config_path: dir.join("bokka.kdl"),
            models_dir: Some(dir.join("models")),
            home: Some(dir.join("home")),
            settings: ResidentSettings {
                enabled: true,
                port: 39_999,
                idle_ttl_secs: 0,
                override_url: Some("http://127.0.0.1:1".into()),
                gguf_override: None,
            },
            poll_interval: Duration::from_secs(60),
        }
    }

    #[tokio::test]
    async fn gguf_override_rejects_mmproj_and_embedding_files() {
        let tmp = tempfile::tempdir().unwrap();
        let mmproj = tmp.path().join("mmproj-plamo-3-8b.gguf");
        std::fs::write(&mmproj, b"fake").unwrap();

        let mut cfg = test_cfg(tmp.path());
        cfg.settings.override_url = None;
        cfg.settings.gguf_override = Some(mmproj);
        let sup = Supervisor {
            cfg,
            child: None,
            failures: 0,
            next_spawn_at: None,
            lms_attempted: false,
            idle_at_secs: None,
            last_written: None,
            last_external_probe_at: None,
        };
        let (inputs, _, explicit_gguf) = sup.observe().await;
        assert!(explicit_gguf);
        assert!(
            inputs.gguf.is_empty(),
            "VP_BOKKA_GGUF が mmproj を指すときは候補から除外すべき: {:?}",
            inputs.gguf
        );
    }

    #[tokio::test]
    async fn shutdown_cancels_in_flight_tick_promptly_and_writes_stopped() {
        let tmp = tempfile::tempdir().unwrap();
        // accept するが一切応答しない TCP サーバーで tick() 内の probe (1500ms) を意図的にブロックさせる
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let _hold = tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let mut cfg = test_cfg(tmp.path());
        cfg.settings.override_url = Some(format!("http://127.0.0.1:{port}"));
        let state_dir = cfg.state_dir.clone();
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn(run(cfg, rx));

        // tick() が stalled probe に入るのを待ってから shutdown を送る
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = tx.send(true);

        // PROBE_TIMEOUT (1500ms) を待たずに即座に中断・Stopped 書き込みまで完了すること
        tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("1500ms の probe 完了を待たずに tick を即キャンセルして終了すべき")
            .unwrap();

        let st = read_status(&state_dir).expect("resident.json が書かれていること");
        assert_eq!(st.state, ResidentState::Stopped);
    }

    #[tokio::test]
    async fn concurrent_supervisor_yields_without_clobbering_status() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg1 = test_cfg(tmp.path());
        cfg1.poll_interval = Duration::from_secs(60);
        let cfg2 = cfg1.clone();
        let state_dir = cfg1.state_dir.clone();

        let (tx1, rx1) = watch::channel(false);
        let t1 = tokio::spawn(run(cfg1, rx1));

        // t1 が初回ステータスを書いた後に、手動で Ready マーカーを書いておく
        for _ in 0..40 {
            if read_status(&state_dir).is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let mut marker = ResidentStatus::new(ResidentState::Ready, "llama-server", "owner-active");
        marker.endpoint = Some("http://127.0.0.1:39999".into());
        write_status(&state_dir, &marker).unwrap();

        // 2 本目の supervisor を起動してすぐ止めても、1 本目の resident.json を上書きしないこと
        let (tx2, rx2) = watch::channel(false);
        let t2 = tokio::spawn(run(cfg2, rx2));
        tokio::time::sleep(Duration::from_millis(120)).await;
        let _ = tx2.send(true);
        t2.await.unwrap();

        let after_second = read_status(&state_dir).expect("status preserved");
        assert_eq!(
            after_second.message, "owner-active",
            "待機側 supervisor が稼働中オーナーの resident.json を壊してはならない: {after_second:?}"
        );
        assert_eq!(after_second.state, ResidentState::Ready);

        let _ = tx1.send(true);
        t1.await.unwrap();
        assert_eq!(
            read_status(&state_dir).unwrap().state,
            ResidentState::Stopped
        );
    }

    /// 予定の実行は、ロックを持つ supervisor だけが、常駐の見回りとは別に進める。
    #[tokio::test]
    async fn schedules_run_beside_a_stalled_tick_only_while_owning_the_lock() {
        use crate::companions::{BrainSpec, create_companion};
        use crate::schedule::{RunStatus, ScheduleSpec, add_schedule, read_schedule_state};

        let tmp = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut cfg = test_cfg(tmp.path());
        cfg.settings.override_url = Some(format!("http://127.0.0.1:{port}"));
        let data = cfg.data_dir.clone();
        std::fs::create_dir_all(&data).unwrap();
        let id = create_companion(&data, "Mina", BrainSpec::default())
            .unwrap()
            .id;
        let sid = add_schedule(
            &data,
            &id,
            ScheduleSpec::Every { minutes: 1 },
            "調子は？",
            &chrono::Local::now(),
        )
        .unwrap()
        .id;
        crate::schedule::request_run(&data, &id, &sid).unwrap();
        let status = || {
            read_schedule_state(&data, &id)
                .unwrap()
                .runs
                .get(&sid)
                .and_then(|r| r.last_status)
        };

        let owner = try_acquire_lock(&cfg.state_dir).unwrap().unwrap();
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn(run(
            SupervisorConfig {
                poll_interval: Duration::from_millis(50),
                ..cfg
            },
            rx,
        ));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(status(), None, "ロックを持たない側は走らせない");
        drop(owner);

        for _ in 0..100 {
            if status().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(status(), Some(RunStatus::Running));
        let _ = tx.send(true);
        tokio::time::timeout(Duration::from_millis(500), task)
            .await
            .expect("実行中でもすぐ止まる")
            .unwrap();
    }

    #[test]
    fn should_switch_to_external_respects_override_endpoint_and_chat_models() {
        let managed = "http://127.0.0.1:39281";
        let lmstudio = ProbeResult {
            endpoint: "http://127.0.0.1:1234".into(),
            ok: true,
            latency_ms: Some(5),
            models: vec!["qwen3.8-27b-mlx".into()],
            error: None,
        };
        assert!(should_switch_to_external(None, managed, &lmstudio));
        assert!(should_switch_to_external(Some("  "), managed, &lmstudio));
        // override 指定中は切り替えない
        assert!(!should_switch_to_external(
            Some("http://127.0.0.1:9999"),
            managed,
            &lmstudio
        ));
        // 同一エンドポイントは切り替えない
        assert!(!should_switch_to_external(
            None,
            "http://127.0.0.1:1234",
            &lmstudio
        ));
        // embedding のみ / 未応答は切り替えない
        let embed_only = ProbeResult {
            models: vec!["text-embedding-nomic-embed-text-v1.5".into()],
            ..lmstudio.clone()
        };
        assert!(!should_switch_to_external(None, managed, &embed_only));
        let down = ProbeResult {
            ok: false,
            ..lmstudio
        };
        assert!(!should_switch_to_external(None, managed, &down));
    }

    #[test]
    fn significant_detects_available_models_changes() {
        let mut a = ResidentStatus::new(ResidentState::Ready, "existing", "ok");
        a.available_models = vec!["qwen3.8-27b-mlx".into(), "google/gemma-4-e4b".into()];
        let mut reordered = a.clone();
        reordered.available_models = vec![
            " google/gemma-4-e4b ".into(),
            "".into(),
            "qwen3.8-27b-mlx".into(),
        ];
        // 応答順序違い・前後空白・空文字では書き直さない
        assert_eq!(significant(&a), significant(&reordered));

        let mut added = a.clone();
        added.available_models.push("openai/gpt-oss-20b".into());
        assert_ne!(significant(&a), significant(&added));

        let st = Supervisor::ready_status(
            "existing",
            Some(ExistingSource::Probed),
            &ProbeResult {
                endpoint: "http://127.0.0.1:1234".into(),
                ok: true,
                latency_ms: Some(4),
                models: vec!["qwen3.8-27b-mlx".into()],
                error: None,
            },
            None,
            None,
        );
        assert_eq!(st.backend, "existing");
        assert_eq!(st.source, Some(ExistingSource::Probed));
        assert_eq!(st.available_models, vec!["qwen3.8-27b-mlx".to_string()]);
    }

    #[test]
    fn fallback_loaded_non_chat_probe_prevents_false_unavailable_and_preserves_models() {
        let non_chat_probe = ProbeResult {
            endpoint: "http://127.0.0.1:1234".into(),
            ok: true,
            latency_ms: Some(3),
            models: vec![
                "plamo-2-translate".into(),
                "text-embedding-nomic-embed-text-v1.5".into(),
            ],
            error: None,
        };
        let start_lms = BackendPlan::StartLms {
            bin: PathBuf::from("/usr/local/bin/lms"),
        };
        let unavailable = BackendPlan::Unavailable {
            reason: "none".into(),
            next_step: "install".into(),
        };
        assert_eq!(
            Supervisor::fallback_loaded_non_chat_probe(&start_lms, Some(&non_chat_probe)),
            Some(&non_chat_probe)
        );
        assert_eq!(
            Supervisor::fallback_loaded_non_chat_probe(&unavailable, Some(&non_chat_probe)),
            Some(&non_chat_probe)
        );

        let st = Supervisor::ready_status(
            "existing",
            Some(ExistingSource::Probed),
            &non_chat_probe,
            None,
            None,
        );
        assert_eq!(st.state, ResidentState::Ready);
        assert!(st.chat_model.is_none());
        assert_eq!(
            st.embed_model.as_deref(),
            Some("text-embedding-nomic-embed-text-v1.5")
        );
        assert_eq!(st.available_models, non_chat_probe.models);
        assert!(st.message.contains("汎用チャットモデルは未ロード"));
    }

    #[test]
    fn should_restart_for_gguf_switches_only_for_valid_changes_or_cleared_override() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("plamo-3-0.8b.gguf");
        let b = tmp.path().join("sarashina2.2-3b-instruct-Q4_K_M.gguf");
        let bad = tmp.path().join("mmproj-model.gguf");
        let missing = tmp.path().join("missing.gguf");
        std::fs::write(&a, b"gguf").unwrap();
        std::fs::write(&b, b"gguf").unwrap();
        std::fs::write(&bad, b"gguf").unwrap();

        use crate::config::ResidentGgufSetting;

        assert!(!should_restart_for_gguf(
            &a,
            true,
            &ResidentGgufSetting::Set(a.clone())
        ));
        assert!(should_restart_for_gguf(
            &a,
            false,
            &ResidentGgufSetting::Set(b.clone())
        ));
        assert!(should_restart_for_gguf(
            &a,
            true,
            &ResidentGgufSetting::Set(b.clone())
        ));
        assert!(!should_restart_for_gguf(
            &a,
            false,
            &ResidentGgufSetting::Set(bad)
        ));
        assert!(!should_restart_for_gguf(
            &a,
            false,
            &ResidentGgufSetting::Set(missing)
        ));
        assert!(!should_restart_for_gguf(
            &a,
            false,
            &ResidentGgufSetting::Unset
        ));
        assert!(should_restart_for_gguf(
            &b,
            true,
            &ResidentGgufSetting::Unset
        ));
        assert!(!should_restart_for_gguf(
            &b,
            true,
            &ResidentGgufSetting::Invalid
        ));
    }
}
