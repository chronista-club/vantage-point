//! `vp bokka` — 歩荷くん CLI（ローカル SLM / Embedding の荷揚げ・台帳管理）。
//!
//! 実装の正本は `crates/vp-bokka`。ここは引数定義・進捗表示・JSON/人間向け出力の薄い配線層。

use anyhow::Result;
use clap::Subcommand;
use vp_bokka::{
    Bokka, CheckReport, CheckStatus, InitResult, LocalModelEntry, PinResult, PullProgress,
    PullReport, RmResult, SyncReport, UnpinResult, format_bytes,
};

#[derive(Subcommand, Debug)]
pub enum BokkaCommands {
    /// 既定 4 モデル（PLaMo-3 / Embedding / Qwen3-pfn）の bokka.kdl を生成する
    Init {
        /// 既存の bokka.kdl を既定内容で上書きする
        #[arg(long)]
        force: bool,
        /// JSON 形式で出力する
        #[arg(long)]
        json: bool,
    },
    /// pin 済みモデル（--all で pfnet カタログ含む）の更新・取得状態を確認する
    Check {
        /// pfnet の主要ローカルモデルカタログも併せて確認する
        #[arg(long)]
        all: bool,
        /// JSON 形式で出力する
        #[arg(long)]
        json: bool,
    },
    /// モデルを bokka.kdl に pin する（<org>/<model>）
    Pin {
        /// Hugging Face の repo_id（例: pfnet/plamo-embedding-1b）
        repo_id: String,
        /// 追跡する revision（省略時は main）
        #[arg(long)]
        revision: Option<String>,
        /// JSON 形式で出力する
        #[arg(long)]
        json: bool,
    },
    /// モデルを bokka.kdl から unpin する
    Unpin {
        /// Hugging Face の repo_id
        repo_id: String,
        /// JSON 形式で出力する
        #[arg(long)]
        json: bool,
    },
    /// bokka.kdl に pin された全モデルを山小屋 (~/.cache/vpcode/models/) へ荷揚げ同期する
    Sync {
        /// 取得計画のみ表示し、ディスクへの書き込みを行わない
        #[arg(long)]
        dry_run: bool,
        /// JSON 形式で出力する
        #[arg(long)]
        json: bool,
    },
    /// 単一モデルを山小屋 (~/.cache/vpcode/models/) へ荷揚げする
    Pull {
        /// Hugging Face の repo_id（例: pfnet/plamo-embedding-1b）
        repo_id: String,
        /// 取得する revision（省略時は main）
        #[arg(long)]
        revision: Option<String>,
        /// 取得計画のみ表示し、ディスクへの書き込みを行わない
        #[arg(long)]
        dry_run: bool,
        /// JSON 形式で出力する
        #[arg(long)]
        json: bool,
    },
    /// 山小屋にあるモデル一覧を表示する（非管理ディレクトリも壊さず表示）
    #[command(alias = "list")]
    Ls {
        /// JSON 形式で出力する
        #[arg(long)]
        json: bool,
    },
    /// 常駐ローカル推論（bokka-resident）・役割・モデルの状態と、次の一手を表示する
    Status {
        /// JSON 形式で出力する
        #[arg(long)]
        json: bool,
    },
    /// 常駐ローカル推論の supervisor を手元で回す（daemon が動いていない時の代役。Ctrl-C で停止）
    Serve,
    /// 標準 ACP（Agent Client Protocol v1）stdio サーバーとして起動する（stdout は JSON-RPC 専用）
    Acp {
        /// 起動時に適用するプロファイル ID（既定: default、bokka-profiles.kdl で上書き・追加可）
        #[arg(long)]
        profile: Option<String>,
    },
    /// 歩荷くんに任せる役割を表示・切り替える（session-naming / topic-shift）
    Role {
        /// 役割の id（session-naming / topic-shift）。省略時は一覧
        id: Option<String>,
        /// on = 任せる / off = 解除
        #[arg(value_enum)]
        switch: Option<RoleSwitch>,
        /// 命名の頭脳（session-naming のみ）。haiku / hydrogen は会話の断片を外部へ送る（hydrogen は agy の履歴にも残る）
        #[arg(long, value_enum)]
        brain: Option<BrainArg>,
        /// JSON 形式で出力する
        #[arg(long)]
        json: bool,
    },
    /// 山小屋からモデルディレクトリを削除する（非管理ディレクトリは --force が必要）
    Rm {
        /// 削除対象の repo_id（<org>/<model>）または --force 時の直下ディレクトリ名
        repo_id: String,
        /// .bokka.json が無い非管理ディレクトリも削除を許可する
        #[arg(long)]
        force: bool,
        /// JSON 形式で出力する
        #[arg(long)]
        json: bool,
    },
}

