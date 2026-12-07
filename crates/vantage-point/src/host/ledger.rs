use crate::host::farewell::FarewellVerdict;
use crate::repo::lane::ROOT_LANE_NAME;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneRef {
    pub id: String,
    pub name: String,
}

impl LaneRef {
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OriginSource {
    Default,
    Pinned,
    /// ポインタはあるが指す lane が実在しない（削除された等）— 予約名に戻る。
    /// 事実として残すのは、指定が失われたことを人に見せるため
    Dangling {
        lane_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Origin {
    pub name: String,
    pub source: OriginSource,
}

impl Origin {
    fn default_origin(source: OriginSource) -> Self {
        Self {
            name: ROOT_LANE_NAME.to_string(),
            source,
        }
    }
}

pub fn resolve_origin_name(pointer: Option<&str>, lanes: &[LaneRef]) -> Origin {
    let Some(id) = pointer.filter(|s| !s.is_empty()) else {
        return Origin::default_origin(OriginSource::Default);
    };
    match lanes.iter().find(|l| l.id == id) {
        Some(lane) => Origin {
            name: lane.name.clone(),
            source: OriginSource::Pinned,
        },
        None => Origin::default_origin(OriginSource::Dangling {
            lane_id: id.to_string(),
        }),
    }
}

pub fn lane_id_of<'a>(name: &str, lanes: &'a [LaneRef]) -> Option<&'a str> {
    lanes
        .iter()
        .find(|l| l.name == name)
        .map(|l| l.id.as_str())
        .filter(|id| !id.is_empty())
}

pub fn apply_lane_order<T>(
    lanes: &mut [T],
    order: &std::collections::HashMap<String, i64>,
    id_of: impl Fn(&T) -> String,
) {
    if order.is_empty() {
        return;
    }
    // 安定 sort なので、同じ rank（= どちらも未指定）は元の並びが保たれる。
    lanes.sort_by_key(|l| order.get(&id_of(l)).copied().unwrap_or(i64::MAX));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FarewellKind {
    Pending,
    Reclaimed,
}

impl FarewellKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FarewellKind::Pending => "pending",
            FarewellKind::Reclaimed => "reclaimed",
        }
    }

    pub fn from_label(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(FarewellKind::Pending),
            "reclaimed" => Some(FarewellKind::Reclaimed),
            _ => None,
        }
    }
}

// rename や lane 削除後も記録時点の表示を保つため、名前を snapshot として保存する。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FarewellEntry {
    pub lane_id: String,
    pub lane_name: String,
    pub kind: FarewellKind,
    pub reason: String,
    pub streak: u32,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub ongoing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FarewellObservation {
    pub lane_id: String,
    pub lane_name: String,
    #[serde(flatten)]
    pub verdict: FarewellVerdict,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FarewellWrite {
    Nothing,
    Close,
    Open { at: String },
    Extend { streak: u32, at: String },
}

pub fn fold_farewell_observation(
    open: Option<&FarewellEntry>,
    verdict: &FarewellVerdict,
    now: &str,
) -> FarewellWrite {
    let pending = matches!(verdict, FarewellVerdict::AskHuman { .. });
    match (open, pending) {
        (None, false) => FarewellWrite::Nothing,
        (None, true) => FarewellWrite::Open {
            at: now.to_string(),
        },
        (Some(_), false) => FarewellWrite::Close,
        (Some(entry), true) => FarewellWrite::Extend {
            streak: entry.streak.saturating_add(1),
            at: now.to_string(),
        },
    }
}

pub fn stagnation_note(entry: &FarewellEntry) -> Option<String> {
    if entry.streak < 2 {
        return None;
    }
    let day = entry
        .first_seen_at
        .get(..10)
        .unwrap_or(&entry.first_seen_at);
    Some(format!("{} 回連続、初回 {}", entry.streak, day))
}

pub fn format_history_line(entry: &FarewellEntry) -> String {
    let day = entry.last_seen_at.get(..10).unwrap_or(&entry.last_seen_at);
    match entry.kind {
        FarewellKind::Reclaimed => {
            format!("{day}  🧹 見送り  {}  {}", entry.lane_name, entry.reason)
        }
        FarewellKind::Pending => {
            let state = if entry.ongoing {
                "⚠️ 判断待ち"
            } else {
                "✓ 解消済"
            };
            let note = stagnation_note(entry)
                .map(|n| format!("（{n}）"))
                .unwrap_or_default();
            format!(
                "{day}  {state}  {}{note}  {}",
                entry.lane_name, entry.reason
            )
        }
    }
}

// 書き手の生パスと読み手の正規化済みパスが違うと別の行を触るため、ここで正規化を揃える。
fn row_key(repo_path: &str) -> String {
    crate::capability::normalize_path_key(std::path::Path::new(repo_path))
}

pub async fn origin(
    vpdb: Option<&crate::db::SharedVpDb>,
    repo_path: &str,
    lanes: &[LaneRef],
) -> Origin {
    let pointer = match vpdb {
        Some(db) => match db.get_host_origin(&row_key(repo_path)).await {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("帳簿: 起点ポインタの読み出しに失敗（既定に落とす）: {}", e);
                None
            }
        },
        None => None,
    };
    resolve_origin_name(pointer.as_deref(), lanes)
}

