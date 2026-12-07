use anyhow::{Context, Result};
use std::sync::Arc;
use std::time::Duration;

#[path = "actions_api.rs"]
mod api;

pub const DEFAULT_CREO_URL: &str = "https://app.creo-memories.in";

pub const ACTIONS_TAG: &str = "vp-actions";

const FETCH_LIMIT: u32 = 100;

/// 外部 HTTP なので短めに切る（daemon の他の仕事を待たせない）。
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

const REFRESH_SKEW_SECS: u64 = 60;

pub fn creo_base_url() -> String {
    let raw = std::env::var("VP_CREO_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_CREO_URL.to_string());
    raw.trim_end_matches('/').to_string()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CreoAction {
    pub id: String,
    #[serde(default)]
    pub atlas_id: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub locked: Option<bool>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub text: String,
    // webview の done は optional なので、未操作の行には key 自体が無い。
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub bucket: String,
    #[serde(default)]
    pub order: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActionsSnapshot {
    pub rev: u32,
    pub items: Vec<CreoAction>,
    pub atlases: Vec<CreoAtlas>,
    pub sidebar_settings: serde_json::Value,
    pub sidebar_error: String,
    pub scope: String,
    pub error: String,
    pub imported: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CreoAtlas {
    pub id: String,
    pub name: String,
    pub path: String,
    pub writable: bool,
    #[serde(default, rename = "parentId")]
    pub parent_id: Option<String>,
    #[serde(default, rename = "isApps")]
    pub is_apps: bool,
    #[serde(default, rename = "createdAt")]
    pub created_at: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub owner: Option<String>,
}

// poll と save の往復を直列化しないと、古い一覧で書き込み結果を上書きしてしまう。
#[derive(Clone, Default)]
pub struct CreoActionsCache {
    snapshot: Arc<std::sync::RwLock<ActionsSnapshot>>,
    gate: Arc<tokio::sync::Mutex<()>>,
}

impl CreoActionsCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, items: Vec<CreoAction>) -> bool {
        let mut g = self.snapshot.write().unwrap_or_else(|e| e.into_inner());
        if g.items == items {
            return false;
        }
        g.items = items;
        // ⚠️ `0` は「未取得」の意味を持たせてあるので、一周しても 0 に戻さない。
        g.rev = match g.rev.wrapping_add(1) {
            0 => 1,
            n => n,
        };
        true
    }

    pub fn get(&self) -> ActionsSnapshot {
        self.snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn replace(&self, mut next: ActionsSnapshot) {
        let mut current = self.snapshot.write().unwrap_or_else(|e| e.into_inner());
        next.rev = current.rev;
        if current.rev != 0 && *current == next {
            return;
        }
        next.rev = current.rev.wrapping_add(1).max(1);
        *current = next;
    }

    fn for_account(&self, scope: &str) -> ActionsSnapshot {
        let current = self.get();
        if current.scope == scope {
            current
        } else {
            ActionsSnapshot {
                scope: scope.to_string(),
                ..Default::default()
            }
        }
    }

    pub async fn refresh(&self) -> Result<()> {
        let _gate = self.gate.lock().await;
        let api = match authenticated_api().await {
            Ok(Some(api)) => api,
            Ok(None) => {
                self.replace(ActionsSnapshot::default());
                return Ok(());
            }
            Err(error) => {
                let mut next = self.get();
                next.error = error.to_string();
                self.replace(next);
                return Err(error);
            }
        };
        let mut next = self.for_account(&api.scope);
        let result: Result<()> = async {
            let view = api.view().await?;
            next.atlases = view.atlases;
            next.sidebar_settings = view.sidebar_settings;
            next.sidebar_error = view.sidebar_error;
            let (items, error) = api
                .flush(&ActionsWrite::default(), &view.items, &api.journal_dir())
                .await?;
            next.items = items;
            next.error = error;
            let imported = api.imported(&api.journal_dir())?;
            if imported && !next.imported && next.error.is_empty() {
                next.items = api.read().await?;
            }
            next.imported = imported;
            Ok(())
        }
        .await;
        if let Err(error) = &result {
            next.error = error.to_string();
        }
        self.replace(next);
        result
    }

    pub async fn save(&self, write: &ActionsWrite) -> Result<bool> {
        let _gate = self.gate.lock().await;
        let Some(api) = authenticated_api().await? else {
            self.replace(ActionsSnapshot {
                error: "Creo にログインしてください".into(),
                ..Default::default()
            });
            return Ok(false);
        };
        let mut next = self.for_account(&api.scope);
        let result = api.flush(write, &next.items, &api.journal_dir()).await;
        match result {
            Ok((items, error)) => {
                next.items = items;
                next.error = error;
                match api.imported(&api.journal_dir()) {
                    Ok(imported) => {
                        if imported && !next.imported && next.error.is_empty() {
                            match api.read().await {
                                Ok(items) => next.items = items,
                                Err(error) => next.error = error.to_string(),
                            }
                        }
                        next.imported = imported;
                    }
                    Err(error) => next.error = error.to_string(),
                }
                self.replace(next);
                Ok(true)
            }
            Err(error) => {
                next.error = error.to_string();
                self.replace(next);
                Err(error)
            }
        }
    }
}

#[derive(Debug, serde::Deserialize)]
struct ListResponse {
    #[serde(default)]
    memories: Vec<CreoMemory>,
}

#[derive(Debug, serde::Deserialize)]
struct CreoMemory {
    #[serde(default)]
    id: String,
    #[serde(default, alias = "atlasId")]
    atlas_id: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    locked_at: Option<String>,
    #[serde(default)]
    content: String,
    #[serde(default)]
    status: Option<String>,
    /// creo の `metadata` は FLEXIBLE object なので、形を決めつけず `Value` で受ける。
    #[serde(default)]
    metadata: Option<serde_json::Value>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct VpMeta {
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    bucket: String,
    #[serde(default)]
    order: String,
}

impl CreoMemory {
    fn into_action(self) -> Option<CreoAction> {
        if self.id.is_empty() {
            return None;
        }
        let vp = self
            .metadata
            .as_ref()
            .and_then(|m| m.get("vp"))
            .cloned()
            .and_then(|v| serde_json::from_value::<VpMeta>(v).ok())
            .unwrap_or_default();
        Some(CreoAction {
            id: self.id,
            atlas_id: self.atlas_id.map(|id| api::canonical_atlas_id(&id)),
            kind: self.kind,
            locked: self.locked_at.map(|_| true),
            client_id: vp.client_id,
            text: self.content,
            done: self.status.as_deref() == Some("done"),
            bucket: vp.bucket,
            order: vp.order,
        })
    }
}

fn parse_actions(body: &str) -> Result<Vec<CreoAction>> {
    let resp: ListResponse =
        serde_json::from_str(body).context("creo /api/memories の JSON を parse できません")?;
    let items: Vec<CreoAction> = resp
        .memories
        .into_iter()
        .filter_map(|m| m.into_action())
        .collect();
    Ok(items)
}

static WAS_UNRECOVERABLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub async fn fetch_actions() -> Result<Option<Vec<CreoAction>>> {
    match authenticated_api().await? {
        Some(api) => Ok(Some(api.read().await?)),
        None => Ok(None),
    }
}

async fn authenticated_api() -> Result<Option<api::Api>> {
    use std::sync::atomic::Ordering;
    let audience = crate::commands::auth::creo_audience();
    let creds =
        match crate::commands::auth::credentials_refreshed_if_needed(&audience, REFRESH_SKEW_SECS)
            .await?
        {
            crate::commands::auth::CredentialState::Valid(c) => {
                WAS_UNRECOVERABLE.store(false, Ordering::Relaxed);
                c
            }
            crate::commands::auth::CredentialState::ExpiredUnrecoverable => {
                if !WAS_UNRECOVERABLE.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        "creo credential が失効していて巻き直せません — ポーリングを停止します\
                    （`vp auth login` で自動再開）"
                    );
                }
                return Ok(None);
            }
            crate::commands::auth::CredentialState::Absent => return Ok(None),
        };

    let base = creo_base_url();
    let scope = api::account_scope(&base, &creds.access_token)?;
    let client = reqwest::Client::builder().timeout(FETCH_TIMEOUT).build()?;
    Ok(Some(api::Api {
        base,
        scope,
        token: creds.access_token,
        client,
    }))
}

// 未到着の push で一覧が部分的な場合があるため、不在を削除の意図とみなさない。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ActionsWrite {
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub import_legacy: bool,
    #[serde(default)]
    pub items: Vec<CreoAction>,
    #[serde(default)]
    pub removed: Vec<String>,
}

fn is_local_id(id: &str) -> bool {
    id.starts_with("act-")
}

// metadata は top-level だけの shallow merge なので、vp 内の保持したい値はすべて送る。
fn vp_metadata(item: &CreoAction) -> serde_json::Value {
    let mut value = serde_json::json!({ "vp": { "bucket": item.bucket, "order": item.order } });
    if let Some(client_id) = &item.client_id {
        value["vp"]["client_id"] = serde_json::json!(client_id);
    }
    value
}

fn status_for(item: &CreoAction) -> Option<&'static str> {
    if item.kind.as_deref() == Some("todo") {
        return Some(if item.done { "done" } else { "active" });
    }
    if item.atlas_id.is_some() && item.kind.as_deref() != Some("todo") {
        return None;
    }
    if item.done {
        return Some("done");
    }
    match item.bucket.as_str() {
        "currents" | "nexts" | "waits" | "todos" => Some("active"),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WritePlan {
    KeepLocal,
    Create,
    Unchanged,
    Update,
}

fn plan_write(item: &CreoAction, prev: Option<&CreoAction>) -> WritePlan {
    if is_local_id(&item.id) {
        return if item.text.trim().is_empty() {
            WritePlan::KeepLocal
        } else {
            WritePlan::Create
        };
    }
    if prev.is_some_and(|p| p == item) {
        WritePlan::Unchanged
    } else {
        WritePlan::Update
    }
}

pub async fn save_actions(
    write: &ActionsWrite,
    prev: &[CreoAction],
) -> Result<Option<Vec<CreoAction>>> {
    let Some(api) = authenticated_api().await? else {
        return Ok(None);
    };
    let (items, error) = api.flush(write, prev, &api.journal_dir()).await?;
    anyhow::ensure!(error.is_empty(), "{error}");
    Ok(Some(items))
}

#[cfg(test)]
async fn create_action(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    item: &CreoAction,
) -> Result<CreoAction> {
    anyhow::ensure!(
        item.atlas_id.as_deref().is_some_and(|s| !s.is_empty()),
        "保存先 Atlas を選択してください"
    );
    let api = api::Api {
        base: base.into(),
        token: token.into(),
        scope: api::account_scope(base, token)?,
        client: client.clone(),
    };
    api.capture(item, &api.journal_dir().join("test-only.json"))
        .await
}

fn adopt_local_intent(created: CreoAction, item: &CreoAction) -> CreoAction {
    CreoAction {
        id: created.id,
        ..item.clone()
    }
}

// tags は配列ごと置換されるため、送ると Creo 側で付けた別の tag を消してしまう。
async fn update_action(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    item: &CreoAction,
) -> Result<()> {
    let mut body = serde_json::json!({
        "content": item.text,
        "metadata": vp_metadata(item),
    });
    if let Some(status) = status_for(item) {
        body["status"] = serde_json::Value::String(status.to_string());
    }
    let resp = client
        .put(format!("{base}/api/memories/{}", item.id))
        .header("authorization", format!("Bearer {token}"))
        .json(&body)
        .send()
        .await
        .context("creo への PUT に失敗")?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        anyhow::bail!("creo PUT が {status} を返しました: {text}");
    }
    Ok(())
}

async fn delete_action(client: &reqwest::Client, base: &str, token: &str, id: &str) -> Result<()> {
    let resp = client
        .delete(format!("{base}/api/memories/{id}?confirm=true"))
        .header("authorization", format!("Bearer {token}"))
        .send()
        .await
        .context("creo への DELETE に失敗")?;
    let status = resp.status();
    if status.is_success() || status == reqwest::StatusCode::NOT_FOUND {
        return Ok(());
    }
    let text = resp.text().await.unwrap_or_default();
    anyhow::bail!("creo DELETE が {status} を返しました: {text}");
}

// webview の一覧は部分的な場合があるため、書き込み結果で cache 全体を置き換えない。
#[cfg(test)]
fn merge_saved(
    saved: Vec<CreoAction>,
    write: &ActionsWrite,
    prev: &[CreoAction],
) -> Vec<CreoAction> {
    let sent: std::collections::HashSet<&str> = write.items.iter().map(|a| a.id.as_str()).collect();
    let removed: std::collections::HashSet<&str> =
        write.removed.iter().map(String::as_str).collect();
    let mut out = saved;
    out.extend(
        prev.iter()
            .filter(|a| !sent.contains(a.id.as_str()) && !removed.contains(a.id.as_str()))
            .cloned(),
    );
    out
}

pub fn merge_fetched(fetched: Vec<CreoAction>, cached: &[CreoAction]) -> Vec<CreoAction> {
    let mut out = fetched;
    out.extend(cached.iter().filter(|a| is_local_id(&a.id)).cloned());
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn actions_atlas_identity_is_consistent_across_rest_representations() {
        let items = parse_actions(r#"{"memories":[{"id":"mem-a","atlasId":"atl_1CXK2Q8WPAUUueD7jdRJCt","content":"memo"}],"total":1}"#).unwrap();
        assert_eq!(
            items[0].atlas_id.as_deref(),
            Some("019bdc73-aace-766c-8064-f43e2a8cfcd5")
        );
    }
    #[test]
    fn rest_response_keeps_camel_case_atlas() {
        let items = parse_actions(
            r#"{"memories":[{"id":"mem-a","atlasId":"atl-a","content":"memo"}],"total":1}"#,
        )
        .unwrap();
        assert_eq!(items[0].atlas_id.as_deref(), Some("atl-a"));
    }

    #[tokio::test]
    async fn capture_requires_atlas_before_http() {
        let item = CreoAction {
            id: "act-a".into(),
            text: "memo".into(),
            ..Default::default()
        };
        let err = create_action(&reqwest::Client::new(), "invalid-url", "fake-token", &item)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Atlas"), "{err}");
    }
    #[test]
    fn atlas_capture_does_not_infer_kind_from_bucket() {
        let mut item = CreoAction {
            id: "act-capture".into(),
            atlas_id: Some("atlas-personal".into()),
            bucket: "todos".into(),
            ..Default::default()
        };
        assert_eq!(status_for(&item), None);
        item.kind = Some("idea".into());
        item.done = true;
        assert_eq!(status_for(&item), None);
        item.kind = Some("todo".into());
        assert_eq!(status_for(&item), Some("done"));
        item.bucket = "ideas".into();
        item.done = false;
        assert_eq!(status_for(&item), Some("active"));
    }

    #[test]
    fn capture_receipt_survives_metadata_roundtrip() {
        let item = CreoAction {
            client_id: Some("act-capture".into()),
            ..Default::default()
        };
        assert_eq!(vp_metadata(&item)["vp"]["client_id"], "act-capture");
    }
    use super::*;

    #[test]
    fn capture_keeps_atlas_kind_and_lock() {
        let items = parse_actions(
            r#"{"total":1,"memories":[{
            "id":"mem-note","content":"思いつき","atlas_id":"atlas-personal",
            "kind":"idea","locked_at":"2026-09-14T00:00:00Z",
            "metadata":{"vp":{"bucket":"ideas","order":"a"}}
        }]}"#,
        )
        .unwrap();
        let item = serde_json::to_value(&items[0]).unwrap();
        assert_eq!(item["atlas_id"], "atlas-personal");
        assert_eq!(item["kind"], "idea");
        assert_eq!(item["locked"], true);
    }

    fn act(id: &str, bucket: &str) -> CreoAction {
        CreoAction {
            id: id.to_string(),
            text: "x".to_string(),
            done: false,
            bucket: bucket.to_string(),
            order: "a".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn maps_memory_to_action() {
        let body = r#"{
            "page": 1, "limit": 100, "total": 1,
            "memories": [{
                "id": "mem_abc",
                "content": "doc 56 設定画面\n\n- [ ] 永続先を決める",
                "status": "active",
                "tags": ["vp-actions"],
                "metadata": { "priority": "medium", "vp": { "bucket": "nexts", "order": "0|hzzzzz:" } }
            }]
        }"#;
        let items = parse_actions(body).expect("parse");
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0],
            CreoAction {
                id: "mem_abc".to_string(),
                text: "doc 56 設定画面\n\n- [ ] 永続先を決める".to_string(),
                done: false,
                bucket: "nexts".to_string(),
                order: "0|hzzzzz:".to_string(),
                ..Default::default()
            }
        );
    }

    #[test]
    fn done_is_only_status_done() {
        let body = r#"{"total":3,"memories":[
            {"id":"a","content":"x","status":"done"},
            {"id":"b","content":"y","status":"active"},
            {"id":"c","content":"z"}
        ]}"#;
        let items = parse_actions(body).expect("parse");
        assert_eq!(
            items.iter().map(|i| i.done).collect::<Vec<_>>(),
            vec![true, false, false]
        );
    }

    #[test]
    fn hand_tagged_memory_survives_without_vp_metadata() {
        let body = r#"{"total":2,"memories":[
            {"id":"a","content":"手で引き取った","metadata":{"priority":"high"}},
            {"id":"b","content":"metadata ごと無い"}
        ]}"#;
        let items = parse_actions(body).expect("parse");
        assert_eq!(items.len(), 2);
        assert!(
            items
                .iter()
                .all(|i| i.bucket.is_empty() && i.order.is_empty())
        );
    }

    #[test]
    fn malformed_vp_metadata_falls_back_to_empty() {
        let body = r#"{"total":2,"memories":[
            {"id":"a","content":"x","metadata":{"vp":"actions"}},
            {"id":"b","content":"y","metadata":{"vp":{"bucket":42}}}
        ]}"#;
        let items = parse_actions(body).expect("parse");
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|i| i.bucket.is_empty()));
    }

    #[test]
    fn drops_memories_without_id() {
        let body = r#"{"total":2,"memories":[{"id":"","content":"x"},{"id":"ok","content":"y"}]}"#;
        let items = parse_actions(body).expect("parse");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, "ok");
    }

    #[test]
    fn rev_advances_only_on_change() {
        let cache = CreoActionsCache::new();
        assert_eq!(cache.get().rev, 0, "未取得は 0");

        let one = vec![CreoAction {
            id: "a".into(),
            text: "x".into(),
            done: false,
            bucket: "nexts".into(),
            order: "a".into(),
            ..Default::default()
        }];
        assert!(cache.set(one.clone()), "初回は変化");
        assert_eq!(cache.get().rev, 1);

        assert!(!cache.set(one.clone()), "同じ内容では動かない");
        assert_eq!(cache.get().rev, 1);

        let mut two = one.clone();
        two[0].text = "y".into();
        assert!(cache.set(two), "text の変化を拾う");
        assert_eq!(cache.get().rev, 2);

        assert!(cache.set(Vec::new()));
        assert_eq!(cache.get().rev, 3);
        assert!(cache.get().items.is_empty());
    }

    #[test]
    fn status_mapping_follows_bucket() {
        assert_eq!(status_for(&act("m", "nexts")), Some("active"));
        assert_eq!(status_for(&act("m", "currents")), Some("active"));
        assert_eq!(status_for(&act("m", "waits")), Some("active"));
        assert_eq!(status_for(&act("m", "todos")), Some("active"));
        assert_eq!(status_for(&act("m", "ideas")), None);
        assert_eq!(status_for(&act("m", "events")), None);
        assert_eq!(status_for(&act("m", "")), None);
        let mut d = act("m", "ideas");
        d.done = true;
        assert_eq!(status_for(&d), Some("done"));
    }

    #[test]
    fn only_vp_minted_ids_count_as_local() {
        assert!(is_local_id("act-018f-abcd"));
        assert!(!is_local_id("mem_1CdcG8k8LM4Ye18meuQPw9"));
        assert!(!is_local_id("なにかの知らない形"));
        assert!(!is_local_id(""));
    }

    #[test]
    fn vp_metadata_carries_bucket_and_order() {
        let meta = vp_metadata(&act("m", "waits"));
        assert_eq!(meta["vp"]["bucket"], "waits");
        assert_eq!(meta["vp"]["order"], "a");
        assert_eq!(meta.as_object().map(|o| o.len()), Some(1));
    }

    #[test]
    fn merge_keeps_unsaved_local_items() {
        let cached = vec![act("mem_1", "nexts"), act("act-new", "ideas")];
        let fetched = vec![act("mem_1", "nexts")];
        let merged = merge_fetched(fetched, &cached);
        assert_eq!(
            merged.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            vec!["mem_1", "act-new"]
        );
    }

    #[test]
    fn empty_new_row_is_kept_local_not_dropped() {
        let empty = CreoAction {
            id: "act-new".into(),
            text: "   ".into(),
            done: false,
            bucket: "nexts".into(),
            order: "0|h:".into(),
            ..Default::default()
        };
        assert_eq!(plan_write(&empty, None), WritePlan::KeepLocal);

        let typed = CreoAction {
            text: "捕まえた".into(),
            ..empty.clone()
        };
        assert_eq!(plan_write(&typed, None), WritePlan::Create);
    }

    #[test]
    fn unchanged_remote_item_is_not_written() {
        let item = CreoAction {
            id: "mem_1".into(),
            text: "既存".into(),
            done: false,
            bucket: "todos".into(),
            order: "0|h:".into(),
            ..Default::default()
        };
        assert_eq!(plan_write(&item, Some(&item)), WritePlan::Unchanged);

        let edited = CreoAction {
            text: "書き換えた".into(),
            ..item.clone()
        };
        assert_eq!(plan_write(&edited, Some(&item)), WritePlan::Update);
        assert_eq!(plan_write(&item, None), WritePlan::Update);
    }

    #[test]
    fn created_action_keeps_local_intent() {
        let item = CreoAction {
            id: "act-1".into(),
            text: "捕まえた".into(),
            done: false,
            bucket: "nexts".into(),
            order: "0|h:".into(),
            ..Default::default()
        };
        let created = CreoAction {
            id: "mem_new".into(),
            text: String::new(),
            done: false,
            bucket: String::new(),
            order: String::new(),
            ..Default::default()
        };
        let adopted = adopt_local_intent(created, &item);
        assert_eq!(adopted.id, "mem_new", "id だけ creo のものを採る");
        assert_eq!(adopted.bucket, "nexts");
        assert_eq!(adopted.order, "0|h:");
        assert_eq!(adopted.text, "捕まえた");
        assert_eq!(status_for(&adopted), Some("active"));
    }

    #[test]
    fn merge_saved_keeps_items_the_webview_did_not_know_about() {
        let prev = vec![act("mem_1", "nexts"), act("mem_2", "nexts")];
        let write = ActionsWrite {
            items: vec![act("act-fresh", "ideas")],
            removed: Vec::new(),
            ..Default::default()
        };
        let merged = merge_saved(vec![act("mem_new", "ideas")], &write, &prev);
        assert_eq!(
            merged.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            vec!["mem_new", "mem_1", "mem_2"],
            "書いた分 + webview がまだ知らなかった分"
        );
    }

    #[test]
    fn merge_saved_drops_only_explicit_removals() {
        let prev = vec![act("mem_1", "nexts"), act("mem_2", "nexts")];
        let write = ActionsWrite {
            items: vec![act("mem_1", "nexts")],
            removed: vec!["mem_2".to_string()],
            ..Default::default()
        };
        let merged = merge_saved(vec![act("mem_1", "nexts")], &write, &prev);
        assert_eq!(
            merged.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
            vec!["mem_1"]
        );
    }

    #[test]
    fn merge_drops_remote_items_that_disappeared() {
        let cached = vec![act("mem_1", "nexts"), act("mem_2", "nexts")];
        let merged = merge_fetched(vec![act("mem_1", "nexts")], &cached);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].id, "mem_1");
    }

    #[test]
    fn base_url_env_override_trims_slash() {
        // ⚠️ env は process global。この test は他と共有 var を触らないので単独で足りる。
        unsafe {
            std::env::remove_var("VP_CREO_URL");
        }
        assert_eq!(creo_base_url(), DEFAULT_CREO_URL);
        unsafe {
            std::env::set_var("VP_CREO_URL", "http://127.0.0.1:8787/");
        }
        assert_eq!(creo_base_url(), "http://127.0.0.1:8787");
        unsafe {
            std::env::remove_var("VP_CREO_URL");
        }
    }
}

