use serde::Serialize;
use std::path::Path;
use std::time::Duration;

const GH_FIELDS: &str = "number,title,isDraft,headRefName,url,statusCheckRollup,reviewDecision";

const GH_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LanePrs {
    pub available: bool,
    pub branch: Option<String>,
    pub prs: Vec<PrSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PrSummary {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub draft: bool,
    pub head: String,
    pub ci: &'static str,
    pub review: &'static str,
}

pub fn ci_state(rollup: &serde_json::Value) -> &'static str {
    let Some(items) = rollup.as_array() else {
        return "none";
    };
    let (mut fail, mut pending, mut pass) = (false, false, false);
    for it in items {
        let s = |k: &str| it.get(k).and_then(|v| v.as_str()).unwrap_or("");
        if let Some(state) = it.get("state").and_then(|v| v.as_str()) {
            match state {
                "FAILURE" | "ERROR" => fail = true,
                "PENDING" | "EXPECTED" => pending = true,
                "SUCCESS" => pass = true,
                _ => {}
            }
            continue;
        }
        if !s("status").is_empty() && s("status") != "COMPLETED" {
            pending = true;
            continue;
        }
        match s("conclusion") {
            "FAILURE" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED" | "STARTUP_FAILURE" => {
                fail = true
            }
            "SUCCESS" | "NEUTRAL" | "SKIPPED" => pass = true,
            _ => {}
        }
    }
    if fail {
        "fail"
    } else if pending {
        "pending"
    } else if pass {
        "pass"
    } else {
        "none"
    }
}

pub fn review_state(decision: &str) -> &'static str {
    match decision {
        "APPROVED" => "approved",
        "CHANGES_REQUESTED" => "changes_requested",
        "REVIEW_REQUIRED" => "review_required",
        _ => "none",
    }
}

pub fn parse_gh_pr_list(stdout: &str) -> Result<Vec<PrSummary>, String> {
    let v: serde_json::Value =
        serde_json::from_str(stdout).map_err(|e| format!("gh の出力を読めない: {e}"))?;
    let arr = v
        .as_array()
        .ok_or_else(|| "gh の出力が配列でない".to_string())?;
    Ok(arr
        .iter()
        .filter_map(|p| {
            let s = |k: &str| p.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
            let number = p.get("number").and_then(|v| v.as_u64())?;
            let url = s("url");
            if url.is_empty() {
                return None;
            }
            Some(PrSummary {
                number,
                title: s("title"),
                url,
                draft: p.get("isDraft").and_then(|v| v.as_bool()).unwrap_or(false),
                head: s("headRefName"),
                ci: ci_state(
                    p.get("statusCheckRollup")
                        .unwrap_or(&serde_json::Value::Null),
                ),
                review: review_state(&s("reviewDecision")),
            })
        })
        .collect())
}

pub async fn list_open_prs(cwd: &Path) -> LanePrs {
    list_open_prs_with("gh", cwd).await
}

pub async fn list_open_prs_with(program: &str, cwd: &Path) -> LanePrs {
    let branch = current_branch(cwd).await;
    let mut cmd = tokio::process::Command::new(program);
    cmd.args([
        "pr", "list", "--state", "open", "--limit", "50", "--json", GH_FIELDS,
    ])
    .current_dir(cwd)
    .env("PATH", crate::spawn_env::augmented_spawn_path())
    .env("GH_PROMPT_DISABLED", "1")
    .stdin(std::process::Stdio::null())
    .kill_on_drop(true);
    let out = match tokio::time::timeout(GH_TIMEOUT, cmd.output()).await {
        Err(_) => return failed(branch, "gh が応答しない（timeout）".into()),
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            return LanePrs {
                available: false,
                branch,
                prs: Vec::new(),
                error: None,
            };
        }
        Ok(Err(e)) => return failed(branch, format!("gh を起動できない: {e}")),
        Ok(Ok(out)) => out,
    };
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let msg = if msg.is_empty() {
            format!("gh が失敗した（{}）", out.status)
        } else {
            msg
        };
        return failed(branch, msg);
    }
    match parse_gh_pr_list(&String::from_utf8_lossy(&out.stdout)) {
        Ok(prs) => LanePrs {
            available: true,
            branch,
            prs,
            error: None,
        },
        Err(e) => failed(branch, e),
    }
}

fn failed(branch: Option<String>, error: String) -> LanePrs {
    LanePrs {
        available: true,
        branch,
        prs: Vec::new(),
        error: Some(error),
    }
}

async fn current_branch(cwd: &Path) -> Option<String> {
    let out = tokio::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let b = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!b.is_empty() && b != "HEAD").then_some(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ci_folds_fail_over_pending_over_pass() {
        let run = |status: &str, conclusion: &str| json!({"__typename":"CheckRun","status":status,"conclusion":conclusion});
        assert_eq!(ci_state(&json!([])), "none");
        assert_eq!(ci_state(&serde_json::Value::Null), "none");
        assert_eq!(ci_state(&json!([run("COMPLETED", "SUCCESS")])), "pass");
        assert_eq!(
            ci_state(&json!([
                run("COMPLETED", "SUCCESS"),
                run("IN_PROGRESS", "")
            ])),
            "pending"
        );
        assert_eq!(
            ci_state(&json!([
                run("IN_PROGRESS", ""),
                run("COMPLETED", "FAILURE")
            ])),
            "fail"
        );
        assert_eq!(
            ci_state(&json!([
                run("COMPLETED", "SKIPPED"),
                run("COMPLETED", "NEUTRAL")
            ])),
            "pass"
        );
    }

    #[test]
    fn ci_reads_status_context_too() {
        let ctx = |state: &str| json!({"__typename":"StatusContext","state":state});
        assert_eq!(ci_state(&json!([ctx("SUCCESS")])), "pass");
        assert_eq!(ci_state(&json!([ctx("PENDING")])), "pending");
        assert_eq!(ci_state(&json!([ctx("ERROR"), ctx("SUCCESS")])), "fail");
    }

    #[test]
    fn review_maps_empty_to_none() {
        assert_eq!(review_state("APPROVED"), "approved");
        assert_eq!(review_state("CHANGES_REQUESTED"), "changes_requested");
        assert_eq!(review_state("REVIEW_REQUIRED"), "review_required");
        assert_eq!(review_state(""), "none");
    }

    #[test]
    fn parse_normalizes_gh_shape() {
        let stdout = json!([
            {"number": 12, "title": "feat: x", "isDraft": true, "headRefName": "review/x",
             "url": "https://github.com/o/r/pull/12", "reviewDecision": "",
             "statusCheckRollup": [{"__typename":"CheckRun","status":"COMPLETED","conclusion":"SUCCESS"}]},
            {"number": 13, "title": "broken"}
        ])
        .to_string();
        let prs = parse_gh_pr_list(&stdout).unwrap();
        assert_eq!(
            prs,
            vec![PrSummary {
                number: 12,
                title: "feat: x".into(),
                url: "https://github.com/o/r/pull/12".into(),
                draft: true,
                head: "review/x".into(),
                ci: "pass",
                review: "none",
            }]
        );
        assert!(parse_gh_pr_list("not json").is_err());
        assert!(parse_gh_pr_list("{}").is_err());
    }

    #[tokio::test]
    async fn missing_gh_is_unavailable_not_error() {
        let dir = std::env::temp_dir();
        let r = list_open_prs_with("vp-test-no-such-gh-binary", &dir).await;
        assert!(!r.available);
        assert!(r.error.is_none());
        assert!(r.prs.is_empty());
    }
}
