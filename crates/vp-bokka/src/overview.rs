//! 歩荷くんの一覧（`vp bokka status` と World Peek の `Bokka` ノードが同じものを見る）。
//!
//! - 役割（主表示）: [`crate::roles`]
//! - 常駐の状態: [`crate::resident::ResidentStatus`]
//! - モデル行（折りたたみ側）: pin / 山小屋 / 検出した `.gguf` / 推論先に載っているモデルを
//!   `Active` / `Synced` / `Not Installed` / `Unmanaged` のピルで並べる。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::{BokkaConfig, PinEntry};
use crate::resident::{
    GgufCandidate, ResidentState, ResidentStatus, default_gguf_roots, discover_gguf,
};
use crate::roles::{BokkaRole, RoleStates};
use crate::store::LocalModelEntry;

/// モデル行のピル。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelPill {
    /// 常駐推論がいま使っている。
    Active,
    /// pin 済みで山小屋に揃っている。
    Synced,
    /// pin 済みだが山小屋に無い（`vp bokka sync` で揃う）。
    NotInstalled,
    /// 台帳の無いもの（既存ディレクトリ・LM Studio の `.gguf` 等）。壊さず表示だけする。
    Unmanaged,
}

impl ModelPill {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Active => "Active",
            Self::Synced => "Synced",
            Self::NotInstalled => "Not Installed",
            Self::Unmanaged => "Unmanaged",
        }
    }
}

/// 1 行分。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRow {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<String>,
    pub pill: ModelPill,
    pub bytes: u64,
    /// `pin` / `shelter`（山小屋）/ `gguf`（検出）/ `server`（推論先に載っている）。
    pub source: String,
}

/// 役割 1 つ分の表示。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleView {
    pub id: String,
    pub label: String,
    pub enabled: bool,
    pub effective: bool,
}

#[must_use]
pub fn role_views(states: RoleStates) -> Vec<RoleView> {
    BokkaRole::ALL
        .into_iter()
        .map(|r| RoleView {
            id: r.id().to_string(),
            label: r.label_ja().to_string(),
            enabled: states.is_enabled(r),
            effective: states.is_effective(r),
        })
        .collect()
}

fn strip_gguf_suffix(s: &str) -> &str {
    s.strip_suffix(".gguf")
        .or_else(|| s.strip_suffix("-gguf"))
        .or_else(|| s.strip_suffix("_gguf"))
        .unwrap_or(s)
}

fn server_models(status: Option<&ResidentStatus>) -> Vec<&str> {
    let Some(s) = status.filter(|s| s.state == ResidentState::Ready) else {
        return Vec::new();
    };
    let mut out: Vec<&str> = Vec::new();
    for id in &s.available_models {
        let trimmed = id.trim();
        if !trimmed.is_empty() && !out.contains(&trimmed) {
            out.push(trimmed);
        }
    }
    if out.is_empty()
        && let Some(chat) = s.chat_model.as_deref().map(str::trim)
        && !chat.is_empty()
    {
        out.push(chat);
    }
    out
}

fn model_id_matches(row_name: &str, server_id: &str) -> bool {
    let server_lower = server_id.trim().to_ascii_lowercase();
    let row_lower = row_name.trim().to_ascii_lowercase();
    if server_lower.is_empty() || row_lower.is_empty() {
        return false;
    }
    // embedding / mmproj とチャット行の誤マッチを防ぐ
    if crate::resident::is_embedding_model_id(&server_lower)
        != crate::resident::is_embedding_model_id(&row_lower)
    {
        return false;
    }
    if server_lower.contains("mmproj") != row_lower.contains("mmproj") {
        return false;
    }
    if row_lower == server_lower {
        return true;
    }
    let row_tail = row_lower.rsplit('/').next().unwrap_or(&row_lower);
    let row_tail_norm = strip_gguf_suffix(row_tail);
    let server_tail = server_lower.rsplit('/').next().unwrap_or(&server_lower);
    let server_tail_norm = strip_gguf_suffix(server_tail);
    if !row_tail_norm.is_empty() && row_tail_norm == server_tail_norm {
        return true;
    }
    if let Some((parent, _)) = row_lower.split_once('/') {
        let parent_norm = strip_gguf_suffix(parent);
        if !parent_norm.is_empty() && parent_norm == server_tail_norm {
            return true;
        }
    }
    row_lower.contains(&server_lower) || server_lower.contains(row_tail_norm)
}

