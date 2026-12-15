//! run が止まった時（終状態、または周の上限での一時停止 Reborn）の wire 通知（`--notify`）。
//!
//! 送るのは `vp chain notify --run-id <id>`（vantage-point の CLI。daemon へ wire を送る口を持つ）で、
//! vp-chains はそれを切り離して起こすだけ（GUI・worker・CLI・MCP のどこで止まっても同じ経路）。
//! best-effort — 起こせなくても run の状態遷移は止めない。二重送信を防ぐ判定は
//! [`crate::run::ChainStore::transition`] が lock の中で行う。

use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use crate::run::{ChainRun, ChainStore, STATE_DIR_ENV};

/// lead 扱いの lane 名（宛先に `/<lane>` を付けない）。
const LEAD_LANE_NAMES: &[&str] = &["lead", "root", "main", "conductor"];

/// 通知の送り方。
#[derive(Debug, Clone, Default)]
pub enum Notifier {
    /// 送らない（[`ChainStore::at`] の既定。テストや読むだけの用途）。
    #[default]
    Disabled,
    /// `vp chain notify --run-id <id>` を切り離して起こす。
    Spawn,
    /// 送る代わりに run id を記録する（テスト用）。
    Record(Arc<Mutex<Vec<String>>>),
}

impl Notifier {
    pub(crate) fn fire(&self, store: &ChainStore, run: &ChainRun) {
        match self {
            Self::Disabled => {}
            Self::Record(log) => {
                if let Ok(mut v) = log.lock() {
                    v.push(run.run_id.clone());
                }
            }
            Self::Spawn => spawn_notify(store, &run.run_id),
        }
    }
}

/// `VP_REPO` / `VP_LANE` から呼び出し元の lane の宛先を作る（calculation）。
#[must_use]
pub fn derive_notify_addr(repo: Option<&str>, lane: Option<&str>) -> Option<String> {
    let repo = repo.map(str::trim).filter(|s| !s.is_empty())?;
    match lane.map(str::trim).filter(|s| !s.is_empty()) {
        Some(l) if !LEAD_LANE_NAMES.contains(&l) => Some(format!("agent@{repo}/{l}")),
        _ => Some(format!("agent@{repo}")),
    }
}

/// 環境変数（`VP_REPO` / `VP_LANE`）から宛先を作る。
#[must_use]
pub fn notify_addr_from_env() -> Option<String> {
    derive_notify_addr(
        std::env::var("VP_REPO").ok().as_deref(),
        std::env::var("VP_LANE").ok().as_deref(),
    )
}

/// 宛先として受け付けるか（`agent@<repo>[/<lane>]` の形、制御文字なし）。
#[must_use]
pub fn valid_notify_addr(addr: &str) -> bool {
    addr.len() <= 200
        && addr.contains('@')
        && !addr.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// wire の body（calculation）。受け手の Agent がポーリングせずに起きて、次の一手を決められる中身にする。
#[must_use]
pub fn notify_body(run: &ChainRun, log_path: Option<&std::path::Path>) -> serde_json::Value {
    let state = serde_json::to_value(&run.state).unwrap_or(serde_json::Value::Null);
    let detail = match &run.state {
        crate::run::ChainRunState::Failed { error, .. } => format!(" — {error}"),
        crate::run::ChainRunState::Reborn { round, ceiling, .. } => format!(
            " — round {round}/{ceiling} で一時停止（`vp chain resume {}` で続ける）",
            run.run_id
        ),
        _ => String::new(),
    };
    let message = format!(
        "chain {} ({}) は {}{}",
        run.label,
        run.run_id,
        run.state.label(),
        detail
    );
    serde_json::json!({
        "category": "command",
        "kind": "event",
        "source": "vp-chain",
        "run_id": run.run_id,
        "chain_id": run.chain_id,
        "label": run.label,
        "state": state,
        "progress": run.progress_label(),
        "log_path": log_path,
        "message": message,
        "text": message,
    })
}

fn spawn_notify(store: &ChainStore, run_id: &str) {
    let Some(vp) = crate::worker::resolve_vp_binary() else {
        return;
    };
    let mut cmd = Command::new(vp);
    cmd.args(["chain", "notify", "--run-id", run_id])
        .env(STATE_DIR_ENV, store.root())
        .env("PATH", vp_paths::spawn_env::augmented_spawn_path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::worker::detach(&mut cmd);
    if let Ok(mut child) = cmd.spawn() {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_is_derived_from_repo_and_lane() {
        assert_eq!(
            derive_notify_addr(Some("vantage-point"), Some("chains")).as_deref(),
            Some("agent@vantage-point/chains")
        );
        for lead in ["lead", "root", "main", "conductor", "", " "] {
            assert_eq!(
                derive_notify_addr(Some("vp"), Some(lead)).as_deref(),
                Some("agent@vp"),
                "{lead:?}"
            );
        }
        assert_eq!(
            derive_notify_addr(Some("vp"), None).as_deref(),
            Some("agent@vp")
        );
        assert_eq!(derive_notify_addr(None, Some("x")), None);
        assert!(valid_notify_addr("agent@vp/x"));
        assert!(!valid_notify_addr("agent vp"));
        assert!(!valid_notify_addr("nobody"));
    }

    #[test]
    fn body_carries_state_progress_and_message() {
        let spec = crate::spec::ChainSpec {
            id: "check".into(),
            label: "Check".into(),
            description: None,
            slot: "s".into(),
            detached: false,
            phases: vec![],
            links: vec![],
        };
        let mut run = crate::run::new_run("r1".into(), std::path::Path::new("/r"), &spec, 0);
        run.finish(
            crate::run::ChainRunState::Failed {
                phase_index: Some(0),
                round: None,
                exit_code: Some(2),
                error: "exit code 2".into(),
            },
            10,
        );
        let b = notify_body(&run, Some(std::path::Path::new("/l.log")));
        assert_eq!(b["kind"], "event");
        assert_eq!(b["source"], "vp-chain");
        assert_eq!(b["state"]["kind"], "failed");
        assert_eq!(b["log_path"], "/l.log");
        assert!(b["message"].as_str().unwrap().contains("exit code 2"));
        // 一時停止は再開の仕方を添える（受け手の Agent がそのまま resume できる）
        run.state = crate::run::ChainRunState::Reborn {
            phase_index: 0,
            round: 3,
            ceiling: 3,
            note: None,
        };
        let b = notify_body(&run, None);
        assert_eq!(b["state"]["kind"], "reborn");
        assert!(
            b["message"]
                .as_str()
                .unwrap()
                .contains("round 3/3 で一時停止（`vp chain resume r1` で続ける）")
        );
    }
}
