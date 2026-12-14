use std::collections::HashMap;
use std::fs;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;

use vp_bokka::store::hex_lower;
use vp_bokka::{Bokka, BokkaEnv, BokkaError, CheckStatus, PFNET_CATALOG};

#[derive(Clone)]
struct MockFile {
    bytes: Vec<u8>,
    advertised_size: Option<u64>,
    advertised_sha256: Option<String>,
    is_lfs: bool,
}

#[derive(Clone, Default)]
struct MockRepo {
    commit_sha: String,
    gated_token: Option<String>,
    /// API メタデータ自体は 200 (gated: "manual") で返すが、ファイル取得時は token を要求する実 HF 挙動
    metadata_public_but_gated: bool,
    files: HashMap<String, MockFile>,
    extra_siblings: Vec<serde_json::Value>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RangeBehavior {
    Normal206,
    IgnoreRangeReturn200,
    Return416Once,
    BadContentRange206,
    MissingContentRange206,
}

struct MockState {
    repos: Mutex<HashMap<String, MockRepo>>,
    range_behavior: Mutex<RangeBehavior>,
    range_headers_seen: Mutex<Vec<String>>,
    returned_416_once: Mutex<bool>,
}

impl MockState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            repos: Mutex::new(HashMap::new()),
            range_behavior: Mutex::new(RangeBehavior::Normal206),
            range_headers_seen: Mutex::new(Vec::new()),
            returned_416_once: Mutex::new(false),
        })
    }

    fn set_repo(&self, key: &str, repo: MockRepo) {
        self.repos.lock().unwrap().insert(key.to_string(), repo);
    }

    fn set_range_behavior(&self, b: RangeBehavior) {
        *self.range_behavior.lock().unwrap() = b;
        *self.returned_416_once.lock().unwrap() = false;
    }
}

fn sha256_bytes(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex_lower(&h.finalize())
}

fn lfs_file(data: &[u8]) -> MockFile {
    MockFile {
        bytes: data.to_vec(),
        advertised_size: Some(data.len() as u64),
        advertised_sha256: Some(sha256_bytes(data)),
        is_lfs: true,
    }
}

fn plain_file(data: &[u8]) -> MockFile {
    MockFile {
        bytes: data.to_vec(),
        advertised_size: Some(data.len() as u64),
        advertised_sha256: None,
        is_lfs: false,
    }
}

fn check_auth(headers: &HeaderMap, required: Option<&str>) -> bool {
    let Some(req_tok) = required else {
        return true;
    };
    let expected = format!("Bearer {req_tok}");
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == expected)
}