fn active_matches(
    name: &str,
    path: Option<&Path>,
    status: Option<&ResidentStatus>,
    live_models: &[&str],
    matched_server_ids: &mut [bool],
) -> bool {
    let Some(s) = status.filter(|s| s.state == ResidentState::Ready) else {
        return false;
    };
    let mut matched = false;
    if let (Some(p), Some(mp)) = (path, s.model_path.as_deref())
        && p == Path::new(mp)
    {
        matched = true;
        if let Some(chat) = s.chat_model.as_deref().map(str::trim) {
            for (idx, id) in live_models.iter().enumerate() {
                if id.eq_ignore_ascii_case(chat) {
                    matched_server_ids[idx] = true;
                }
            }
        }
    }
    for (idx, id) in live_models.iter().enumerate() {
        if model_id_matches(name, id) {
            matched_server_ids[idx] = true;
            matched = true;
        }
    }
    matched
}

/// モデル行を組む（calculation）。pin → 山小屋の非管理 → 検出 `.gguf` → 推論先の順。
#[must_use]
pub fn model_rows(
    pins: &[PinEntry],
    local: &[LocalModelEntry],
    gguf: &[GgufCandidate],
    status: Option<&ResidentStatus>,
) -> Vec<ModelRow> {
    let live_models = server_models(status);
    let mut matched_server_ids = vec![false; live_models.len()];
    let mut rows = Vec::new();
    for pin in pins {
        let installed = local
            .iter()
            .find(|e| e.managed && e.repo_id.as_deref() == Some(pin.repo_id.as_str()));
        let pill = if active_matches(
            &pin.repo_id,
            installed.map(|e| e.path.as_path()),
            status,
            &live_models,
            &mut matched_server_ids,
        ) {
            ModelPill::Active
        } else if installed.is_some() {
            ModelPill::Synced
        } else {
            ModelPill::NotInstalled
        };
        rows.push(ModelRow {
            name: pin.repo_id.clone(),
            repo_id: Some(pin.repo_id.clone()),
            pill,
            bytes: installed.map_or(0, |e| e.total_bytes),
            source: "pin".to_string(),
        });
    }
    for entry in local {
        let pinned = entry
            .repo_id
            .as_deref()
            .is_some_and(|id| pins.iter().any(|p| p.repo_id == id));
        if pinned {
            continue;
        }
        let name = entry
            .repo_id
            .clone()
            .unwrap_or_else(|| entry.dir_name.clone());
        let pill = if active_matches(
            &name,
            Some(&entry.path),
            status,
            &live_models,
            &mut matched_server_ids,
        ) {
            ModelPill::Active
        } else if entry.managed {
            ModelPill::Synced
        } else {
            ModelPill::Unmanaged
        };
        rows.push(ModelRow {
            name,
            repo_id: entry.repo_id.clone(),
            pill,
            bytes: entry.total_bytes,
            source: "shelter".to_string(),
        });
    }
    for cand in gguf {
        let pill = if active_matches(
            &cand.name,
            Some(&cand.path),
            status,
            &live_models,
            &mut matched_server_ids,
        ) {
            ModelPill::Active
        } else {
            ModelPill::Unmanaged
        };
        rows.push(ModelRow {
            name: cand.name.clone(),
            repo_id: None,
            pill,
            bytes: cand.bytes,
            source: "gguf".to_string(),
        });
    }
    // 既存のどの行にも一致しなかった /v1/models の全モデルを重複なく Active として追加する。
    let mut added = std::collections::BTreeSet::new();
    for (idx, id) in live_models.iter().enumerate() {
        if matched_server_ids[idx] {
            continue;
        }
        if added.insert(id.to_ascii_lowercase()) {
            rows.push(ModelRow {
                name: (*id).to_string(),
                repo_id: None,
                pill: ModelPill::Active,
                bytes: 0,
                source: "server".to_string(),
            });
        }
    }
    // Active を先頭に寄せ、Active 同士は chat_model_rank 順（PLaMo 第一、embedding 等は後方）で安定ソート。
    rows.sort_by_key(|r| {
        if r.pill == ModelPill::Active {
            (
                0u8,
                crate::resident::chat_model_rank(&r.name).unwrap_or(u8::MAX),
            )
        } else {
            (1u8, 0u8)
        }
    });
    rows
}

/// pin 済みが全部山小屋に揃っているか。
#[must_use]
pub fn pins_synced(rows: &[ModelRow]) -> bool {
    !rows
        .iter()
        .any(|r| r.source == "pin" && r.pill == ModelPill::NotInstalled)
}

/// 一覧の全体。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BokkaOverview {
    pub config_path: PathBuf,
    pub models_dir: PathBuf,
    pub roles: Vec<RoleView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resident: Option<ResidentStatus>,
    pub models: Vec<ModelRow>,
    pub pins_synced: bool,
    /// `bokka.kdl` が壊れている時の理由（役割は既定 ON で読む）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_error: Option<String>,
}

