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

/// 背景 poll の連続失敗がこの回数に達したら、取得済み cache があっても error を表に出す。
/// 30 秒 tick なので約 1 分半落ち続けたら「本当に落ちている」と見なす。
const POLL_FAILURES_BEFORE_ERROR: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshKind {
    /// 手動リロード。失敗はその場でユーザーに見せる。
    Explicit,
    /// 30 秒の背景 poll。取得済み cache があれば単発の失敗は据え置く。
    Background,
}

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
    // 中身は背景 poll の連続失敗数。gate を握った者だけが数えられるように同居させる。
    gate: Arc<tokio::sync::Mutex<u32>>,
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

    fn settle(
        &self,
        streak: &mut u32,
        kind: RefreshKind,
        scope: Option<&str>,
        mut next: ActionsSnapshot,
        result: &Result<()>,
    ) {
        let Err(error) = result else {
            *streak = 0;
            self.replace(next);
            return;
        };
        if kind == RefreshKind::Background {
            *streak = streak.saturating_add(1);
            let current = self.get();
            // 取得済み cache = 同じアカウントで一度でも一覧を置いた snapshot（未ログインの空は除く）。
            // scope が未確定（None）の失敗は、別アカウントへの切替を隠しうるので据え置かない。
            let cached = current.rev != 0
                && !current.scope.is_empty()
                && scope == Some(current.scope.as_str());
            let held = cached && *streak < POLL_FAILURES_BEFORE_ERROR;
            // 落ち続けている間、この要約の warn は 30 秒ごとに積まない（endpoint ごとの warn は Api::json 側）。
            if *streak <= POLL_FAILURES_BEFORE_ERROR {
                let n = POLL_FAILURES_BEFORE_ERROR;
                let action = if held {
                    "cache 据え置き"
                } else {
                    "表示に出す"
                };
                tracing::warn!(
                    "ACTIONS の背景取得に失敗（{action} {}/{n}）: {error:#}",
                    *streak
                );
            } else {
                tracing::debug!("ACTIONS の背景取得に失敗（{} 回連続）: {error:#}", *streak);
            }
            if held {
                return;
            }
        }
        next.error = error.to_string();
        self.replace(next);
    }

    pub async fn refresh(&self) -> Result<()> {
        self.refresh_as(RefreshKind::Explicit).await
    }

    pub async fn poll_refresh(&self) -> Result<()> {
        self.refresh_as(RefreshKind::Background).await
    }

    // 全ての結果を settle 一箇所に通す（成功時の連続失敗リセットを取りこぼさない）。
    async fn refresh_as(&self, kind: RefreshKind) -> Result<()> {
        let mut streak = self.gate.lock().await;
        let api = match authenticated_api().await {
            Ok(Some(api)) => api,
            Ok(None) => {
                self.settle(&mut streak, kind, None, ActionsSnapshot::default(), &Ok(()));
                return Ok(());
            }
            Err(error) => {
                // scope を確かめる前の失敗なので、別アカウントへの切替を隠さないよう scope は渡さない。
                let result = Err(error);
                self.settle(&mut streak, kind, None, self.get(), &result);
                return result;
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
        self.settle(&mut streak, kind, Some(&api.scope), next, &result);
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
            // refresh_token は生きているので未ログイン扱い（空の一覧で上書き）にしない。失敗として返し、
            // 一覧は残したまま error だけ出す（scope 未確定の失敗なので背景 poll の据え置きには乗らない）。
            // 次の取得で再試行される。
            crate::commands::auth::CredentialState::RefreshDeferred => {
                anyhow::bail!(
                    "creo credential の refresh に一時的に失敗しました（次の取得で再試行）"
                );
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

/// Creo REST を叩く認証済みの接続（Board の Creorize 用。ACTIONS の journal / label には関わらない）。
pub(crate) struct CreoSession {
    pub base: String,
    pub token: String,
    pub client: reqwest::Client,
}

/// 未ログイン・巻き直し不能な失効は `Ok(None)`。refresh の一時失敗は Err（ACTIONS と同じ判定）。
pub(crate) async fn authenticated_session() -> Result<Option<CreoSession>> {
    Ok(authenticated_api().await?.map(|api| CreoSession {
        base: api.base,
        token: api.token,
        client: api.client,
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

    // gate の中身（連続失敗数）を test 側で持って settle を直接駆動する。
    struct Poll {
        cache: CreoActionsCache,
        streak: u32,
    }

    impl Poll {
        fn ok(&mut self, scope: Option<&str>, next: ActionsSnapshot) {
            self.cache.settle(
                &mut self.streak,
                RefreshKind::Background,
                scope,
                next,
                &Ok(()),
            );
        }

        fn fail(&mut self, kind: RefreshKind, scope: Option<&str>, next: ActionsSnapshot) {
            let result = Err(anyhow::anyhow!(
                "Creo が HTTP 500 Internal Server Error を返しました（/api/labels）"
            ));
            self.cache
                .settle(&mut self.streak, kind, scope, next, &result);
        }

        fn get(&self) -> ActionsSnapshot {
            self.cache.get()
        }
    }

    fn fetched(scope: &str) -> Poll {
        let mut poll = Poll {
            cache: CreoActionsCache::new(),
            streak: 0,
        };
        poll.ok(
            Some(scope),
            ActionsSnapshot {
                items: vec![act("mem_1", "nexts")],
                scope: scope.into(),
                ..Default::default()
            },
        );
        poll
    }

    const A: Option<&str> = Some("account-a");

    #[test]
    fn background_failure_keeps_fetched_cache_until_it_keeps_failing() {
        let mut poll = fetched("account-a");
        let before = poll.get();
        assert_eq!(before.rev, 1);
        for _ in 1..POLL_FAILURES_BEFORE_ERROR {
            // 途中まで書きかけた next（atlases だけ空になった等）も cache に漏らさない。
            let partial = ActionsSnapshot {
                items: Vec::new(),
                ..poll.get()
            };
            poll.fail(RefreshKind::Background, A, partial);
            assert_eq!(
                poll.get(),
                before,
                "単発の失敗は据え置き（rev も動かさない）"
            );
        }
        poll.fail(RefreshKind::Background, A, poll.get());
        let shown = poll.get();
        assert!(shown.error.contains("/api/labels"), "{}", shown.error);
        assert_eq!(shown.rev, 2, "落ち続けたら表に出す");
        assert_eq!(
            shown.items, before.items,
            "見せるのは error だけで一覧は残す"
        );
    }

    #[test]
    fn any_success_resets_the_failure_streak() {
        let mut poll = fetched("account-a");
        for _ in 1..POLL_FAILURES_BEFORE_ERROR {
            poll.fail(RefreshKind::Background, A, poll.get());
        }
        poll.ok(A, poll.get());
        for _ in 1..POLL_FAILURES_BEFORE_ERROR {
            poll.fail(RefreshKind::Background, A, poll.get());
        }
        assert!(poll.get().error.is_empty(), "成功を挟んだら数え直す");

        poll.ok(None, ActionsSnapshot::default());
        assert_eq!(poll.streak, 0, "未ログインの成功（Ok(None)）でも数え直す");
    }

    #[test]
    fn explicit_failure_is_shown_even_with_fetched_cache() {
        let mut poll = fetched("account-a");
        poll.fail(RefreshKind::Explicit, A, poll.get());
        assert!(!poll.get().error.is_empty());
        assert_eq!(poll.get().rev, 2);
    }

    #[test]
    fn background_failure_without_fetched_cache_is_shown() {
        let mut first = Poll {
            cache: CreoActionsCache::new(),
            streak: 0,
        };
        let empty_a = ActionsSnapshot {
            scope: "account-a".into(),
            ..Default::default()
        };
        first.fail(RefreshKind::Background, A, empty_a);
        assert!(!first.get().error.is_empty(), "初回取得の失敗は隠さない");

        let mut switched = fetched("account-a");
        let empty_b = ActionsSnapshot {
            scope: "account-b".into(),
            ..Default::default()
        };
        switched.fail(RefreshKind::Background, Some("account-b"), empty_b);
        let shown = switched.get();
        assert_eq!(shown.scope, "account-b");
        assert!(
            !shown.error.is_empty(),
            "アカウント切替直後の失敗も隠さない"
        );

        let mut logged_out = Poll {
            cache: CreoActionsCache::new(),
            streak: 0,
        };
        logged_out.ok(None, ActionsSnapshot::default());
        logged_out.fail(
            RefreshKind::Background,
            Some(""),
            ActionsSnapshot::default(),
        );
        assert!(
            !logged_out.get().error.is_empty(),
            "未ログインの空 snapshot は取得済み cache ではない"
        );
    }

    #[test]
    fn background_failure_before_scope_is_known_is_shown() {
        // credential の読み書きや scope の解決で落ちた等、どのアカウントか確かめられていない失敗は据え置かない。
        let mut poll = fetched("account-a");
        poll.fail(RefreshKind::Background, None, poll.get());
        assert!(!poll.get().error.is_empty());
    }

    // refresh_token が生きているのに refresh が一時的に落ちたとき、未ログイン（Ok(None) = 空の一覧で上書き）に
    // 化けない。/api/health はこの間も creo: "valid" を返すので、空一覧は「本当に 0 件」と誤表示される。
    #[tokio::test]
    async fn deferred_refresh_is_a_failure_not_a_logout() {
        use crate::commands::auth::refresh_tests as rt;
        let _g = crate::commands::auth::tests::env_guard_async().await;
        let endpoint = rt::mock_token_endpoint(503, "").await;
        let _env = rt::RefreshEnv::new(&endpoint.url);
        // SAFETY: ENV_LOCK 保持中。
        unsafe {
            std::env::remove_var("VP_CREO_AUDIENCE");
        }
        crate::commands::auth::save_credentials_for(
            crate::commands::auth::DEFAULT_CREO_AUDIENCE,
            &rt::expired_creds("creo-old", Some("rt-creo")),
        )
        .expect("seed");

        let got = authenticated_api().await;
        assert!(
            got.is_err(),
            "一時的な refresh 失敗は Err（一覧を残して error を出す）で、Ok(None) ではない"
        );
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
