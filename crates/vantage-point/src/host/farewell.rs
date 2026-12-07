use serde::{Deserialize, Serialize};

// squash merge は元 commit を履歴に残さないため、ancestry だけでは検出できない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergedState {
    NotMerged,
    Ancestry,
    Squash,
}

impl MergedState {
    pub fn is_merged(self) -> bool {
        !matches!(self, MergedState::NotMerged)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneFacts {
    pub name: String,
    pub is_origin: bool,
    pub has_ground: bool,
    pub dirty_count: usize,
    pub own_commits: u32,
    // worktree 削除後は git の cwd が無くなるため、branch 名を先に捕捉しておく。
    pub branch: Option<String>,
    pub merged: MergedState,
    pub has_remote_branch: bool,
    pub is_running: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum FarewellVerdict {
    Reclaim { reason: String },
    Keep { reason: String },
    AskHuman { reason: String },
}

impl FarewellVerdict {
    pub fn label(&self) -> &'static str {
        match self {
            FarewellVerdict::Reclaim { .. } => "reclaim",
            FarewellVerdict::Keep { .. } => "keep",
            FarewellVerdict::AskHuman { .. } => "ask_human",
        }
    }

    pub fn reason(&self) -> &str {
        match self {
            FarewellVerdict::Reclaim { reason }
            | FarewellVerdict::Keep { reason }
            | FarewellVerdict::AskHuman { reason } => reason,
        }
    }
}

// 取り込み済み branch にも未コミット作業は残りうるため、dirty を merge 判定より先に見る。
pub fn judge_farewell(facts: &LaneFacts) -> FarewellVerdict {
    if facts.is_origin {
        return FarewellVerdict::Keep {
            reason: "開発起点 lane は repo lifetime に紐づく".to_string(),
        };
    }
    if !facts.has_ground {
        return FarewellVerdict::Keep {
            reason: "ground（worktree）が無いので掃除対象が無い".to_string(),
        };
    }
    if facts.is_running {
        return FarewellVerdict::Keep {
            reason: "稼働中（engine が生きている）".to_string(),
        };
    }
    if facts.dirty_count > 0 {
        return FarewellVerdict::AskHuman {
            reason: format!(
                "未コミットの変更が {} 件ある（{}）",
                facts.dirty_count,
                integration_label(facts)
            ),
        };
    }
    if facts.merged.is_merged() {
        return FarewellVerdict::Reclaim {
            reason: format!("{}で作業残なし", integration_label(facts)),
        };
    }
    if facts.own_commits == 0 {
        if facts.has_remote_branch {
            return FarewellVerdict::AskHuman {
                reason: "独自 commit は無いが remote branch が在る（push 済みの履歴がありうる）"
                    .to_string(),
            };
        }
        return FarewellVerdict::Reclaim {
            reason: "独自 commit が無く remote branch も無い（空 lane）".to_string(),
        };
    }
    FarewellVerdict::Keep {
        reason: format!("未 merge の commit が {} 件ある", facts.own_commits),
    }
}

// HEAD が既定 branch と一致するだけでは、fresh と fast-forward merge 済みを区別できない。
fn integration_label(facts: &LaneFacts) -> String {
    match facts.merged {
        MergedState::Ancestry => "merge 済み".to_string(),
        MergedState::Squash => "squash merge 済み".to_string(),
        MergedState::NotMerged if facts.own_commits == 0 => {
            "既定 branch と同位置（未着手 or fast-forward で取り込み済）".to_string()
        }
        MergedState::NotMerged => {
            format!("未 merge の commit が {} 件", facts.own_commits)
        }
    }
}

pub fn collect_facts(
    repo_root: &std::path::Path,
    lane_name: &str,
    is_origin: bool,
    is_running: bool,
    default_branch: &str,
) -> LaneFacts {
    let ground = crate::lane::config::repo_lanes_dir(repo_root).join(lane_name);
    let has_ground = ground.join(".git").exists();

    if !has_ground {
        return LaneFacts {
            name: lane_name.to_string(),
            is_origin,
            has_ground: false,
            dirty_count: 0,
            own_commits: 0,
            branch: None,
            merged: MergedState::NotMerged,
            has_remote_branch: false,
            is_running,
        };
    }

    // prune しないと削除済み remote branch の ref が残り、push 済みの履歴があると誤判定する。
    let _ = crate::lane::commands::run_git_in(&ground, &["fetch", "--quiet", "--prune"]);

    let merged = if crate::lane::commands::is_branch_merged(&ground, default_branch) {
        MergedState::Ancestry
    } else if crate::lane::commands::is_branch_squash_merged(&ground, default_branch) {
        MergedState::Squash
    } else {
        MergedState::NotMerged
    };

    let branch = crate::lane::commands::get_branch(&ground);
    LaneFacts {
        name: lane_name.to_string(),
        is_origin,
        has_ground: true,
        dirty_count: crate::lane::commands::count_changes(&ground),
        own_commits: count_own_commits(&ground, default_branch),
        has_remote_branch: branch
            .as_deref()
            .is_some_and(|b| has_remote_branch(&ground, b)),
        branch,
        merged,
        is_running,
    }
}

pub fn survey_repo(
    repo_root: &std::path::Path,
    running: &[String],
    origin: &str,
) -> Vec<FarewellReport> {
    let default_branch = crate::lane::commands::resolve_default_branch(repo_root)
        .unwrap_or_else(|| "main".to_string());

    crate::lane::commands::list_subs_for_repo(repo_root)
        .into_iter()
        .map(|entry| {
            let facts = collect_facts(
                repo_root,
                &entry.name,
                entry.name == origin,
                running.iter().any(|r| r == &entry.name),
                &default_branch,
            );
            let verdict = judge_farewell(&facts);
            FarewellReport { facts, verdict }
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FarewellReport {
    pub facts: LaneFacts,
    #[serde(flatten)]
    pub verdict: FarewellVerdict,
}

// 取得失敗を 0 にすると仕事が無いと誤判定して削除するため、保持側へ倒す。
fn count_own_commits(ground: &std::path::Path, default_branch: &str) -> u32 {
    let range = format!("origin/{default_branch}..HEAD");
    let out = std::process::Command::new("git")
        .args(["rev-list", "--count", &range])
        .current_dir(ground)
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .trim()
            .parse::<u32>()
            .unwrap_or(1),
        _ => 1,
    }
}

fn has_remote_branch(ground: &std::path::Path, branch: &str) -> bool {
    let refname = format!("refs/remotes/origin/{branch}");
    std::process::Command::new("git")
        .args(["show-ref", "--verify", "--quiet", &refname])
        .current_dir(ground)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reclaimable() -> LaneFacts {
        LaneFacts {
            name: "feat-x".to_string(),
            is_origin: false,
            has_ground: true,
            dirty_count: 0,
            own_commits: 3,
            branch: Some("feat-x".to_string()),
            merged: MergedState::Ancestry,
            has_remote_branch: true,
            is_running: false,
        }
    }

    #[test]
    fn merged_and_clean_is_reclaimed() {
        assert!(matches!(
            judge_farewell(&reclaimable()),
            FarewellVerdict::Reclaim { .. }
        ));
        let squashed = LaneFacts {
            merged: MergedState::Squash,
            ..reclaimable()
        };
        assert!(matches!(
            judge_farewell(&squashed),
            FarewellVerdict::Reclaim { .. }
        ));
    }

    #[test]
    fn dirty_beats_merged_and_asks_human() {
        let dirty = LaneFacts {
            dirty_count: 4,
            ..reclaimable()
        };
        let verdict = judge_farewell(&dirty);
        assert!(
            matches!(verdict, FarewellVerdict::AskHuman { .. }),
            "merged でも未コミット変更があれば人間へ: {verdict:?}"
        );
        assert!(
            verdict.reason().contains('4'),
            "理由に件数が出る: {}",
            verdict.reason()
        );
    }

    #[test]
    fn reason_does_not_claim_unmerged_when_indistinguishable() {
        let ff_or_fresh = LaneFacts {
            merged: MergedState::NotMerged,
            own_commits: 0,
            dirty_count: 2,
            ..reclaimable()
        };
        let reason = judge_farewell(&ff_or_fresh).reason().to_string();
        assert!(
            !reason.contains("未 merge"),
            "区別できない状態を「未 merge」と断定しない: {reason}"
        );
        assert!(
            reason.contains("同位置"),
            "同位置であることは断定できるので言う: {reason}"
        );

        let really_unmerged = LaneFacts {
            merged: MergedState::NotMerged,
            own_commits: 3,
            dirty_count: 1,
            ..reclaimable()
        };
        assert!(
            judge_farewell(&really_unmerged)
                .reason()
                .contains("未 merge"),
            "独自 commit があれば未 merge と断定できる"
        );
    }

    #[test]
    fn origin_lane_is_never_reclaimed() {
        let main = LaneFacts {
            is_origin: true,
            merged: MergedState::Ancestry,
            dirty_count: 0,
            ..reclaimable()
        };
        assert!(matches!(
            judge_farewell(&main),
            FarewellVerdict::Keep { .. }
        ));
    }

    #[test]
    fn running_lane_is_kept() {
        let running = LaneFacts {
            is_running: true,
            ..reclaimable()
        };
        assert!(matches!(
            judge_farewell(&running),
            FarewellVerdict::Keep { .. }
        ));
    }

    #[test]
    fn empty_lane_without_remote_is_reclaimed() {
        let empty = LaneFacts {
            own_commits: 0,
            merged: MergedState::NotMerged,
            has_remote_branch: false,
            ..reclaimable()
        };
        assert!(matches!(
            judge_farewell(&empty),
            FarewellVerdict::Reclaim { .. }
        ));
    }

    #[test]
    fn empty_lane_with_remote_asks_human() {
        let empty_but_pushed = LaneFacts {
            own_commits: 0,
            merged: MergedState::NotMerged,
            has_remote_branch: true,
            ..reclaimable()
        };
        assert!(matches!(
            judge_farewell(&empty_but_pushed),
            FarewellVerdict::AskHuman { .. }
        ));
    }

    #[test]
    fn unmerged_work_is_kept() {
        let working = LaneFacts {
            merged: MergedState::NotMerged,
            own_commits: 5,
            ..reclaimable()
        };
        let verdict = judge_farewell(&working);
        assert!(matches!(verdict, FarewellVerdict::Keep { .. }));
        assert!(verdict.reason().contains('5'), "理由に commit 数が出る");
    }

    #[test]
    fn missing_ground_is_kept_not_reclaimed() {
        let no_ground = LaneFacts {
            has_ground: false,
            ..reclaimable()
        };
        assert!(matches!(
            judge_farewell(&no_ground),
            FarewellVerdict::Keep { .. }
        ));
    }

    #[test]
    fn collect_facts_reports_missing_ground_without_judging() {
        let tmp = std::env::temp_dir().join(format!("vp-farewell-noground-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);

        let facts = collect_facts(&tmp, "nonexistent", false, false, "lead");

        assert!(!facts.has_ground, "ground 不在が事実として出る");
        assert_eq!(facts.name, "nonexistent");
        assert_eq!(facts.dirty_count, 0);
        assert_eq!(facts.own_commits, 0);
        assert_eq!(facts.merged, MergedState::NotMerged);
        assert!(matches!(
            judge_farewell(&facts),
            FarewellVerdict::Keep { .. }
        ));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn collect_facts_sees_dirty_worktree() {
        let root =
            std::env::temp_dir().join(format!("vp-farewell-dirty-{}-{}", std::process::id(), 1));
        let _ = std::fs::remove_dir_all(&root);
        let lane_dir = crate::lane::config::repo_lanes_dir(&root).join("w1");
        std::fs::create_dir_all(&lane_dir).unwrap();

        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&lane_dir)
                .output()
                .expect("git 実行");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(lane_dir.join("a.txt"), "one").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "init"]);
        std::fs::write(lane_dir.join("a.txt"), "two").unwrap();

        let facts = collect_facts(&root, "w1", false, false, "lead");

        assert!(facts.has_ground, "ground が見つかる");
        assert_eq!(facts.dirty_count, 1, "未コミット変更 1 件を拾う");
        assert!(!facts.has_remote_branch, "remote は無い");
        assert!(
            facts.branch.is_some(),
            "branch 名は facts に載る（見送り実行時に引き直せないため）"
        );
        assert!(matches!(
            judge_farewell(&facts),
            FarewellVerdict::AskHuman { .. }
        ));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn survey_marks_pointed_lane_as_origin() {
        let root = std::env::temp_dir().join(format!("vp-farewell-origin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lane_dir = crate::lane::config::repo_lanes_dir(&root).join("w1");
        std::fs::create_dir_all(&lane_dir).unwrap();

        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&lane_dir)
                .output()
                .expect("git 実行");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(lane_dir.join("a.txt"), "one").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "init"]);

        let find = |reports: Vec<FarewellReport>| {
            reports
                .into_iter()
                .find(|r| r.facts.name == "w1")
                .expect("w1 が一覧に出る")
        };

        let as_normal = find(survey_repo(&root, &[], crate::repo::lane::ROOT_LANE_NAME));
        assert!(!as_normal.facts.is_origin, "起点ではない");
        assert!(
            !as_normal.verdict.reason().contains("開発起点"),
            "起点以外の理由で判定される: {}",
            as_normal.verdict.reason()
        );

        let as_origin = find(survey_repo(&root, &[], "w1"));
        assert!(as_origin.facts.is_origin, "帳簿のポインタが事実として届く");
        assert!(
            matches!(as_origin.verdict, FarewellVerdict::Keep { .. }),
            "起点は保持: {:?}",
            as_origin.verdict
        );
        assert!(
            as_origin.verdict.reason().contains("開発起点"),
            "起点であることが判定理由になる: {}",
            as_origin.verdict.reason()
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn survey_keeps_running_lane() {
        let root = std::env::temp_dir().join(format!("vp-farewell-running-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lane_dir = crate::lane::config::repo_lanes_dir(&root).join("w1");
        std::fs::create_dir_all(&lane_dir).unwrap();

        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&lane_dir)
                .output()
                .expect("git 実行");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(lane_dir.join("a.txt"), "one").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "init"]);

        let find = |reports: Vec<FarewellReport>| {
            reports
                .into_iter()
                .find(|r| r.facts.name == "w1")
                .expect("w1 が一覧に出る")
        };

        let running = find(survey_repo(
            &root,
            &["w1".to_string()],
            crate::repo::lane::ROOT_LANE_NAME,
        ));
        assert!(running.facts.is_running, "稼働の事実が facts まで届く");
        assert!(
            matches!(running.verdict, FarewellVerdict::Keep { .. }),
            "稼働中は保持: {:?}",
            running.verdict
        );
        assert!(
            running.verdict.reason().contains("稼働中"),
            "稼働中であることが判定理由になる: {}",
            running.verdict.reason()
        );

        let stopped = find(survey_repo(&root, &[], crate::repo::lane::ROOT_LANE_NAME));
        assert!(!stopped.facts.is_running);
        assert!(
            !stopped.verdict.reason().contains("稼働中"),
            "停止中は別の理由で判定される: {}",
            stopped.verdict.reason()
        );

        let other = find(survey_repo(
            &root,
            &["w2".to_string()],
            crate::repo::lane::ROOT_LANE_NAME,
        ));
        assert!(!other.facts.is_running, "他 lane の稼働は w1 に波及しない");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn branch_cannot_be_read_after_ground_is_removed() {
        let root = std::env::temp_dir().join(format!("vp-farewell-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lane_dir = crate::lane::config::repo_lanes_dir(&root).join("w1");
        std::fs::create_dir_all(&lane_dir).unwrap();

        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&lane_dir)
                .output()
                .expect("git 実行");
        };
        git(&["init", "-q", "-b", "feat-gone"]);
        git(&["config", "user.email", "t@t"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(lane_dir.join("a.txt"), "one").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "init"]);

        let facts = collect_facts(&root, "w1", false, false, "lead");
        assert_eq!(
            facts.branch.as_deref(),
            Some("feat-gone"),
            "削除前は branch を引ける"
        );

        std::fs::remove_dir_all(&lane_dir).unwrap();
        assert!(
            crate::lane::commands::get_branch(&lane_dir).is_none(),
            "消えた dir からは branch を引けない — だから facts に持つ"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn verdict_serde_shape() {
        let v = FarewellVerdict::Reclaim {
            reason: "merge済みで作業残なし".to_string(),
        };
        let json = serde_json::to_value(&v).unwrap();
        assert_eq!(json["verdict"], "reclaim");
        assert_eq!(json["reason"], "merge済みで作業残なし");
        assert_eq!(v.label(), "reclaim");
    }
}