impl BokkaOverview {
    #[must_use]
    pub fn role_states(&self) -> RoleStates {
        let mut s = RoleStates::default();
        for v in &self.roles {
            if let Some(r) = BokkaRole::parse(&v.id) {
                s.set(r, v.enabled);
            }
        }
        s
    }
}

/// ファイルを読んで一覧を作る（action: 読むだけ。ネットワークに出ない）。
#[must_use]
pub fn load_overview(
    env: &crate::BokkaEnv,
    state_dir: &Path,
    home: Option<&Path>,
) -> BokkaOverview {
    let (cfg, config_error) = match BokkaConfig::load(&env.config_path) {
        Ok(c) => (c.unwrap_or_default(), None),
        Err(e) => (BokkaConfig::default(), Some(e.to_string())),
    };
    let roles = RoleStates::from_entries(&cfg.roles);
    let local = crate::store::list_models(&env.models_dir).unwrap_or_default();
    let gguf = discover_gguf(&default_gguf_roots(home, None));
    let mut resident = crate::resident::read_status(state_dir);
    if let Some(st) = resident.as_mut() {
        let _ = crate::resident::normalize_status_liveness(st);
    }
    let models = model_rows(&cfg.pins, &local, &gguf, resident.as_ref());
    BokkaOverview {
        config_path: env.config_path.clone(),
        models_dir: env.models_dir.clone(),
        roles: role_views(roles),
        pins_synced: pins_synced(&models),
        resident,
        models,
        config_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(dir: &str, repo: Option<&str>, managed: bool, bytes: u64) -> LocalModelEntry {
        LocalModelEntry {
            dir_name: dir.into(),
            path: PathBuf::from(format!("/models/{dir}")),
            managed,
            repo_id: repo.map(str::to_string),
            revision: None,
            commit_sha: None,
            total_bytes: bytes,
            file_count: 1,
            synced_at: None,
            corrupt_manifest: None,
        }
    }

    fn ready(chat: &str, path: Option<&str>) -> ResidentStatus {
        let mut s = ResidentStatus::new(ResidentState::Ready, "llama-server", "ok");
        s.chat_model = Some(chat.into());
        s.model_path = path.map(str::to_string);
        s
    }

    #[test]
    fn rows_cover_all_four_pills_with_active_first() {
        let pins = vec![
            PinEntry::new("pfnet/plamo-embedding-1b", None),
            PinEntry::new("pfnet/plamo-3-0.8b-fin-instruct", None),
        ];
        let local = vec![
            local(
                "pfnet__plamo-embedding-1b",
                Some("pfnet/plamo-embedding-1b"),
                true,
                10,
            ),
            local("Qwen3-0.6B", None, false, 5),
        ];
        let gguf = vec![GgufCandidate {
            path: PathBuf::from("/lm/Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M.gguf"),
            name: "Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M".into(),
            bytes: 30,
        }];
        let st = ready(
            "Way-plamo3-Q4_K_M",
            Some("/lm/Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M.gguf"),
        );
        let rows = model_rows(&pins, &local, &gguf, Some(&st));
        let pills: Vec<(&str, ModelPill)> =
            rows.iter().map(|r| (r.name.as_str(), r.pill)).collect();
        assert_eq!(
            pills,
            vec![
                (
                    "Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M",
                    ModelPill::Active
                ),
                ("pfnet/plamo-embedding-1b", ModelPill::Synced),
                ("pfnet/plamo-3-0.8b-fin-instruct", ModelPill::NotInstalled),
                ("Qwen3-0.6B", ModelPill::Unmanaged),
            ]
        );
        assert!(!pins_synced(&rows));
        assert_eq!(ModelPill::NotInstalled.label(), "Not Installed");
    }

    #[test]
    fn server_model_without_row_is_added_as_active_and_not_ready_marks_nothing_active() {
        let st = ready("way-sft-plamo-3-8b-chat", None);
        let rows = model_rows(&[], &[], &[], Some(&st));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pill, ModelPill::Active);
        assert_eq!(rows[0].source, "server");

        let mut starting = st.clone();
        starting.state = ResidentState::Starting;
        assert!(model_rows(&[], &[], &[], Some(&starting)).is_empty());
        assert!(pins_synced(&[]));
    }

    #[test]
    fn overview_reads_roles_and_tolerates_missing_files() {
        let tmp = tempfile::tempdir().unwrap();
        let env = crate::BokkaEnv::new(
            tmp.path().join("bokka.kdl"),
            tmp.path().join("models"),
            "http://127.0.0.1:1",
            None,
        );
        crate::roles::set_role_enabled(&env.config_path, BokkaRole::TopicShift, false).unwrap();
        let ov = load_overview(&env, tmp.path(), None);
        assert_eq!(ov.roles.len(), 2);
        assert_eq!(ov.roles[0].label, "セッションの命名");
        assert!(ov.roles[0].effective);
        assert!(!ov.roles[1].enabled);
        assert!(ov.resident.is_none());
        assert!(ov.config_error.is_none());
        assert!(!ov.role_states().topic_shift);
    }

    #[cfg(unix)]
    #[test]
    fn load_overview_downgrades_stale_ready_when_supervisor_pid_is_dead() {
        let tmp = tempfile::tempdir().unwrap();
        let env = crate::BokkaEnv::new(
            tmp.path().join("bokka.kdl"),
            tmp.path().join("models"),
            "http://127.0.0.1:1",
            None,
        );
        let mut dead_child = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = dead_child.id();
        dead_child.wait().unwrap();

        let mut st = ready("way-sft-plamo-3-8b-chat", None);
        st.supervisor_pid = Some(dead_pid);
        crate::resident::write_status(tmp.path(), &st).unwrap();

        let ov = load_overview(&env, tmp.path(), None);
        let res = ov.resident.expect("status present");
        assert_eq!(
            res.state,
            ResidentState::Stopped,
            "死んだ supervisor の Ready は Stopped に正規化すべき"
        );
        assert!(
            !ov.models.iter().any(|m| m.pill == ModelPill::Active),
            "Stopped 化後に古い Active ピルが残ってはならない: {:?}",
            ov.models
        );
    }

    #[test]
    fn model_rows_reflects_all_available_models_deduped_and_sorted_by_rank() {
        let pins = vec![
            PinEntry::new("pfnet/plamo-3-0.8b-fin-instruct", None),
            PinEntry::new("pfnet/plamo-embedding-1b", None),
        ];
        let local = vec![local(
            "pfnet__plamo-3-0.8b-fin-instruct",
            Some("pfnet/plamo-3-0.8b-fin-instruct"),
            true,
            100,
        )];
        let gguf = vec![GgufCandidate {
            path: PathBuf::from("/lm/Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M.gguf"),
            name: "Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M".into(),
            bytes: 30,
        }];
        let mut st = ResidentStatus::new(ResidentState::Ready, "external", "ok");
        st.chat_model = Some("way-sft-plamo-3-8b-chat".into());
        st.available_models = vec![
            "text-embedding-nomic-embed-text-v1.5".into(),
            "openai/gpt-oss-20b".into(),
            "qwen3.8-27b-mlx".into(),
            "qwen/qwen2.5-coder-14b".into(),
            "google/gemma-4-e4b".into(),
            "way-sft-plamo-3-8b-chat".into(),
            "WAY-SFT-PLAMO-3-8B-CHAT".into(),
            "openai/gpt-oss-20b".into(),
        ];

        let rows = model_rows(&pins, &local, &gguf, Some(&st));
        let summary: Vec<(&str, ModelPill, &str)> = rows
            .iter()
            .map(|r| (r.name.as_str(), r.pill, r.source.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (
                    "Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M",
                    ModelPill::Active,
                    "gguf"
                ),
                ("qwen3.8-27b-mlx", ModelPill::Active, "server"),
                ("qwen/qwen2.5-coder-14b", ModelPill::Active, "server"),
                ("google/gemma-4-e4b", ModelPill::Active, "server"),
                ("openai/gpt-oss-20b", ModelPill::Active, "server"),
                (
                    "text-embedding-nomic-embed-text-v1.5",
                    ModelPill::Active,
                    "server"
                ),
                ("pfnet/plamo-3-0.8b-fin-instruct", ModelPill::Synced, "pin"),
                ("pfnet/plamo-embedding-1b", ModelPill::NotInstalled, "pin"),
            ]
        );
    }

    #[test]
    fn model_id_matches_blocks_embedding_and_mmproj_cross_matches() {
        assert!(!model_id_matches(
            "pfnet/plamo-3-0.8b-fin-instruct",
            "text-embedding-plamo-3-0.8b"
        ));
        assert!(!model_id_matches(
            "Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M",
            "mmproj-plamo-3-8b-chat"
        ));
        assert!(model_id_matches(
            "Way-sft-plamo-3-8b-chat-GGUF/Way-plamo3-Q4_K_M",
            "way-sft-plamo-3-8b-chat"
        ));
    }
}
