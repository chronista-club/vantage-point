//! 常駐ローカル推論の supervisor（action）— daemon / `vp bokka serve` が 1 本だけ回す。
//!
//! 1 tick ごとに「役割 → 観測 → 計画（[`super::plan_backend`]）→ 実行 → 状態ファイル」を回す。
//!
//! - 「セッションの命名」が OFF なら常駐を降ろして `disabled`。
//! - 既存の loopback サーバー（`VP_BOKKA_INFER_URL` / LM Studio / 前回の常駐）があればそれを使う。
//! - 無ければ `llama-server` で `.gguf`（PLaMo 第一）を loopback 専用ポートに起こし、常時ウォームに保つ。
//! - `VP_BOKKA_IDLE_TTL_SECS` > 0 の時だけ、最後の推論からその秒数で降ろす（次の推論で起き直す）。
//! - 自分で起こした子は `kill_on_drop`。daemon が落ちて孤児になった常駐は、次の起動で `Resident` として拾う。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use tokio::process::{Child, Command};
use tokio::sync::watch;

use super::{
    BackendPlan, ExistingSource, GgufCandidate, PROBE_PORTS, PlanInputs, ProbeResult,
    ResidentSettings, ResidentState, ResidentStatus, detect_llama_server, detect_lms,
    discover_gguf, llama_server_args, loopback_base_for_port, plan_backend, probe_models,
    publish_endpoint, select_chat_model, select_embed_model, server_log_path, write_status,
};
use crate::roles::{BokkaRole, load_role_states};

const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// 起こした後、モデル読み込みを待つ上限。
const READY_TIMEOUT: Duration = Duration::from_secs(180);
/// 落ちた子を起こし直すまでの待ち（連続失敗で伸ばす上限）。
const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// 状態に変化が無くても書き直す間隔（`updated_at` の鮮度）。
const HEARTBEAT: Duration = Duration::from_secs(120);

/// supervisor の設定。
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    pub state_dir: PathBuf,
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
    started: Instant,
    ready: bool,
}

/// 状態のうち「変わったら書く」部分。
fn significant(
    s: &ResidentStatus,
) -> (
    ResidentState,
    String,
    Option<String>,
    Option<String>,
    Option<u32>,
    String,
) {
    (
        s.state,
        s.backend.clone(),
        s.endpoint.clone(),
        s.chat_model.clone(),
        s.pid,
        s.message.clone(),
    )
}

struct Supervisor {
    cfg: SupervisorConfig,
    child: Option<Managed>,
    failures: u32,
    next_spawn_at: Option<Instant>,
    lms_attempted: bool,
    idle_at_secs: Option<u64>,
    last_written: Option<(ResidentStatus, Instant)>,
}

/// supervisor を回す。`shutdown` が `true` になったら子を降ろして `stopped` を書いて戻る。
pub async fn run(cfg: SupervisorConfig, mut shutdown: watch::Receiver<bool>) {
    if !cfg.settings.enabled {
        let st = ResidentStatus::new(
            ResidentState::Stopped,
            "none",
            "VP_BOKKA_RESIDENT=off のため常駐を管理しません",
        );
        let _ = write_status(&cfg.state_dir, &st);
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
    };
    loop {
        sup.tick().await;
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
    sup.stop_child().await;
    publish_endpoint(None);
    let st = ResidentStatus::new(ResidentState::Stopped, "none", "supervisor を停止しました");
    let _ = write_status(&sup.cfg.state_dir, &st);
}

impl Supervisor {
    fn write(&mut self, mut status: ResidentStatus) {
        status.idle_ttl_secs = self.cfg.settings.idle_ttl_secs;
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
            let _ = tokio::time::timeout(Duration::from_secs(5), m.child.wait()).await;
        }
    }

    fn ready_status(
        backend: &str,
        source: Option<ExistingSource>,
        probe: &ProbeResult,
        model_path: Option<String>,
        pid: Option<u32>,
    ) -> ResidentStatus {
        let mut st = ResidentStatus::new(ResidentState::Ready, backend, "推論先が応答しています");
        st.source = source;
        st.endpoint = Some(probe.endpoint.clone());
        st.chat_model = select_chat_model(&probe.models);
        st.embed_model = select_embed_model(&probe.models);
        st.latency_ms = probe.latency_ms;
        st.model_path = model_path;
        st.pid = pid;
        st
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

        let inputs = self.observe().await;
        match plan_backend(&inputs.0) {
            BackendPlan::Existing { base_url, source } => {
                let probe = match &inputs.1 {
                    Some(p) if p.endpoint == base_url => p.clone(),
                    _ => probe_models(&base_url, PROBE_TIMEOUT).await,
                };
                publish_endpoint(Some(base_url));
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
                self.spawn_llama(bin, model, port);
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

    /// 計画の材料を集める（probe と探索）。2 つ目は override / 探索で応答した probe（再利用用）。
    async fn observe(&self) -> (PlanInputs, Option<ProbeResult>) {
        let s = &self.cfg.settings;
        let mut inputs = PlanInputs {
            override_url: s.override_url.clone(),
            resident_port: s.port,
            ..PlanInputs::default()
        };
        let mut reuse = None;
        if let Some(raw) = s.override_url.as_deref()
            && super::validate_loopback_url(raw).is_some()
        {
            let p = probe_models(raw, PROBE_TIMEOUT).await;
            inputs.override_alive = p.ok;
            if p.ok {
                reuse = Some(p);
            }
            return (inputs, reuse);
        }
        let resident = probe_models(&loopback_base_for_port(s.port), PROBE_TIMEOUT).await;
        inputs.resident_alive = resident.ok;
        if resident.ok {
            return (inputs, Some(resident));
        }
        for port in PROBE_PORTS {
            let p = probe_models(&loopback_base_for_port(*port), PROBE_TIMEOUT).await;
            // チャットモデルが載っていないサーバーは「使える既存」と見なさない。
            if p.ok && select_chat_model(&p.models).is_some() {
                inputs.probed_url = Some(p.endpoint.clone());
                reuse = Some(p);
                break;
            }
        }
        let exists = |p: &std::path::Path| p.is_file();
        inputs.llama_server = detect_llama_server(|k| std::env::var(k).ok(), exists);
        inputs.lms = detect_lms(self.cfg.home.as_deref(), exists);
        inputs.gguf = match s.gguf_override.as_ref().filter(|p| p.is_file()) {
            Some(p) => vec![GgufCandidate {
                name: p
                    .file_stem()
                    .and_then(|x| x.to_str())
                    .unwrap_or("bokka-local")
                    .to_string(),
                bytes: std::fs::metadata(p).map(|m| m.len()).unwrap_or(0),
                path: p.clone(),
            }],
            None => discover_gguf(&super::default_gguf_roots(
                self.cfg.home.as_deref(),
                self.cfg.models_dir.as_deref(),
            )),
        };
        (inputs, reuse)
    }

    fn spawn_llama(&mut self, bin: PathBuf, model: GgufCandidate, port: u16) {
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
        let base = m.base.clone();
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
            publish_endpoint(Some(base));
            self.write(Self::ready_status("llama-server", None, &probe, path, pid));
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
