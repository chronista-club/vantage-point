use anyhow::{Result, anyhow};
use clap::Subcommand;

#[derive(Subcommand)]
pub enum ObservationCommands {
    /// 同じ OS ユーザーに残る session の記録能力を列挙
    List {
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// 対象の保存記録から現在地と固定 snapshot を読む
    Inspect {
        /// opaque target ID、または `<agent>@<3文字>` / `ses_...`（`--lane` / `--session` 指定時は省略可）
        target: Option<String>,
        /// lane address（`<repo>/lane/<name>`）または `<agent>@<3文字>` / `ses_...`
        #[arg(long)]
        lane: Option<String>,
        /// session key（数値）または `<agent>@<3文字>` / `ses_...`
        #[arg(long)]
        session: Option<String>,
    },
    /// 固定 snapshot から古い範囲へ読む
    Read {
        snapshot: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
}

pub fn execute(command: ObservationCommands) -> Result<()> {
    let value = match command {
        ObservationCommands::List { cursor, limit } => serde_json::to_value(
            crate::observation::list_page(cursor.as_deref(), limit).map_err(|e| anyhow!(e))?,
        )?,
        ObservationCommands::Inspect {
            target,
            lane,
            session,
        } => serde_json::to_value(
            crate::observation::inspect_query(
                target.as_deref(),
                lane.as_deref(),
                session.as_deref(),
            )
            .map_err(|e| anyhow!(e))?,
        )?,
        ObservationCommands::Read { snapshot, limit } => serde_json::to_value(
            crate::observation::read(&snapshot, limit).map_err(|e| anyhow!(e))?,
        )?,
    };
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}