pub async fn origin_name_for_lanes(
    vpdb: Option<&crate::db::SharedVpDb>,
    repo_path: &str,
    lanes: &[crate::repo::lane::LaneInfo],
) -> String {
    let refs: Vec<LaneRef> = lanes
        .iter()
        .map(|l| LaneRef::new(l.id.to_string(), l.address.name.clone()))
        .collect();
    origin(vpdb, repo_path, &refs).await.name
}

pub async fn sort_lanes_by_ledger(
    vpdb: Option<&crate::db::SharedVpDb>,
    repo_path: &str,
    lanes: &mut [crate::repo::lane::LaneInfo],
) {
    let Some(db) = vpdb else { return };
    let order = match db.list_lane_order(&row_key(repo_path)).await {
        Ok(o) => o,
        Err(e) => {
            tracing::warn!("帳簿: lane 並び順の読み出しに失敗（既定順で継続）: {}", e);
            return;
        }
    };
    apply_lane_order(lanes, &order, |l| l.id.to_string());
}

pub async fn set_lane_order(
    vpdb: Option<&crate::db::SharedVpDb>,
    repo_path: &str,
    lane_names: &[String],
    lanes: &[LaneRef],
) -> Result<(), String> {
    let db = vpdb.ok_or_else(|| "帳簿: DB 未接続のため並び順を保存できません".to_string())?;
    let ids: Vec<String> = lane_names
        .iter()
        .filter_map(|n| lane_id_of(n, lanes).map(|id| id.to_string()))
        .collect();
    if ids.is_empty() {
        return Err("帳簿: 並び順に解決できる lane がありません".to_string());
    }
    db.replace_lane_order(&row_key(repo_path), &ids)
        .await
        .map_err(|e| format!("帳簿: 並び順の永続に失敗: {e}"))
}

pub async fn set_origin(
    vpdb: Option<&crate::db::SharedVpDb>,
    repo_path: &str,
    lane_name: &str,
    lanes: &[LaneRef],
) -> Result<(), String> {
    let db = vpdb.ok_or_else(|| "帳簿: DB 未接続のため起点を設定できません".to_string())?;
    let id = lane_id_of(lane_name, lanes).ok_or_else(|| {
        format!("帳簿: lane '{lane_name}' が見つからない（または安定 id を持たない）")
    })?;
    db.upsert_host_origin(&row_key(repo_path), id)
        .await
        .map_err(|e| format!("帳簿: 起点の永続に失敗: {e}"))
}

