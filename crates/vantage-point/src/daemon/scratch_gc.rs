//! 揮発物の置き場（`<state>/scratch/`）を daemon が定期的に掃除する。
//!
//! 起動直後に 1 回、その後は一定間隔で回す。判定（TTL・symlink 非追従・退避単位）は
//! `vp_paths::scratch::gc_scratch` が持ち、ここは「いつ回すか」だけを持つ。

use std::time::{Duration, SystemTime};

const INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

pub fn ttl() -> Duration {
    Duration::from_secs(vp_paths::scratch::DEFAULT_SCRATCH_TTL_DAYS * 86_400)
}

pub async fn run_loop() {
    let mut tick = tokio::time::interval(INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        run_once().await;
    }
}

async fn run_once() {
    let root = vp_paths::vp_scratch_dir();
    let joined = tokio::task::spawn_blocking(move || {
        vp_paths::scratch::gc_scratch(&root, ttl(), SystemTime::now(), true)
    })
    .await;
    match joined {
        Ok(r) if r.files > 0 || r.dirs > 0 || !r.errors.is_empty() => {
            tracing::info!(
                "scratch GC: files={} dirs={} bytes={} errors={}",
                r.files,
                r.dirs,
                r.bytes,
                r.errors.len()
            );
            for e in r.errors.iter().take(5) {
                tracing::warn!("scratch GC: 消せなかった: {e}");
            }
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("scratch GC: task join 失敗: {e}"),
    }
}
