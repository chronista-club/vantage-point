use anyhow::Result;

use crate::repos_file::ReposFile;

pub fn execute() -> Result<()> {
    let outcome = match crate::daemon_client::notify_daemon_sync() {
        Some(o) => o,
        None => ReposFile::sync()?,
    };
    if outcome.removed.is_empty() {
        println!("✅ repos.kdl は最新です (ghost repo なし)");
    } else {
        println!("🧹 ghost repo を {} 件除去しました:", outcome.removed.len());
        for name in &outcome.removed {
            println!("   - {name}");
        }
    }
    Ok(())
}