pub async fn record_farewell_observations(
    vpdb: Option<&crate::db::SharedVpDb>,
    repo_path: &str,
    observations: &[FarewellObservation],
    now: &str,
) -> Vec<FarewellEntry> {
    let Some(db) = vpdb else { return Vec::new() };
    let key = row_key(repo_path);
    for obs in observations {
        if obs.lane_id.is_empty() {
            tracing::warn!(
                "帳簿: lane '{}' は安定 id を持たないので見送りの記録を飛ばす",
                obs.lane_name
            );
            continue;
        }
        let open = match db.get_open_farewell(&key, &obs.lane_id).await {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!("帳簿: 滞留の読み出しに失敗（記録を飛ばす）: {}", e);
                continue;
            }
        };
        let write = fold_farewell_observation(open.as_ref(), &obs.verdict, now);
        let result = match write {
            FarewellWrite::Nothing => Ok(()),
            FarewellWrite::Close => db.close_open_farewell(&key, &obs.lane_id).await,
            FarewellWrite::Open { at } => {
                db.create_farewell_entry(
                    &key,
                    &FarewellEntry {
                        lane_id: obs.lane_id.clone(),
                        lane_name: obs.lane_name.clone(),
                        kind: FarewellKind::Pending,
                        reason: obs.verdict.reason().to_string(),
                        streak: 1,
                        first_seen_at: at.clone(),
                        last_seen_at: at,
                        ongoing: true,
                    },
                )
                .await
            }
            FarewellWrite::Extend { streak, at } => {
                db.extend_open_farewell(&key, &obs.lane_id, streak, obs.verdict.reason(), &at)
                    .await
            }
        };
        if let Err(e) = result {
            tracing::warn!("帳簿: 見送り判定の記録に失敗（続行）: {}", e);
        }
    }
    match db.list_open_farewells(&key).await {
        Ok(list) => list,
        Err(e) => {
            tracing::warn!("帳簿: 滞留一覧の読み出しに失敗: {}", e);
            Vec::new()
        }
    }
}

pub async fn record_farewell_reclaimed(
    vpdb: Option<&crate::db::SharedVpDb>,
    repo_path: &str,
    entries: &[FarewellObservation],
    now: &str,
) -> usize {
    let Some(db) = vpdb else { return 0 };
    let key = row_key(repo_path);
    let mut written = 0usize;
    for obs in entries {
        if obs.lane_id.is_empty() {
            tracing::warn!(
                "帳簿: lane '{}' は安定 id を持たないので見送りの記録を飛ばす",
                obs.lane_name
            );
            continue;
        }
        if let Err(e) = db.close_open_farewell(&key, &obs.lane_id).await {
            tracing::warn!("帳簿: 滞留の終端に失敗（続行）: {}", e);
        }
        let entry = FarewellEntry {
            lane_id: obs.lane_id.clone(),
            lane_name: obs.lane_name.clone(),
            kind: FarewellKind::Reclaimed,
            reason: obs.verdict.reason().to_string(),
            streak: 1,
            first_seen_at: now.to_string(),
            last_seen_at: now.to_string(),
            ongoing: false,
        };
        match db.create_farewell_entry(&key, &entry).await {
            Ok(()) => written += 1,
            Err(e) => tracing::warn!("帳簿: 見送りの記録に失敗（続行）: {}", e),
        }
    }
    written
}

