//! 歩荷くん CLI / vpcode process の状態遷移。引数やエラー文は記録しない。
use std::io::Write;

pub(crate) fn record_bokka(operation: &str, outcome: &str) -> std::io::Result<()> {
    record("bokka", operation, outcome, None)
}

pub(crate) fn record_vpcode(
    operation: &str,
    outcome: &str,
    repo: &str,
    lane: &str,
) -> std::io::Result<()> {
    record("vpcode", operation, outcome, Some((repo, lane)))
}

fn record(
    component: &str,
    operation: &str,
    outcome: &str,
    subject: Option<(&str, &str)>,
) -> std::io::Result<()> {
    record_in(
        &crate::config::vp_state_dir(),
        component,
        operation,
        outcome,
        subject,
    )
}

fn record_in(
    base: &std::path::Path,
    component: &str,
    operation: &str,
    outcome: &str,
    subject: Option<(&str, &str)>,
) -> std::io::Result<()> {
    let path = base.join(format!("observation/{component}.jsonl"));
    let parent = path.parent().expect("fixed log path");
    std::fs::create_dir_all(parent)?;
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)?
    };
    #[cfg(not(unix))]
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    let mut line = serde_json::json!({
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "component": component,
        "operation": operation,
        "outcome": outcome,
    });
    if let Some((repo, lane)) = subject {
        line["repo"] = repo.into();
        line["lane"] = lane.into();
    }
    writeln!(file, "{line}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_only_structured_status_without_error_text() {
        let temp = tempfile::tempdir().unwrap();
        record_in(temp.path(), "bokka", "pull", "failed", None).unwrap();
        let path = temp.path().join("observation/bokka.jsonl");
        let raw = std::fs::read_to_string(&path).unwrap();
        let row: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(row["component"], "bokka");
        assert_eq!(row["operation"], "pull");
        assert_eq!(row["outcome"], "failed");
        assert_eq!(row.as_object().unwrap().len(), 4);
        record_in(
            temp.path(),
            "vpcode",
            "model_ready",
            "succeeded",
            Some(("repo", "lead#2")),
        )
        .unwrap();
        let vpcode: serde_json::Value = serde_json::from_str(
            std::fs::read_to_string(temp.path().join("observation/vpcode.jsonl"))
                .unwrap()
                .trim(),
        )
        .unwrap();
        assert_eq!(vpcode["repo"], "repo");
        assert_eq!(vpcode["lane"], "lead#2");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
