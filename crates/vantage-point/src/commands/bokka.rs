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
    };
    if let Err(e) = crate::observation::record_bokka(operation, "started") {
        tracing::warn!("bokka observation の記録に失敗: {e}");
    }
    let result = match Bokka::from_env() {
        Ok(bokka) => run_with(&bokka, cmd).await,
        Err(error) => Err(error.into()),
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