/// 役割の ON / OFF の指定。
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoleSwitch {
    On,
    Off,
}

/// 命名の頭脳の指定。
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrainArg {
    Local,
    Haiku,
    Hydrogen,
}

impl From<BrainArg> for vp_bokka::SessionNamingBrain {
    fn from(arg: BrainArg) -> Self {
        match arg {
            BrainArg::Local => Self::Local,
            BrainArg::Haiku => Self::Haiku,
            BrainArg::Hydrogen => Self::Hydrogen,
        }
    }
}

pub async fn run(cmd: BokkaCommands) -> Result<()> {
    let operation = match &cmd {
        BokkaCommands::Init { .. } => "init",
        BokkaCommands::Check { .. } => "check",
        BokkaCommands::Pin { .. } => "pin",
        BokkaCommands::Unpin { .. } => "unpin",
        BokkaCommands::Sync { .. } => "sync",
        BokkaCommands::Pull { .. } => "pull",
        BokkaCommands::Ls { .. } => "ls",
        BokkaCommands::Rm { .. } => "rm",
        BokkaCommands::Status { .. } => "status",
        BokkaCommands::Serve => "serve",
        BokkaCommands::Acp { .. } => "acp",
        BokkaCommands::Role { .. } => "role",
    };
    if let Err(e) = crate::observation::record_bokka(operation, "started") {
        tracing::warn!("bokka observation の記録に失敗: {e}");
    }
    let result = match cmd {
        BokkaCommands::Acp { profile } => crate::bokka_acp::run_stdio(profile).await,
        other => match Bokka::from_env() {
            Ok(bokka) => run_with(&bokka, other).await,
            Err(error) => Err(error.into()),
        },
    };
    let outcome = if result.is_ok() {
        "succeeded"
    } else {
        "failed"
    };
    if let Err(e) = crate::observation::record_bokka(operation, outcome) {
        tracing::warn!("bokka observation の記録に失敗: {e}");
    }
    result
}

pub async fn run_with(bokka: &Bokka, cmd: BokkaCommands) -> Result<()> {
    match cmd {
        BokkaCommands::Status { json } => {
            let report = status_report(bokka).await;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", format_status(&report));
            }
        }
        BokkaCommands::Serve => serve(bokka).await?,
        BokkaCommands::Acp { profile } => crate::bokka_acp::run_stdio(profile).await?,
        BokkaCommands::Role {
            id,
            switch,
            brain,
            json,
        } => {
            let path = &bokka.env().config_path;
            // 頭脳は命名の設定。取り違えは何も書く前に止める。
            if brain.is_some()
                && id.as_deref().and_then(vp_bokka::BokkaRole::parse)
                    != Some(vp_bokka::BokkaRole::SessionNaming)
            {
                anyhow::bail!("--brain は session-naming にだけ指定できます");
            }
            let mut states = match (id.as_deref(), switch) {
                (None, _) => vp_bokka::load_role_states(path),
                (Some(raw), sw) => {
                    let role = vp_bokka::BokkaRole::parse(raw).ok_or_else(|| {
                        anyhow::anyhow!("役割 '{raw}' は不明です（session-naming / topic-shift）")
                    })?;
                    match sw {
                        Some(sw) => vp_bokka::set_role_enabled(path, role, sw == RoleSwitch::On)?,
                        None => vp_bokka::load_role_states(path),
                    }
                }
            };
            if let Some(brain) = brain {
                states = vp_bokka::set_session_naming_brain(path, brain.into())?;
            }
            let views = vp_bokka::overview::role_views(states);
            if json {
                println!("{}", serde_json::to_string_pretty(&views)?);
            } else {
                for v in &views {
                    println!("{}", format_role_line(v));
                }
            }
        }
        BokkaCommands::Init { force, json } => {
            let res = bokka.init(force)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                print_init(&res);
            }
        }
        BokkaCommands::Check { all, json } => {
            let report = bokka.check(all).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_check(&report);
            }
        }
        BokkaCommands::Pin {
            repo_id,
            revision,
            json,
        } => {
            let res = bokka.pin(&repo_id, revision.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                print_pin(&res);
            }
        }
        BokkaCommands::Unpin { repo_id, json } => {
            let res = bokka.unpin(&repo_id)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                print_unpin(&res);
            }
        }
        BokkaCommands::Sync { dry_run, json } => {
            let report = bokka
                .sync_with_progress(dry_run, |ev| {
                    if !json {
                        print_progress(ev);
                    }
                })
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_sync(&report);
            }
        }
        BokkaCommands::Pull {
            repo_id,
            revision,
            dry_run,
            json,
        } => {
            let report = bokka
                .pull_with_progress(&repo_id, revision.as_deref(), dry_run, |ev| {
                    if !json {
                        print_progress(ev);
                    }
                })
                .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_pull(&report);
            }
        }
        BokkaCommands::Ls { json } => {
            let entries = bokka.ls()?;
            if json {
                let payload = serde_json::json!({
                    "models_dir": bokka.env().models_dir,
                    "models": entries,
                });
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                print_ls(&bokka.env().models_dir, &entries);
            }
        }
        BokkaCommands::Rm {
            repo_id,
            force,
            json,
        } => {
            let res = bokka.rm(&repo_id, force)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                print_rm(&res);
            }
        }
    }
    Ok(())
}