async fn handle_model_api(
    State(state): State<Arc<MockState>>,
    AxumPath((org, model)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    handle_model_api_inner(state, &org, &model, "main", &headers)
}

async fn handle_model_api_rev(
    State(state): State<Arc<MockState>>,
    AxumPath((org, model, rev)): AxumPath<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    handle_model_api_inner(state, &org, &model, &rev, &headers)
}

fn handle_model_api_inner(
    state: Arc<MockState>,
    org: &str,
    model: &str,
    rev: &str,
    headers: &HeaderMap,
) -> Response {
    let repos = state.repos.lock().unwrap();
    let rev_key = format!("{org}/{model}@{rev}");
    let default_key = format!("{org}/{model}");
    let Some(repo) = repos.get(&rev_key).or_else(|| repos.get(&default_key)) else {
        return (StatusCode::NOT_FOUND, "model not found").into_response();
    };
    if !repo.metadata_public_but_gated && !check_auth(headers, repo.gated_token.as_deref()) {
        return (StatusCode::FORBIDDEN, "gated repository: accept license").into_response();
    }

    let mut siblings: Vec<serde_json::Value> = repo
        .files
        .iter()
        .map(|(path, f)| {
            if f.is_lfs {
                json!({
                    "rfilename": path,
                    "size": f.advertised_size,
                    "lfs": {
                        "oid": f.advertised_sha256,
                        "size": f.advertised_size,
                    }
                })
            } else {
                json!({
                    "rfilename": path,
                    "size": f.advertised_size,
                })
            }
        })
        .collect();
    siblings.extend(repo.extra_siblings.clone());

    let gated_json = if repo.metadata_public_but_gated {
        json!("manual")
    } else {
        json!(repo.gated_token.is_some())
    };
    let body = json!({
        "id": format!("{org}/{model}"),
        "sha": repo.commit_sha,
        "gated": gated_json,
        "siblings": siblings,
    });
    (StatusCode::OK, axum::Json(body)).into_response()
}

async fn handle_resolve_file(
    State(state): State<Arc<MockState>>,
    AxumPath((org, model, _git_ref, rel_path)): AxumPath<(String, String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let (file, gated_token) = {
        let repos = state.repos.lock().unwrap();
        let default_key = format!("{org}/{model}");
        let repo = repos.get(&default_key).or_else(|| {
            repos
                .iter()
                .find(|(k, _)| k.starts_with(&format!("{default_key}@")))
                .map(|(_, v)| v)
        });
        let Some(repo) = repo else {
            return (StatusCode::NOT_FOUND, "repo not found").into_response();
        };
        let Some(f) = repo.files.get(&rel_path).cloned() else {
            return (StatusCode::NOT_FOUND, "file not found").into_response();
        };
        (f, repo.gated_token.clone())
    };

    if !check_auth(&headers, gated_token.as_deref()) {
        return (StatusCode::FORBIDDEN, "gated file").into_response();
    }

    let range_hdr = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    if let Some(ref rh) = range_hdr {
        state.range_headers_seen.lock().unwrap().push(rh.clone());
    }

    let behavior = *state.range_behavior.lock().unwrap();
    if let Some(rh) = range_hdr {
        match behavior {
            RangeBehavior::IgnoreRangeReturn200 => {
                return Response::builder()
                    .status(StatusCode::OK)
                    .body(Body::from(file.bytes))
                    .unwrap();
            }
            RangeBehavior::Return416Once => {
                let mut done = state.returned_416_once.lock().unwrap();
                if !*done {
                    *done = true;
                    return (StatusCode::RANGE_NOT_SATISFIABLE, "bad range").into_response();
                }
            }
            RangeBehavior::BadContentRange206 => {
                return Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(
                        header::CONTENT_RANGE,
                        format!("bytes 0-1/{}", file.bytes.len()),
                    )
                    .body(Body::from(file.bytes[..2.min(file.bytes.len())].to_vec()))
                    .unwrap();
            }
            RangeBehavior::MissingContentRange206 => {
                return Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .body(Body::from(file.bytes))
                    .unwrap();
            }
            RangeBehavior::Normal206 => {
                let offset: usize = rh
                    .strip_prefix("bytes=")
                    .and_then(|s| s.strip_suffix('-'))
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                if offset >= file.bytes.len() {
                    return (StatusCode::RANGE_NOT_SATISFIABLE, "range out of bounds")
                        .into_response();
                }
                let slice = file.bytes[offset..].to_vec();
                let end = file.bytes.len() - 1;
                return Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(
                        header::CONTENT_RANGE,
                        format!("bytes {offset}-{end}/{}", file.bytes.len()),
                    )
                    .body(Body::from(slice))
                    .unwrap();
            }
        }
    }

    Response::builder()
        .status(StatusCode::OK)
        .body(Body::from(file.bytes))
        .unwrap()
}

async fn spawn_mock_hf(state: Arc<MockState>) -> String {
    let app = Router::new()
        .route("/api/models/{org}/{model}", get(handle_model_api))
        .route(
            "/api/models/{org}/{model}/revision/{rev}",
            get(handle_model_api_rev),
        )
        .route(
            "/{org}/{model}/resolve/{git_ref}/{*rel_path}",
            get(handle_resolve_file),
        )
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

fn make_bokka(tmp: &tempfile::TempDir, base_url: &str, token: Option<&str>) -> Bokka {
    let env = BokkaEnv::new(
        tmp.path().join("bokka.kdl"),
        tmp.path().join("models"),
        base_url,
        token.map(str::to_string),
    );
    Bokka::new(env).unwrap()
}

#[tokio::test]
async fn check_pull_update_and_skip_filtering_end_to_end() {
    let state = MockState::new();
    let mut files_v1 = HashMap::new();
    files_v1.insert("config.json".into(), plain_file(br#"{"v":1}"#));
    files_v1.insert(
        "model.safetensors".into(),
        lfs_file(b"safetensors-binary-payload-v1"),
    );
    files_v1.insert(
        "1_Pooling/config.json".into(),
        plain_file(br#"{"pooling":"mean"}"#),
    );
    files_v1.insert("obsolete.txt".into(), plain_file(b"to be pruned in v2"));

    state.set_repo(
        "pfnet/plamo-embedding-1b",
        MockRepo {
            commit_sha: "sha_v1_11111111".into(),
            gated_token: None,
            metadata_public_but_gated: false,
            files: files_v1,
            extra_siblings: vec![
                json!({"rfilename": "README.md", "size": 99}),
                json!({"rfilename": ".gitattributes", "size": 42}),
            ],
        },
    );

    let base_url = spawn_mock_hf(state.clone()).await;
    let tmp = tempfile::tempdir().unwrap();
    let bokka = make_bokka(&tmp, &base_url, None);

    bokka.pin("pfnet/plamo-embedding-1b", None).unwrap();

    // 未インストール時は not_installed
    let c1 = bokka.check(false).await.unwrap();
    assert_eq!(c1.entries.len(), 1);
    assert_eq!(c1.entries[0].status, CheckStatus::NotInstalled);
    assert_eq!(c1.entries[0].remote_sha.as_deref(), Some("sha_v1_11111111"));

    // pull 実行
    let p1 = bokka
        .pull("pfnet/plamo-embedding-1b", None, false)
        .await
        .unwrap();
    assert_eq!(p1.commit_sha, "sha_v1_11111111");
    assert_eq!(p1.files.len(), 4);
    assert!(p1.skipped_repo_files.contains(&"README.md".to_string()));
    assert!(
        p1.skipped_repo_files
            .contains(&".gitattributes".to_string())
    );

    let model_dir = tmp.path().join("models").join("pfnet__plamo-embedding-1b");
    assert!(model_dir.join("config.json").is_file());
    assert!(model_dir.join("model.safetensors").is_file());
    assert!(model_dir.join("1_Pooling/config.json").is_file());
    assert!(model_dir.join(".bokka.json").is_file());
    assert!(!model_dir.join("README.md").exists());
    assert!(!model_dir.join(".gitattributes").exists());

    // 同期後は up_to_date
    let c2 = bokka.check(false).await.unwrap();
    assert_eq!(c2.entries[0].status, CheckStatus::UpToDate);

    // 同一コミットの再 pull は全ファイルスキップで転送量 0
    let p_again = bokka
        .pull("pfnet/plamo-embedding-1b", None, false)
        .await
        .unwrap();
    assert_eq!(p_again.bytes_transferred, 0);
    assert!(p_again.files.iter().all(|f| f.skipped));

    // リモート更新（obsolete.txt を消し config.json を更新）
    let mut files_v2 = HashMap::new();
    files_v2.insert("config.json".into(), plain_file(br#"{"v":2}"#));
    files_v2.insert(
        "model.safetensors".into(),
        lfs_file(b"safetensors-binary-payload-v1"), // 同一 SHA-256 の LFS は再 DL スキップされる
    );
    files_v2.insert(
        "1_Pooling/config.json".into(),
        plain_file(br#"{"pooling":"mean"}"#),
    );
    state.set_repo(
        "pfnet/plamo-embedding-1b",
        MockRepo {
            commit_sha: "sha_v2_22222222".into(),
            gated_token: None,
            metadata_public_but_gated: false,
            files: files_v2,
            extra_siblings: vec![],
        },
    );

    let c3 = bokka.check(false).await.unwrap();
    assert_eq!(c3.entries[0].status, CheckStatus::UpdateAvailable);

    let p2 = bokka
        .pull("pfnet/plamo-embedding-1b", None, false)
        .await
        .unwrap();
    assert_eq!(p2.commit_sha, "sha_v2_22222222");
    assert_eq!(
        fs::read_to_string(model_dir.join("config.json")).unwrap(),
        r#"{"v":2}"#
    );
    assert!(
        !model_dir.join("obsolete.txt").exists(),
        "旧ファイルは掃除される"
    );
    let sf = p2
        .files
        .iter()
        .find(|f| f.path == "model.safetensors")
        .unwrap();
    assert!(sf.skipped, "同一 SHA-256 の LFS 重みファイルは再転送しない");
}

#[tokio::test]
async fn range_206_resume_and_200_fallback_and_416_retry() {
    let payload = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let state = MockState::new();
    let mut files = HashMap::new();
    files.insert("weights.safetensors".into(), lfs_file(payload));
    state.set_repo(
        "pfnet/plamo-3-translate-2b",
        MockRepo {
            commit_sha: "sha_range_test".into(),
            gated_token: None,
            metadata_public_but_gated: false,
            files,
            extra_siblings: vec![],
        },
    );

    let base_url = spawn_mock_hf(state.clone()).await;

    // 1. 206 Partial Content レジューム
    {
        let tmp = tempfile::tempdir().unwrap();
        let bokka = make_bokka(&tmp, &base_url, None);
        let model_dir = tmp
            .path()
            .join("models")
            .join("pfnet__plamo-3-translate-2b");
        fs::create_dir_all(&model_dir).unwrap();
        fs::write(model_dir.join("weights.safetensors.part"), &payload[..20]).unwrap();

        state.set_range_behavior(RangeBehavior::Normal206);
        let rep = bokka
            .pull("pfnet/plamo-3-translate-2b", None, false)
            .await
            .unwrap();
        let f = &rep.files[0];
        assert_eq!(f.resumed_from, 20);
        assert_eq!(f.bytes_transferred, (payload.len() - 20) as u64);
        assert!(!f.fallback_from_range);
        assert_eq!(
            fs::read(model_dir.join("weights.safetensors")).unwrap(),
            payload
        );
        assert!(!model_dir.join("weights.safetensors.part").exists());
        assert!(
            state
                .range_headers_seen
                .lock()
                .unwrap()
                .iter()
                .any(|h| h == "bytes=20-")
        );
    }

    // 2. サーバが Range を無視して 200 OK を返した場合の切り詰めフォールバック
    {
        let tmp = tempfile::tempdir().unwrap();
        let bokka = make_bokka(&tmp, &base_url, None);
        let model_dir = tmp
            .path()
            .join("models")
            .join("pfnet__plamo-3-translate-2b");
        fs::create_dir_all(&model_dir).unwrap();
        fs::write(model_dir.join("weights.safetensors.part"), b"stale-prefix").unwrap();

        state.set_range_behavior(RangeBehavior::IgnoreRangeReturn200);
        let rep = bokka
            .pull("pfnet/plamo-3-translate-2b", None, false)
            .await
            .unwrap();
        let f = &rep.files[0];
        assert!(f.fallback_from_range);
        assert_eq!(f.resumed_from, 0);
        assert_eq!(f.bytes_transferred, payload.len() as u64);
        assert_eq!(
            fs::read(model_dir.join("weights.safetensors")).unwrap(),
            payload
        );
    }

    // 3. 416 Range Not Satisfiable からの自動リトライ復旧
    {
        let tmp = tempfile::tempdir().unwrap();
        let bokka = make_bokka(&tmp, &base_url, None);
        let model_dir = tmp
            .path()
            .join("models")
            .join("pfnet__plamo-3-translate-2b");
        fs::create_dir_all(&model_dir).unwrap();
        fs::write(model_dir.join("weights.safetensors.part"), b"partial").unwrap();

        state.set_range_behavior(RangeBehavior::Return416Once);
        let rep = bokka
            .pull("pfnet/plamo-3-translate-2b", None, false)
            .await
            .unwrap();
        let f = &rep.files[0];
        assert!(f.fallback_from_range);
        assert_eq!(
            fs::read(model_dir.join("weights.safetensors")).unwrap(),
            payload
        );
    }

    // 4. 206 だが Content-Range 開始オフセット不正時は安全に失敗
    {
        let tmp = tempfile::tempdir().unwrap();
        let bokka = make_bokka(&tmp, &base_url, None);
        let model_dir = tmp
            .path()
            .join("models")
            .join("pfnet__plamo-3-translate-2b");
        fs::create_dir_all(&model_dir).unwrap();
        fs::write(model_dir.join("weights.safetensors.part"), &payload[..10]).unwrap();

        state.set_range_behavior(RangeBehavior::BadContentRange206);
        let err = bokka
            .pull("pfnet/plamo-3-translate-2b", None, false)
            .await
            .unwrap_err();
        assert!(matches!(err, BokkaError::InvalidRangeResponse { .. }));
        assert!(!model_dir.join("weights.safetensors").exists());
    }

    // 5. 206 で Content-Range ヘッダ自体が欠落している場合も拒否
    {
        let tmp = tempfile::tempdir().unwrap();
        let bokka = make_bokka(&tmp, &base_url, None);
        let model_dir = tmp
            .path()
            .join("models")
            .join("pfnet__plamo-3-translate-2b");
        fs::create_dir_all(&model_dir).unwrap();
        fs::write(model_dir.join("weights.safetensors.part"), &payload[..10]).unwrap();

        state.set_range_behavior(RangeBehavior::MissingContentRange206);
        let err = bokka
            .pull("pfnet/plamo-3-translate-2b", None, false)
            .await
            .unwrap_err();
        assert!(matches!(err, BokkaError::InvalidRangeResponse { .. }));
        assert!(!model_dir.join("weights.safetensors").exists());
    }
}

#[tokio::test]
async fn detects_sha256_mismatch_and_size_mismatch_without_promoting_file() {
    let state = MockState::new();

    // SHA-256 不一致
    let mut bad_sha_files = HashMap::new();
    bad_sha_files.insert(
        "model.safetensors".into(),
        MockFile {
            bytes: b"corrupted-bytes!".to_vec(),
            advertised_size: Some(16),
            advertised_sha256: Some("0".repeat(64)),
            is_lfs: true,
        },
    );
    state.set_repo(
        "pfnet/bad-sha",
        MockRepo {
            commit_sha: "sha_corrupt".into(),
            gated_token: None,
            metadata_public_but_gated: false,
            files: bad_sha_files,
            extra_siblings: vec![],
        },
    );

    // サイズ不一致
    let mut bad_size_files = HashMap::new();
    bad_size_files.insert(
        "config.json".into(),
        MockFile {
            bytes: b"short".to_vec(),
            advertised_size: Some(999),
            advertised_sha256: None,
            is_lfs: false,
        },
    );
    state.set_repo(
        "pfnet/bad-size",
        MockRepo {
            commit_sha: "sha_size".into(),
            gated_token: None,
            metadata_public_but_gated: false,
            files: bad_size_files,
            extra_siblings: vec![],
        },
    );

    let base_url = spawn_mock_hf(state).await;
    let tmp = tempfile::tempdir().unwrap();
    let bokka = make_bokka(&tmp, &base_url, None);

    let err_sha = bokka.pull("pfnet/bad-sha", None, false).await.unwrap_err();
    assert!(matches!(err_sha, BokkaError::ChecksumMismatch { .. }));
    let dir_sha = tmp.path().join("models").join("pfnet__bad-sha");
    assert!(!dir_sha.join("model.safetensors").exists());
    assert!(!dir_sha.join("model.safetensors.part").exists());
    assert!(!dir_sha.join(".bokka.json").exists());

    let err_size = bokka.pull("pfnet/bad-size", None, false).await.unwrap_err();
    assert!(matches!(err_size, BokkaError::SizeMismatch { .. }));
    let dir_size = tmp.path().join("models").join("pfnet__bad-size");
    assert!(!dir_size.join("config.json").exists());
    assert!(!dir_size.join(".bokka.json").exists());
}

#[tokio::test]
async fn gated_403_reports_helpful_guidance_and_succeeds_with_token() {
    let state = MockState::new();
    let mut files = HashMap::new();
    files.insert("config.json".into(), plain_file(br#"{"gated":true}"#));
    state.set_repo(
        "pfnet/plamo-3-0.8b-fin-instruct",
        MockRepo {
            commit_sha: "sha_gated_01".into(),
            gated_token: Some("hf_secret_token_123".into()),
            metadata_public_but_gated: false,
            files,
            extra_siblings: vec![],
        },
    );

    let base_url = spawn_mock_hf(state).await;
    let tmp = tempfile::tempdir().unwrap();

    // トークン無し: check は gated_locked、pull は GatedOrUnauthorized（URL + HF_TOKEN 案内付き）
    let anon = make_bokka(&tmp, &base_url, None);
    anon.pin("pfnet/plamo-3-0.8b-fin-instruct", None).unwrap();

    let check_anon = anon.check(false).await.unwrap();
    assert_eq!(check_anon.entries[0].status, CheckStatus::GatedLocked);
    let msg = check_anon.entries[0].message.as_deref().unwrap_or("");
    assert!(msg.contains("HF_TOKEN"));
    assert!(msg.contains("pfnet/plamo-3-0.8b-fin-instruct"));

    let pull_err = anon
        .pull("pfnet/plamo-3-0.8b-fin-instruct", None, false)
        .await
        .unwrap_err();
    assert!(matches!(
        pull_err,
        BokkaError::GatedOrUnauthorized { status: 403, .. }
    ));
    assert!(pull_err.to_string().contains("HF_TOKEN"));

    // トークン有り: pull 成功
    let authed = make_bokka(&tmp, &base_url, Some("hf_secret_token_123"));
    let rep = authed
        .pull("pfnet/plamo-3-0.8b-fin-instruct", None, false)
        .await
        .unwrap();
    assert_eq!(rep.commit_sha, "sha_gated_01");
}

#[tokio::test]
async fn gated_public_metadata_without_token_reports_gated_locked() {
    let state = MockState::new();
    let mut files = HashMap::new();
    files.insert("config.json".into(), plain_file(br#"{"gated":true}"#));
    state.set_repo(
        "pfnet/gated-meta-200",
        MockRepo {
            commit_sha: "sha_gated_meta".into(),
            gated_token: Some("tok_ok".into()),
            metadata_public_but_gated: true,
            files,
            extra_siblings: vec![],
        },
    );

    let base_url = spawn_mock_hf(state).await;
    let tmp = tempfile::tempdir().unwrap();
    let anon = make_bokka(&tmp, &base_url, None);
    anon.pin("pfnet/gated-meta-200", None).unwrap();

    // API は 200 (gated: "manual") を返すが token 未設定なので gated_locked になる
    let rep = anon.check(false).await.unwrap();
    assert_eq!(rep.entries[0].status, CheckStatus::GatedLocked);
    assert_eq!(rep.entries[0].remote_sha.as_deref(), Some("sha_gated_meta"));
    assert!(
        rep.entries[0]
            .message
            .as_deref()
            .unwrap_or("")
            .contains("HF_TOKEN")
    );
}

#[tokio::test]
async fn sync_dry_run_makes_no_writes_and_real_sync_pulls_all_pinned() {
    let state = MockState::new();
    for (repo_id, sha, rev) in [
        ("pfnet/model-a", "sha_a", None),
        ("pfnet/model-b", "sha_b", Some("v2.0")),
    ] {
        let mut files = HashMap::new();
        files.insert("config.json".into(), plain_file(b"{}"));
        let key = match rev {
            Some(r) => format!("{repo_id}@{r}"),
            None => repo_id.to_string(),
        };
        state.set_repo(
            &key,
            MockRepo {
                commit_sha: sha.into(),
                gated_token: None,
                metadata_public_but_gated: false,
                files,
                extra_siblings: vec![],
            },
        );
    }

    let base_url = spawn_mock_hf(state).await;
    let tmp = tempfile::tempdir().unwrap();
    let bokka = make_bokka(&tmp, &base_url, None);
    bokka.pin("pfnet/model-a", None).unwrap();
    bokka.pin("pfnet/model-b", Some("v2.0")).unwrap();

    // dry-run はディスクに一切書き込まない
    let dry = bokka.sync(true).await.unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.models.len(), 2);
    assert!(!tmp.path().join("models").exists());

    // 本実行で両方配置される
    let real = bokka.sync(false).await.unwrap();
    assert!(!real.dry_run);
    assert_eq!(real.models.len(), 2);
    assert_eq!(real.models[1].revision, "v2.0");

    let listed = bokka.ls().unwrap();
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().all(|m| m.managed));
}

#[tokio::test]
async fn rejects_unsafe_remote_sibling_path_traversal() {
    let state = MockState::new();
    state.set_repo(
        "evil/traversal",
        MockRepo {
            commit_sha: "sha_evil".into(),
            gated_token: None,
            metadata_public_but_gated: false,
            files: HashMap::new(),
            extra_siblings: vec![json!({"rfilename": "../escape.safetensors", "size": 10})],
        },
    );

    let base_url = spawn_mock_hf(state).await;
    let tmp = tempfile::tempdir().unwrap();
    let bokka = make_bokka(&tmp, &base_url, None);

    let err = bokka.pull("evil/traversal", None, false).await.unwrap_err();
    assert!(matches!(err, BokkaError::UnsafeRemotePath { .. }));
}

#[tokio::test]
async fn check_all_merges_pinned_and_pfnet_catalog_without_duplicates() {
    let state = MockState::new();
    for &id in PFNET_CATALOG {
        let mut files = HashMap::new();
        files.insert("config.json".into(), plain_file(b"{}"));
        state.set_repo(
            id,
            MockRepo {
                commit_sha: format!("sha_{id}"),
                gated_token: None,
                metadata_public_but_gated: false,
                files,
                extra_siblings: vec![],
            },
        );
    }
    let mut custom_files = HashMap::new();
    custom_files.insert("config.json".into(), plain_file(b"{}"));
    state.set_repo(
        "org/extra-slm",
        MockRepo {
            commit_sha: "sha_extra".into(),
            gated_token: None,
            metadata_public_but_gated: false,
            files: custom_files,
            extra_siblings: vec![],
        },
    );

    let base_url = spawn_mock_hf(state).await;
    let tmp = tempfile::tempdir().unwrap();
    let bokka = make_bokka(&tmp, &base_url, None);
    bokka.pin("pfnet/plamo-embedding-1b", None).unwrap();
    bokka.pin("org/extra-slm", None).unwrap();

    let rep = bokka.check(true).await.unwrap();
    assert!(rep.include_catalog);
    assert_eq!(rep.entries.len(), PFNET_CATALOG.len() + 1);
    assert!(
        rep.entries
            .iter()
            .find(|e| e.repo_id == "pfnet/plamo-embedding-1b")
            .unwrap()
            .pinned
    );
    assert!(
        rep.entries
            .iter()
            .find(|e| e.repo_id == "org/extra-slm")
            .unwrap()
            .pinned
    );
    assert!(
        !rep.entries
            .iter()
            .find(|e| e.repo_id == "pfnet/Qwen3-1.7B-pfn-qfin")
            .unwrap()
            .pinned
    );
}