#[cfg(test)]
mod sidebar_live_test {
    #[tokio::test]
    #[ignore = "requires local Creo credentials and network"]
    async fn sidebar_settings_live_auth() {
        let api = super::authenticated_api()
            .await
            .unwrap()
            .expect("Creo login required");
        let response = api
            .client
            .get(format!("{}/api/app-settings/creo/sidebar", api.base))
            .bearer_auth(&api.token)
            .send()
            .await
            .unwrap();
        let status = response.status();
        println!("sidebar HTTP {status}");
        assert!(status.is_success());
        let value: serde_json::Value = response.json().await.unwrap();
        println!(
            "settings_null={} valid={} order_count={} hidden_count={}",
            value["settings"].is_null(),
            value["valid"].as_bool().unwrap_or(false),
            value["settings"]["order"]
                .as_object()
                .map_or(0, |v| v.len()),
            value["settings"]["hidden"]
                .as_array()
                .map_or(0, |v| v.len())
        );
        assert!(value.get("settings").is_some());
        assert!(value["valid"].is_boolean());
    }
}

#[cfg(test)]
mod atlas_contract_tests {
    #[test]
    fn catalog_wire_keeps_tree_fields() {
        let value = serde_json::json!({"id":"a","name":"A","path":"/A","writable":true,
            "parentId":"p","isApps":true,"createdAt":"2026-01-01","source":"shared","owner":"Owner"});
        let atlas: super::CreoAtlas = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(atlas).unwrap(), value);
    }
}