fn short_sha(sha: Option<&str>) -> String {
    match sha {
        Some(s) if s.len() > 8 => s[..8].to_string(),
        Some(s) => s.to_string(),
        None => "-".to_string(),
    }
}

fn print_init(res: &InitResult) {
    if res.already_exists {
        println!(
            "既存の bokka.kdl があります: {}（上書きするには --force を指定してください）",
            res.path.display()
        );
    } else if res.overwritten {
        println!(
            "bokka.kdl を既定内容で上書きしました: {}",
            res.path.display()
        );
    } else {
        println!("bokka.kdl を生成しました: {}", res.path.display());
    }
    for pin in &res.pins {
        match &pin.revision {
            Some(rev) => println!("  pin {} (revision={rev})", pin.repo_id),
            None => println!("  pin {}", pin.repo_id),
        }
    }
}

fn print_pin(res: &PinResult) {
    if res.updated {
        println!(
            "↻ {} (revision={}) を更新しました [{} / 計 {} 件]",
            res.repo_id,
            res.revision,
            res.path.display(),
            res.total_pins
        );
    } else {
        println!(
            "+ {} (revision={}) を pin しました [{} / 計 {} 件]",
            res.repo_id,
            res.revision,
            res.path.display(),
            res.total_pins
        );
    }
}

fn print_unpin(res: &UnpinResult) {
    if res.removed {
        println!(
            "- {} を解除しました [{} / 残り {} 件]",
            res.repo_id,
            res.path.display(),
            res.total_pins
        );
    } else {
        println!(
            "(未登録のため変更なし: {} / {})",
            res.repo_id,
            res.path.display()
        );
    }
}

fn print_check(report: &CheckReport) {
    if report.entries.is_empty() {
        println!(
            "(pin 済みモデルがありません — `vp bokka init` または `vp bokka check --all` を実行してください)"
        );
        return;
    }
    println!(
        "{:<18} {:<5} {:<36} {:<10} {:<10} {:<10} {:>10}",
        "STATUS", "PIN", "REPO", "REV", "LOCAL", "REMOTE", "SIZE"
    );
    for e in &report.entries {
        let mark = match e.status {
            CheckStatus::UpToDate => "✓ up_to_date",
            CheckStatus::UpdateAvailable => "↑ update_available",
            CheckStatus::NotInstalled => "○ not_installed",
            CheckStatus::GatedLocked => "🔒 gated_locked",
            CheckStatus::Error => "✗ error",
        };
        let pin_str = if e.pinned { "yes" } else { "-" };
        let size_str = e
            .remote_total_bytes
            .map(format_bytes)
            .unwrap_or_else(|| "-".to_string());
        println!(
            "{:<18} {:<5} {:<36} {:<10} {:<10} {:<10} {:>10}",
            mark,
            pin_str,
            e.repo_id,
            e.revision,
            short_sha(e.local_sha.as_deref()),
            short_sha(e.remote_sha.as_deref()),
            size_str
        );
        if let Some(ref msg) = e.message {
            for line in msg.lines() {
                println!("    {line}");
            }
        }
    }
}

