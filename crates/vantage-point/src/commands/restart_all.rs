//! 再起動後は enabled な repo が復元される。手動 stop だけでは停止を永続できない。

use anyhow::Result;

pub fn execute() -> Result<()> {
    super::daemon::restart(false)?;
    println!();
    println!("repo は autostart で順次立ち上がります（`vp ps` で確認）");
    Ok(())
}