pub async fn farewell_history(
    vpdb: Option<&crate::db::SharedVpDb>,
    repo_path: &str,
    limit: usize,
) -> Vec<FarewellEntry> {
    let Some(db) = vpdb else { return Vec::new() };
    match db.list_farewell_entries(&row_key(repo_path), limit).await {
        Ok(list) => list,
        Err(e) => {
            tracing::warn!("帳簿: 見送り履歴の読み出しに失敗: {}", e);
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lanes() -> Vec<LaneRef> {
        vec![
            LaneRef::new("id-root", ROOT_LANE_NAME),
            LaneRef::new("id-foo", "foo"),
        ]
    }

    #[test]
    fn no_pointer_falls_back_to_reserved_name() {
        let origin = resolve_origin_name(None, &lanes());
        assert_eq!(origin.name, ROOT_LANE_NAME);
        assert_eq!(origin.source, OriginSource::Default);
    }

    #[test]
    fn empty_pointer_is_treated_as_unset() {
        let origin = resolve_origin_name(Some(""), &lanes());
        assert_eq!(origin.source, OriginSource::Default);
    }

    #[test]
    fn pointer_moves_origin_to_any_lane() {
        let origin = resolve_origin_name(Some("id-foo"), &lanes());
        assert_eq!(origin.name, "foo");
        assert_eq!(origin.source, OriginSource::Pinned);
    }

    #[test]
    fn dangling_pointer_falls_back_but_is_reported() {
        let origin = resolve_origin_name(Some("id-gone"), &lanes());
        assert_eq!(origin.name, ROOT_LANE_NAME);
        assert_eq!(
            origin.source,
            OriginSource::Dangling {
                lane_id: "id-gone".to_string()
            }
        );
    }

    #[test]
    fn lane_id_of_resolves_name_to_surrogate_key() {
        assert_eq!(lane_id_of("foo", &lanes()), Some("id-foo"));
        assert_eq!(lane_id_of("missing", &lanes()), None);
    }

    #[test]
    fn lane_without_stable_id_cannot_become_origin() {
        let lanes = vec![LaneRef::new("", "legacy")];
        assert_eq!(lane_id_of("legacy", &lanes), None);
    }

    #[tokio::test]
    async fn origin_name_for_lanes_resolves_through_db() {
        use crate::repo::lane::LanePool;

        let _state = crate::test_env::state_dir_async().await;
        let db = std::sync::Arc::new(crate::db::VpDb::connect_mem().await.unwrap());
        db.define_schema().await.unwrap();

        let mut lanes = LanePool::with_root("proj", "/tmp/proj").list();
        let mut sub = lanes[0].clone();
        sub.address = crate::repo::lane::LaneAddress::new("proj", "feat-x");
        sub.id = crate::lane::lane_id::LaneId::generate();
        let sub_id = sub.id.to_string();
        lanes.push(sub);

        assert_eq!(
            origin_name_for_lanes(Some(&db), "/tmp/proj", &lanes).await,
            ROOT_LANE_NAME
        );

        db.upsert_host_origin("/tmp/proj", &sub_id).await.unwrap();
        assert_eq!(
            origin_name_for_lanes(Some(&db), "/tmp/proj", &lanes).await,
            "feat-x",
            "帳簿のポインタが publish される起点を決める"
        );

        db.upsert_host_origin("/tmp/proj", "id-gone").await.unwrap();
        assert_eq!(
            origin_name_for_lanes(Some(&db), "/tmp/proj", &lanes).await,
            ROOT_LANE_NAME
        );

        assert_eq!(
            origin_name_for_lanes(None, "/tmp/proj", &lanes).await,
            ROOT_LANE_NAME
        );
    }

    #[tokio::test]
    async fn write_and_read_agree_across_path_shapes() {
        let db = std::sync::Arc::new(crate::db::VpDb::connect_mem().await.unwrap());
        db.define_schema().await.unwrap();

        // 実在 dir を作る（canonicalize は未実在 path では入力を素通しするため）。
        let dir = std::env::temp_dir().join(format!("vp-ledger-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let canonical = dir.to_string_lossy().to_string();
        let quirky = format!("{canonical}/.");
        assert_ne!(canonical, quirky, "文字列としては異なる前提");

        let lanes = vec![LaneRef::new("id-foo", "foo")];

        set_origin(Some(&db), &quirky, "foo", &lanes)
            .await
            .expect("起点の設定");
        let origin = origin(Some(&db), &canonical, &lanes).await;
        assert_eq!(
            origin.name, "foo",
            "path の形が違っても同じ行を読む: {origin:?}"
        );
        assert_eq!(origin.source, OriginSource::Pinned);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_lane_order_puts_unspecified_last_in_original_order() {
        let mut lanes = vec!["a", "b", "c", "d"];
        let order: std::collections::HashMap<String, i64> =
            [("c".to_string(), 0), ("a".to_string(), 1)]
                .into_iter()
                .collect();

        apply_lane_order(&mut lanes, &order, |l| l.to_string());

        assert_eq!(
            lanes,
            vec!["c", "a", "b", "d"],
            "指定順が先、未指定は元の相対順（b→d）のまま後ろ"
        );
    }

    #[test]
    fn apply_lane_order_is_noop_when_ledger_is_empty() {
        let mut lanes = vec!["root", "b", "a"];
        apply_lane_order(&mut lanes, &Default::default(), |l| l.to_string());
        assert_eq!(
            lanes,
            vec!["root", "b", "a"],
            "未指定 repo の並びは既定のまま"
        );
    }

    #[test]
    fn new_lane_does_not_cut_into_existing_order() {
        let mut lanes = vec!["fresh", "a", "b"];
        let order: std::collections::HashMap<String, i64> =
            [("a".to_string(), 0), ("b".to_string(), 1)]
                .into_iter()
                .collect();

        apply_lane_order(&mut lanes, &order, |l| l.to_string());

        assert_eq!(lanes, vec!["a", "b", "fresh"], "新 lane は末尾に付く");
    }

    #[tokio::test]
    async fn lane_order_round_trip_across_path_shapes() {
        let db = std::sync::Arc::new(crate::db::VpDb::connect_mem().await.unwrap());
        db.define_schema().await.unwrap();

        let dir = std::env::temp_dir().join(format!("vp-ledger-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let canonical = dir.to_string_lossy().to_string();
        let quirky = format!("{canonical}/.");

        let lanes = vec![
            LaneRef::new("id-a", "a"),
            LaneRef::new("id-b", "b"),
            LaneRef::new("id-c", "c"),
        ];

        set_lane_order(
            Some(&db),
            &quirky,
            &["c".to_string(), "a".to_string()],
            &lanes,
        )
        .await
        .expect("並び順の保存");

        let mut names = vec!["a", "b", "c"];
        let order = db.list_lane_order(&row_key(&canonical)).await.unwrap();
        assert_eq!(order.len(), 2, "解決できた 2 件だけが入る: {order:?}");
        apply_lane_order(&mut names, &order, |n| format!("id-{n}"));
        assert_eq!(names, vec!["c", "a", "b"], "保存した順で並ぶ");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn set_lane_order_rejects_when_nothing_resolves() {
        let db = std::sync::Arc::new(crate::db::VpDb::connect_mem().await.unwrap());
        db.define_schema().await.unwrap();
        let lanes = vec![LaneRef::new("id-a", "a")];

        assert!(
            set_lane_order(Some(&db), "/tmp/x", &["ghost".to_string()], &lanes)
                .await
                .is_err(),
            "全滅なら Err"
        );
        assert!(
            set_lane_order(
                Some(&db),
                "/tmp/x",
                &["ghost".to_string(), "a".to_string()],
                &lanes
            )
            .await
            .is_ok(),
            "一部でも解決すれば保存する"
        );
    }

    #[test]
    fn origin_serde_shape() {
        let pinned = resolve_origin_name(Some("id-foo"), &lanes());
        let json = serde_json::to_value(&pinned).unwrap();
        assert_eq!(json["name"], "foo");
        assert_eq!(json["source"]["kind"], "pinned");

        let dangling = resolve_origin_name(Some("id-gone"), &lanes());
        let json = serde_json::to_value(&dangling).unwrap();
        assert_eq!(json["name"], ROOT_LANE_NAME);
        assert_eq!(json["source"]["kind"], "dangling");
        assert_eq!(json["source"]["lane_id"], "id-gone");
    }

    #[test]
    fn name_and_id_round_trip() {
        let lanes = lanes();
        let id = lane_id_of("foo", &lanes).expect("id");
        let origin = resolve_origin_name(Some(id), &lanes);
        assert_eq!(origin.name, "foo");
    }

    fn ask(reason: &str) -> FarewellVerdict {
        FarewellVerdict::AskHuman {
            reason: reason.to_string(),
        }
    }

    fn observation(id: &str, name: &str, verdict: FarewellVerdict) -> FarewellObservation {
        FarewellObservation {
            lane_id: id.to_string(),
            lane_name: name.to_string(),
            verdict,
        }
    }

    fn pending_entry(streak: u32, first: &str) -> FarewellEntry {
        FarewellEntry {
            lane_id: "id-1".to_string(),
            lane_name: "foo".to_string(),
            kind: FarewellKind::Pending,
            reason: "未コミットの変更".to_string(),
            streak,
            first_seen_at: first.to_string(),
            last_seen_at: first.to_string(),
            ongoing: true,
        }
    }

    async fn mem_db() -> crate::db::SharedVpDb {
        let db = std::sync::Arc::new(crate::db::VpDb::connect_mem().await.unwrap());
        db.define_schema().await.unwrap();
        db
    }

    #[test]
    fn stable_verdicts_write_nothing() {
        for verdict in [
            FarewellVerdict::Keep {
                reason: "稼働中".to_string(),
            },
            FarewellVerdict::Reclaim {
                reason: "merge 済み".to_string(),
            },
        ] {
            assert_eq!(
                fold_farewell_observation(None, &verdict, "2026-07-15T00:00:00+00:00"),
                FarewellWrite::Nothing,
                "滞留していない lane は 1 度も書かない: {verdict:?}"
            );
        }
    }

    #[test]
    fn consecutive_ask_human_folds_into_streak() {
        let first = fold_farewell_observation(None, &ask("dirty"), "2026-07-15T00:00:00+00:00");
        assert_eq!(
            first,
            FarewellWrite::Open {
                at: "2026-07-15T00:00:00+00:00".to_string()
            }
        );

        let open = pending_entry(1, "2026-07-15T00:00:00+00:00");
        assert_eq!(
            fold_farewell_observation(Some(&open), &ask("dirty"), "2026-07-16T00:00:00+00:00"),
            FarewellWrite::Extend {
                streak: 2,
                at: "2026-07-16T00:00:00+00:00".to_string()
            },
            "2 回目は新しい行ではなく既存の滞留を伸ばす"
        );
    }

    #[test]
    fn resolved_pending_is_closed_not_extended() {
        let open = pending_entry(3, "2026-07-15T00:00:00+00:00");
        assert_eq!(
            fold_farewell_observation(
                Some(&open),
                &FarewellVerdict::Keep {
                    reason: "未 merge の commit".to_string()
                },
                "2026-07-20T00:00:00+00:00"
            ),
            FarewellWrite::Close
        );
    }

    #[test]
    fn stagnation_note_starts_at_second_observation() {
        assert_eq!(
            stagnation_note(&pending_entry(1, "2026-07-15T00:00:00+00:00")),
            None,
            "初回に注記を付けると要判断行が全部注記だらけになって信号が薄まる"
        );
        assert_eq!(
            stagnation_note(&pending_entry(3, "2026-07-15T09:00:00+00:00")).as_deref(),
            Some("3 回連続、初回 2026-07-15"),
            "回数だけでなく初回時刻を必ず添える（回数は実行回数なので連打で膨らむ）"
        );
    }

    #[tokio::test]
    async fn observations_accumulate_stagnation() {
        let db = mem_db().await;
        let obs = vec![observation("id-1", "foo", ask("未コミットの変更が 1 件"))];

        let pending =
            record_farewell_observations(Some(&db), "/tmp/proj", &obs, "2026-07-15T00:00:00+00:00")
                .await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].streak, 1);
        assert_eq!(pending[0].first_seen_at, "2026-07-15T00:00:00+00:00");

        let pending =
            record_farewell_observations(Some(&db), "/tmp/proj", &obs, "2026-07-16T00:00:00+00:00")
                .await;
        assert_eq!(pending.len(), 1, "行は増えない（連続は 1 行に畳む）");
        assert_eq!(pending[0].streak, 2);
        assert_eq!(
            pending[0].first_seen_at, "2026-07-15T00:00:00+00:00",
            "初回時刻は動かない"
        );
        assert_eq!(pending[0].last_seen_at, "2026-07-16T00:00:00+00:00");

        let keep = vec![observation(
            "id-1",
            "foo",
            FarewellVerdict::Keep {
                reason: "未 merge の commit が 2 件ある".to_string(),
            },
        )];
        let pending = record_farewell_observations(
            Some(&db),
            "/tmp/proj",
            &keep,
            "2026-07-17T00:00:00+00:00",
        )
        .await;
        assert!(pending.is_empty(), "解消した滞留は滞留一覧に出ない");
        let history = farewell_history(Some(&db), "/tmp/proj", 0).await;
        assert_eq!(history.len(), 1, "行は履歴として残る");
        assert!(!history[0].ongoing);
        assert_eq!(history[0].streak, 2);

        let pending =
            record_farewell_observations(Some(&db), "/tmp/proj", &obs, "2026-07-20T00:00:00+00:00")
                .await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].streak, 1, "解消を挟んだら連続ではない");
        assert_eq!(pending[0].first_seen_at, "2026-07-20T00:00:00+00:00");
    }

    #[tokio::test]
    async fn rename_keeps_history_in_place() {
        let db = mem_db().await;
        record_farewell_observations(
            Some(&db),
            "/tmp/proj",
            &[observation("id-1", "old-name", ask("未コミットの変更"))],
            "2026-07-15T00:00:00+00:00",
        )
        .await;

        let pending = record_farewell_observations(
            Some(&db),
            "/tmp/proj",
            &[observation("id-1", "new-name", ask("未コミットの変更"))],
            "2026-07-16T00:00:00+00:00",
        )
        .await;

        assert_eq!(pending.len(), 1, "rename しても行は分裂しない");
        assert_eq!(pending[0].streak, 2, "滞留は id で繋がる");
        assert_eq!(
            pending[0].lane_name, "old-name",
            "名前は記録時点のスナップショット（履歴は rename で動かない）"
        );
    }

    #[tokio::test]
    async fn recreated_lane_does_not_inherit_history() {
        let db = mem_db().await;
        for now in [
            "2026-07-15T00:00:00+00:00",
            "2026-07-16T00:00:00+00:00",
            "2026-07-17T00:00:00+00:00",
        ] {
            record_farewell_observations(
                Some(&db),
                "/tmp/proj",
                &[observation("id-old", "foo", ask("未コミットの変更"))],
                now,
            )
            .await;
        }
        record_farewell_reclaimed(
            Some(&db),
            "/tmp/proj",
            &[observation(
                "id-old",
                "foo",
                FarewellVerdict::Reclaim {
                    reason: "merge 済みで作業残なし".to_string(),
                },
            )],
            "2026-07-18T00:00:00+00:00",
        )
        .await;

        let pending = record_farewell_observations(
            Some(&db),
            "/tmp/proj",
            &[observation("id-new", "foo", ask("未コミットの変更"))],
            "2026-07-19T00:00:00+00:00",
        )
        .await;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].lane_id, "id-new");
        assert_eq!(
            pending[0].streak, 1,
            "作り直した lane は前の滞留を引き継がない"
        );

        let history = farewell_history(Some(&db), "/tmp/proj", 0).await;
        let reclaimed: Vec<_> = history
            .iter()
            .filter(|e| e.kind == FarewellKind::Reclaimed)
            .collect();
        assert_eq!(reclaimed.len(), 1, "見送りは 1 件記録されている");
        assert_eq!(reclaimed[0].lane_id, "id-old");
        assert!(
            history
                .iter()
                .all(|e| e.kind != FarewellKind::Pending || !e.ongoing || e.lane_id == "id-new"),
            "旧 lane の滞留は見送りで閉じている: {history:?}"
        );
    }

    #[tokio::test]
    async fn lane_without_stable_id_is_not_recorded() {
        let db = mem_db().await;
        let pending = record_farewell_observations(
            Some(&db),
            "/tmp/proj",
            &[observation("", "legacy", ask("未コミットの変更"))],
            "2026-07-15T00:00:00+00:00",
        )
        .await;
        assert!(pending.is_empty());
        assert!(farewell_history(Some(&db), "/tmp/proj", 0).await.is_empty());
    }

    #[tokio::test]
    async fn farewell_rows_share_the_normalized_row_key() {
        let db = mem_db().await;
        let dir = std::env::temp_dir().join(format!("vp-ledger-farewell-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let canonical = dir.to_string_lossy().to_string();
        let quirky = format!("{canonical}/.");

        record_farewell_observations(
            Some(&db),
            &quirky,
            &[observation("id-1", "foo", ask("未コミットの変更"))],
            "2026-07-15T00:00:00+00:00",
        )
        .await;
        let history = farewell_history(Some(&db), &canonical, 0).await;
        assert_eq!(history.len(), 1, "path の形が違っても同じ行を読む");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn missing_db_is_a_noop() {
        let obs = [observation("id-1", "foo", ask("dirty"))];
        assert!(
            record_farewell_observations(None, "/tmp/proj", &obs, "2026-07-15")
                .await
                .is_empty()
        );
        assert_eq!(
            record_farewell_reclaimed(None, "/tmp/proj", &obs, "2026-07-15").await,
            0
        );
        assert!(farewell_history(None, "/tmp/proj", 0).await.is_empty());
    }

    #[test]
    fn history_line_shows_kind_and_snapshot_name() {
        let reclaimed = FarewellEntry {
            lane_id: "id-1".to_string(),
            lane_name: "old-feat".to_string(),
            kind: FarewellKind::Reclaimed,
            reason: "merge 済みで作業残なし".to_string(),
            streak: 1,
            first_seen_at: "2026-07-18T03:00:00+00:00".to_string(),
            last_seen_at: "2026-07-18T03:00:00+00:00".to_string(),
            ongoing: false,
        };
        let line = format_history_line(&reclaimed);
        assert!(line.starts_with("2026-07-18"), "日付が先頭: {line}");
        assert!(line.contains("見送り"), "種別が出る: {line}");
        assert!(
            line.contains("old-feat"),
            "記録時点の名前が出る（今の名前ではない）: {line}"
        );

        let mut pending = pending_entry(3, "2026-07-15T00:00:00+00:00");
        pending.last_seen_at = "2026-07-21T00:00:00+00:00".to_string();
        let line = format_history_line(&pending);
        assert!(line.contains("判断待ち"), "{line}");
        assert!(line.contains("3 回連続、初回 2026-07-15"), "{line}");
    }

    #[test]
    fn observation_serde_shape() {
        let obs = observation("id-1", "foo", ask("未コミットの変更が 1 件"));
        let json = serde_json::to_value(&obs).unwrap();
        assert_eq!(json["lane_id"], "id-1");
        assert_eq!(json["lane_name"], "foo");
        assert_eq!(json["verdict"], "ask_human");
        assert_eq!(json["reason"], "未コミットの変更が 1 件");
        assert_eq!(
            serde_json::from_value::<FarewellObservation>(json).unwrap(),
            obs,
            "往復する（daemon 側で観測を読み戻せる）"
        );
    }
}