fn print_progress(ev: PullProgress<'_>) {
    match ev {
        PullProgress::ModelStarted {
            repo_id,
            revision,
            commit_sha,
            file_count,
            total_bytes,
        } => {
            eprintln!(
                "[bokka] {repo_id}@{revision} ({}) — {file_count} files ({})",
                short_sha(Some(commit_sha)),
                format_bytes(total_bytes)
            );
        }
        PullProgress::FileSkipped { path, size, .. } => {
            eprintln!("  = skip {path} ({})", format_bytes(size));
        }
        PullProgress::FileDownloading { path, size, .. } => {
            let sz = size.map(format_bytes).unwrap_or_else(|| "?".to_string());
            eprintln!("  ↓ fetch {path} ({sz})");
        }
        PullProgress::FileDone { file, .. } => {
            let note = if file.resumed_from > 0 {
                format!(" [resumed from {}]", format_bytes(file.resumed_from))
            } else if file.fallback_from_range {
                " [200 full rewrite]".to_string()
            } else {
                String::new()
            };
            eprintln!("  ✓ done {} ({}){note}", file.path, format_bytes(file.size));
        }
    }
}

fn print_pull(rep: &PullReport) {
    let tag = if rep.dry_run { " [dry-run]" } else { "" };
    let skipped = rep.files.iter().filter(|f| f.skipped).count();
    let fetched = rep.files.len().saturating_sub(skipped);
    println!(
        "{}@{} ({}){} — {} files (fetch={}, skip={}), total={}, transferred={}",
        rep.repo_id,
        rep.revision,
        short_sha(Some(&rep.commit_sha)),
        tag,
        rep.files.len(),
        fetched,
        skipped,
        format_bytes(rep.total_bytes),
        format_bytes(rep.bytes_transferred),
    );
    println!("  dir: {}", rep.model_dir.display());
}

fn print_sync(rep: &SyncReport) {
    if rep.models.is_empty() {
        println!(
            "(pin 済みモデルがありません — `vp bokka init` または `vp bokka pin <org>/<model>` を実行してください)"
        );
        return;
    }
    for m in &rep.models {
        print_pull(m);
    }
}

fn print_ls(models_dir: &std::path::Path, entries: &[LocalModelEntry]) {
    if entries.is_empty() {
        println!("(山小屋にモデルがありません: {})", models_dir.display());
        return;
    }
    println!(
        "{:<10} {:<36} {:<10} {:>6} {:>10}  DIR",
        "MANAGED", "REPO / DIR", "SHA", "FILES", "SIZE"
    );
    for e in entries {
        let managed = if e.managed { "managed" } else { "unmanaged" };
        let label = e.repo_id.as_deref().unwrap_or(&e.dir_name);
        println!(
            "{:<10} {:<36} {:<10} {:>6} {:>10}  {}",
            managed,
            label,
            short_sha(e.commit_sha.as_deref()),
            e.file_count,
            format_bytes(e.total_bytes),
            e.dir_name
        );
        if let Some(ref corrupt) = e.corrupt_manifest {
            println!("    ⚠ .bokka.json 破損: {corrupt}");
        }
    }
}

fn print_rm(res: &RmResult) {
    let tag = if res.forced {
        " [forced unmanaged]"
    } else {
        ""
    };
    println!("削除しました{tag}: {} ({})", res.target, res.path.display());
}

#[cfg(test)]
mod tests {
    use super::*;
    use vp_bokka::BokkaEnv;

    #[tokio::test]
    async fn cli_dispatch_init_pin_unpin_ls_rm_json() {
        let tmp = tempfile::tempdir().unwrap();
        let env = BokkaEnv::new(
            tmp.path().join("bokka.kdl"),
            tmp.path().join("models"),
            "http://127.0.0.1:1",
            None,
        );
        let bokka = Bokka::new(env).unwrap();

        run_with(
            &bokka,
            BokkaCommands::Init {
                force: false,
                json: true,
            },
        )
        .await
        .unwrap();
        assert!(tmp.path().join("bokka.kdl").is_file());

        run_with(
            &bokka,
            BokkaCommands::Pin {
                repo_id: "org/test-model".into(),
                revision: Some("v1".into()),
                json: true,
            },
        )
        .await
        .unwrap();

        run_with(
            &bokka,
            BokkaCommands::Unpin {
                repo_id: "org/test-model".into(),
                json: true,
            },
        )
        .await
        .unwrap();

        run_with(&bokka, BokkaCommands::Ls { json: true })
            .await
            .unwrap();

        // 非管理モデル配置 → force なし rm は Err、force あり rm は Ok
        let unmanaged = tmp.path().join("models").join("Qwen3-0.6B");
        std::fs::create_dir_all(&unmanaged).unwrap();
        assert!(
            run_with(
                &bokka,
                BokkaCommands::Rm {
                    repo_id: "Qwen3-0.6B".into(),
                    force: false,
                    json: true,
                },
            )
            .await
            .is_err()
        );
        run_with(
            &bokka,
            BokkaCommands::Rm {
                repo_id: "Qwen3-0.6B".into(),
                force: true,
                json: true,
            },
        )
        .await
        .unwrap();
        assert!(!unmanaged.exists());
    }
}

// ── status / serve ───────────────────────────────────────────────────────────────────────────

/// `vp bokka status` の全体（JSON 出力の形）。
#[derive(Debug, serde::Serialize)]
pub struct StatusReport {
    #[serde(flatten)]
    pub overview: vp_bokka::overview::BokkaOverview,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probe: Option<vp_bokka::resident::ProbeResult>,
    /// supervisor が生きているか（状態ファイルの supervisor_pid）。
    pub supervisor_alive: Option<bool>,
    pub diagnosis: Vec<String>,
}

async fn status_report(bokka: &Bokka) -> StatusReport {
    use vp_bokka::resident;
    let state_dir = crate::config::vp_state_dir();
    let overview =
        vp_bokka::overview::load_overview(bokka.env(), &state_dir, dirs::home_dir().as_deref());
    let supervisor_alive = overview
        .resident
        .as_ref()
        .and_then(|s| s.supervisor_pid)
        .and_then(resident::pid_alive);
    let settings = resident::ResidentSettings::from_env();
    let target = resident::resolve_infer_base_url(
        settings.override_url.as_deref(),
        None,
        overview.resident.as_ref(),
    );
    let probe = resident::probe_models(&target, std::time::Duration::from_millis(1500)).await;
    let diagnosis = resident::diagnose(
        overview.resident.as_ref(),
        overview.role_states(),
        Some(&probe),
        overview.pins_synced,
    );
    let mut diagnosis = diagnosis;
    if let Some(err) = overview.config_error.as_deref() {
        diagnosis.insert(
            0,
            format!("bokka.kdl を読めません（役割は既定 ON で動きます）: {err}"),
        );
    }
    StatusReport {
        overview,
        probe: Some(probe),
        supervisor_alive,
        diagnosis,
    }
}

fn format_role_line(v: &vp_bokka::overview::RoleView) -> String {
    let mark = if v.effective { "●" } else { "○" };
    let state = match (v.enabled, v.effective) {
        (true, true) => "任せる",
        (true, false) => "任せる（命名が解除のため休止）",
        _ => "解除",
    };
    let brain = v.brain.map_or_else(String::new, |b| {
        let sends = if b.is_cloud() {
            "外部送信あり: 会話断片を送信"
        } else {
            "完全ローカル"
        };
        format!("  頭脳: {}（{sends}）", b.label())
    });
    format!("  {mark} {}  {state}  ({}){brain}", v.label, v.id)
}

/// 人向けの表示（calculation）。
pub fn format_status(r: &StatusReport) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "歩荷くん（bokka-resident）");
    match r.overview.resident.as_ref() {
        Some(st) => {
            let pid = st.pid.map(|p| format!(", pid {p}")).unwrap_or_default();
            let _ = writeln!(
                out,
                "  常駐    : {}（{}{pid}）— {}",
                st.state.label(),
                st.backend,
                st.message
            );
            let ttl = if st.idle_ttl_secs == 0 {
                "常時ウォーム".to_string()
            } else {
                format!("アイドル {} 秒で降ろす", st.idle_ttl_secs)
            };
            let _ = writeln!(out, "  保持    : {ttl}");
        }
        None => {
            let _ = writeln!(
                out,
                "  常駐    : 未記録（supervisor が一度も動いていません）"
            );
        }
    }
    if let Some(p) = r.probe.as_ref() {
        let lat = p
            .latency_ms
            .map(|l| format!("{l}ms"))
            .unwrap_or_else(|| "—".to_string());
        let ok = if p.ok { "応答あり" } else { "応答なし" };
        let _ = writeln!(out, "  推論先  : {} · {ok} · {lat}", p.endpoint);
        let chat = vp_bokka::resident::select_chat_model(&p.models).unwrap_or_else(|| "—".into());
        let emb = vp_bokka::resident::select_embed_model(&p.models).unwrap_or_else(|| "—".into());
        let _ = writeln!(out, "  Chat    : {chat}");
        let _ = writeln!(out, "  Embed   : {emb}");
    }
    let _ = writeln!(out, "役割");
    for v in &r.overview.roles {
        let _ = writeln!(out, "{}", format_role_line(v));
    }
    let _ = writeln!(out, "モデル");
    if r.overview.models.is_empty() {
        let _ = writeln!(out, "  （なし）");
    }
    for m in &r.overview.models {
        let size = if m.bytes > 0 {
            format_bytes(m.bytes)
        } else {
            "—".to_string()
        };
        let _ = writeln!(
            out,
            "  [{}] {}  {size}  ({})",
            m.pill.label(),
            m.name,
            m.source
        );
    }
    let states = r.overview.role_states();
    let cloud = Some(states.session_naming_brain)
        .filter(|b| b.is_cloud() && states.is_effective(vp_bokka::BokkaRole::SessionNaming));
    if let Some(brain) = cloud {
        let cli = brain
            .frontier_target()
            .map_or("", |(engine, _)| engine.id());
        let _ = writeln!(
            out,
            "命名の頭脳: {}（クラウド・外部送信あり）。`{cli}` CLI のログインが必要です",
            brain.label()
        );
    }
    if r.diagnosis.is_empty() {
        if cloud.is_none() {
            let _ = writeln!(out, "準備完了: セッションの命名はローカル推論で動きます");
        }
    } else {
        let heading = if cloud.is_some() {
            "次の一手（ローカル推論: 話題の検知で使用）"
        } else {
            "次の一手"
        };
        let _ = writeln!(out, "{heading}");
        for d in &r.diagnosis {
            let _ = writeln!(out, "  - {d}");
        }
    }
    out
}

async fn serve(bokka: &Bokka) -> Result<()> {
    use vp_bokka::resident::{self, supervisor};
    let state_dir = crate::config::vp_state_dir();
    let Some(lock) = supervisor::try_acquire_lock(&state_dir)? else {
        let pid_note = resident::read_status(&state_dir)
            .and_then(|s| s.supervisor_pid)
            .map(|p| format!("pid {p}、"))
            .unwrap_or_default();
        anyhow::bail!(
            "別の supervisor（{pid_note}daemon または別 serve の可能性）が常駐を管理しています。二重に回さないため終了します（vp bokka status で確認）"
        );
    };
    let mut cfg = supervisor::SupervisorConfig::from_env(state_dir);
    cfg.config_path = bokka.env().config_path.clone();
    cfg.models_dir = Some(bokka.env().models_dir.clone());
    let (tx, rx) = tokio::sync::watch::channel(false);
    println!("歩荷くんの常駐を開始します（Ctrl-C で停止）。状態: vp bokka status");
    let task = tokio::spawn(supervisor::run_with_lock(cfg, Some(lock), rx));
    tokio::signal::ctrl_c().await?;
    let _ = tx.send(true);
    let _ = task.await;
    println!("常駐を停止しました");
    Ok(())
}

#[cfg(test)]
mod status_tests {
    use super::*;

    #[test]
    fn format_status_shows_roles_models_and_next_steps() {
        let tmp = tempfile::tempdir().unwrap();
        let env = vp_bokka::BokkaEnv::new(
            tmp.path().join("bokka.kdl"),
            tmp.path().join("models"),
            "http://127.0.0.1:1",
            None,
        );
        let overview = vp_bokka::overview::load_overview(&env, tmp.path(), None);
        let report = StatusReport {
            overview,
            probe: Some(vp_bokka::resident::ProbeResult {
                endpoint: "http://127.0.0.1:1234".into(),
                ok: true,
                latency_ms: Some(7),
                models: vec!["way-sft-plamo-3-8b-chat".into()],
                error: None,
            }),
            supervisor_alive: None,
            diagnosis: vec!["vp bokka sync".into()],
        };
        let text = format_status(&report);
        assert!(text.contains("● セッションの命名  任せる"), "{text}");
        assert!(text.contains("● 話題の変化を検知  任せる"), "{text}");
        assert!(text.contains("Chat    : way-sft-plamo-3-8b-chat"), "{text}");
        assert!(text.contains("7ms"));
        assert!(text.contains("次の一手"));
        assert!(text.contains("未記録"));
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["roles"][0]["id"], "session-naming");
        assert_eq!(json["probe"]["latency_ms"], 7);
    }

    #[test]
    fn role_line_marks_dependent_role_as_paused() {
        let views = vp_bokka::overview::role_views(vp_bokka::RoleStates {
            session_naming: false,
            topic_shift: true,
            ..Default::default()
        });
        assert!(format_role_line(&views[0]).contains("○ セッションの命名  解除"));
        assert!(format_role_line(&views[1]).contains("休止"));
    }

    #[tokio::test]
    async fn role_brain_is_set_only_on_session_naming() {
        let tmp = tempfile::tempdir().unwrap();
        let env = vp_bokka::BokkaEnv::new(
            tmp.path().join("bokka.kdl"),
            tmp.path().join("models"),
            "http://127.0.0.1:1",
            None,
        );
        let path = env.config_path.clone();
        let bokka = Bokka::new(env).unwrap();
        let cmd = |id: Option<&str>, switch, brain| BokkaCommands::Role {
            id: id.map(str::to_string),
            switch,
            brain,
            json: false,
        };
        let brain = || vp_bokka::load_role_states(&path).session_naming_brain;

        run_with(
            &bokka,
            cmd(Some("session-naming"), None, Some(BrainArg::Hydrogen)),
        )
        .await
        .unwrap();
        assert_eq!(brain(), vp_bokka::SessionNamingBrain::Hydrogen);
        assert!(vp_bokka::load_role_states(&path).session_naming);

        for id in [Some("topic-shift"), None] {
            let err = run_with(
                &bokka,
                cmd(id, Some(RoleSwitch::Off), Some(BrainArg::Haiku)),
            )
            .await
            .unwrap_err();
            assert!(err.to_string().contains("session-naming"), "{err}");
        }
        assert!(
            vp_bokka::load_role_states(&path).topic_shift,
            "何も書かない"
        );

        run_with(
            &bokka,
            cmd(
                Some("session-naming"),
                Some(RoleSwitch::Off),
                Some(BrainArg::Local),
            ),
        )
        .await
        .unwrap();
        assert_eq!(brain(), vp_bokka::SessionNamingBrain::Local);
        assert!(!vp_bokka::load_role_states(&path).session_naming);
    }

    #[test]
    fn role_line_says_whether_conversation_leaves_the_machine() {
        let line = |brain| {
            format_role_line(
                &vp_bokka::overview::role_views(vp_bokka::RoleStates {
                    session_naming_brain: brain,
                    ..Default::default()
                })[0],
            )
        };
        assert!(line(vp_bokka::SessionNamingBrain::Local).contains("頭脳: Local（完全ローカル）"));
        assert!(
            line(vp_bokka::SessionNamingBrain::Haiku)
                .contains("頭脳: Haiku（外部送信あり: 会話断片を送信）")
        );
    }

    #[test]
    fn status_ready_line_does_not_claim_local_for_a_cloud_brain() {
        let tmp = tempfile::tempdir().unwrap();
        let env = vp_bokka::BokkaEnv::new(
            tmp.path().join("bokka.kdl"),
            tmp.path().join("models"),
            "http://127.0.0.1:1",
            None,
        );
        vp_bokka::set_session_naming_brain(&env.config_path, vp_bokka::SessionNamingBrain::Haiku)
            .unwrap();
        let mut report = StatusReport {
            overview: vp_bokka::overview::load_overview(&env, tmp.path(), None),
            probe: None,
            supervisor_alive: None,
            diagnosis: Vec::new(),
        };
        let text = format_status(&report);
        assert!(!text.contains("ローカル推論で動きます"), "{text}");
        assert!(text.contains("Haiku（クラウド・外部送信あり）"), "{text}");
        report.diagnosis = vec!["推論先が応答しません".into()];
        let text = format_status(&report);
        assert!(text.contains("Haiku（クラウド・外部送信あり）"), "{text}");
        assert!(
            text.contains("次の一手（ローカル推論: 話題の検知で使用）"),
            "{text}"
        );
    }
}
