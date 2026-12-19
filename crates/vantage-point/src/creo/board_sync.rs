//! Board item ⇄ Creo memory（Creorize）— 変換（calculation）と Creo REST の往復（action）。
//!
//! 実物契約（creo-memories `apps/creo-app-server/src/routes/memories.ts` / `files.ts`、
//! `packages/creo-core/src/content-type.ts`、2026-12-20 に照合）:
//! - 作成 `POST /api/memories` `{content, contentType, atlasId?, metadata?}` → 201
//!   `{memory: {id: "mem_…", atlasId: "atl_…", …}}`。`atlasId` は id / slug / 表示名のどれでも受け、省略は Personal
//! - 更新 `PUT /api/memories/{id}` `{content}` — contentType は受けない（型は作成時に決まる）
//! - 取得 `GET /api/memories/{id}` → `{memory: {content, contentType, …}}`
//! - contentType は `text/markdown` / `text/plain` / `text/html` / `application/vnd.jgraph.mxfile` など。
//!   mxfile は server が draw.io として読めるか検査する。**画像の contentType は無い** —
//!   画像は `POST /api/atlas/{atlasId}/files`（multipart、field `file` と `memoryId`）で memory に添付する
//! - Web で開く URL は `{base}/memories/{id}`（creo-web `lib/entity-path.ts`）

use anyhow::{Context, Result};
use base64::Engine as _;

use crate::protocol::BoardItem;

/// 外部 HTTP なので短めに切る。app → daemon の要求は 30 秒で切れるので、画像の Creorize の最悪
/// （作成 + 添付 + 失敗時の削除 = 3 回）でも収まる長さにする。
const CREO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(9);

/// 失敗理由として表に出す server の `error` 文言の上限（Board の通知 1 行に収める）。
const ERROR_MESSAGE_CHARS: usize = 160;

/// 未ログイン時に出す案内（クリックへの応答として Board の通知に出る）。
pub const NOT_LOGGED_IN: &str = "Creo にログインしていません。ターミナルで `vp auth login` を実行してから、もう一度お試しください";

pub const DRAWIO_MIME: &str = "application/vnd.jgraph.mxfile";

/// 画像 item の再読込を断る理由（Creo 側は説明文 + 添付なので、Board の画像を説明文で潰さない）。
pub const IMAGE_PULL_REFUSED: &str =
    "画像の item は Creo から再読込できません（Creo 側の本体は添付ファイルです）";

/// 元ファイルのある draw.io の再読込を断る理由。表示も同期も元ファイルが正本なので、Board の本文だけ
/// 置き換えても見えず、次の同期で元ファイルの内容が Creo を上書きしてしまう。
pub const DRAWIO_SOURCE_PULL_REFUSED: &str = "元ファイルのある draw.io は Creo から再読込できません（元ファイルが正本です。Creo 側の変更は draw.io で元ファイルに反映してください）";

/// Creorize の通信中に item の種類が変わった時に残す理由。作った memory は元の種類のままなので、
/// 以後の同期もこの理由で断る（新しい種類の本文を元の種類の memory に入れない）。
pub const TYPE_CHANGED_DURING_CREORIZE: &str = "保存中に item の種類が変わったため Creo と同期できません（この item を消して貼り直し、もう一度 Creorize してください）";

/// Creorize 済み item の種類変更を断る理由（Creo の contentType は作成時に決まり、PUT で変えられない）。
pub const TYPE_CHANGE_REFUSED: &str =
    "Creorize 済みの item の種類は変えられません（Creo 側の種類は保存時に決まります）";

/// 画像 item の本体の出どころ（data）。元ファイルがあればそれ、無ければ Board の縮小版 data URI。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSource {
    File(String),
    DataUri(String),
}

/// Board item を Creo に書くときの形（data）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreoPayload {
    /// memory の本文（image は説明文。画像の本体は [`Self::image`] を添付する）
    pub content: String,
    /// 作成時に送る contentType（Creo の正規 MIME）
    pub content_type: &'static str,
    pub image: Option<ImageSource>,
}

/// multipart で送る画像（data）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageUpload {
    pub file_name: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedMemory {
    pub id: String,
    pub atlas_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedMemory {
    pub content: String,
    pub content_type: Option<String>,
}

/// Board の content_type → Creo の contentType（calculation）。`log` は Board 上 `text` と同じ扱い。
/// image は本文が説明文の Markdown になる（画像そのものは添付）。
#[must_use]
pub fn creo_content_type(board_ct: &str) -> Option<&'static str> {
    match board_ct.trim().to_ascii_lowercase().as_str() {
        "markdown" | "md" | "image" => Some("text/markdown"),
        "text" | "log" => Some("text/plain"),
        "html" => Some("text/html"),
        "drawio" => Some(DRAWIO_MIME),
        _ => None,
    }
}

/// Creo の contentType → Board の content_type（calculation）。省略は Creo の既定（Markdown）。
/// 旧名・別名は creo-core `tryNormalizeContentType` と同じ読み方をする。Board で描けない型は None。
#[must_use]
pub fn board_content_type_of(creo_ct: Option<&str>) -> Option<&'static str> {
    let Some(raw) = creo_ct else {
        return Some("markdown");
    };
    let bare = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match bare.as_str() {
        "" | "text/markdown" | "markdown" => Some("markdown"),
        "text/plain" | "text" => Some("text"),
        "text/html" | "html" => Some("html"),
        DRAWIO_MIME | "drawio" | "application/x-drawio" | "application/drawio" => Some("drawio"),
        _ => None,
    }
}

fn image_display_name(item: &BoardItem) -> String {
    if let Some(title) = item
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        return title.to_string();
    }
    item.source_path
        .as_deref()
        .and_then(|p| std::path::Path::new(p).file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Board の画像".to_string())
}

/// Board item → Creo に書く形（calculation）。`drawio_source` は元ファイルの最新 XML（読めた時だけ）で、
/// Board に貼った時点の XML より優先する（`.drawio` を編集・保存した結果を Creo に載せるため）。
pub fn creo_payload(item: &BoardItem, drawio_source: Option<&str>) -> Result<CreoPayload, String> {
    let content_type = creo_content_type(&item.content_type).ok_or_else(|| {
        format!(
            "この種類の item（{}）は Creo に保存できません",
            item.content_type
        )
    })?;
    if item.content_type.eq_ignore_ascii_case("image") {
        // 本体が無くても説明文の同期はできるので、ここでは断らない（作成時に [`creorize`] が断る）。
        let image = match item.source_path.as_deref().filter(|p| !p.is_empty()) {
            Some(path) => Some(ImageSource::File(path.to_string())),
            None if item.content.starts_with("data:image/") => {
                Some(ImageSource::DataUri(item.content.clone()))
            }
            None => None,
        };
        let name = image_display_name(item);
        return Ok(CreoPayload {
            content: format!("# {name}\n\nVP の Board から保存した画像（本体は添付ファイル）。\n"),
            content_type,
            image,
        });
    }
    let content = match (item.content_type.as_str(), drawio_source) {
        ("drawio", Some(src)) if !src.trim().is_empty() => mxfile_of(src)?,
        ("drawio", _) if !item.content.trim().is_empty() => mxfile_of(&item.content)?,
        _ => item.content.clone(),
    };
    if content.trim().is_empty() {
        return Err("本文が空の item は Creo に保存できません".to_string());
    }
    Ok(CreoPayload {
        content,
        content_type,
        image: None,
    })
}

/// `POST /api/memories` の body（calculation）。atlas が None なら送らず Personal に置かせる。
#[must_use]
pub fn create_body(
    payload: &CreoPayload,
    atlas: Option<&str>,
    item: &BoardItem,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "content": payload.content,
        "contentType": payload.content_type,
        "metadata": {
            "vp": {
                "source": "board",
                "boardItemId": item.id,
                "boardContentType": item.content_type,
            }
        },
    });
    if let Some(atlas) = atlas.map(str::trim).filter(|a| !a.is_empty()) {
        body["atlasId"] = serde_json::Value::String(atlas.to_string());
    }
    body
}

/// 再読込できない item の理由（calculation）。画像と、元ファイルのある draw.io は断る。
#[must_use]
pub fn pull_refusal(item: &BoardItem) -> Option<&'static str> {
    if item.content_type.eq_ignore_ascii_case("image") {
        return Some(IMAGE_PULL_REFUSED);
    }
    if item.content_type.eq_ignore_ascii_case("drawio")
        && item.source_path.as_deref().is_some_and(|p| !p.is_empty())
    {
        return Some(DRAWIO_SOURCE_PULL_REFUSED);
    }
    None
}

/// Creorize 済み item の種類変更が Creo の型を変えてしまうか（calculation）。`log` → `text` のように
/// Creo 側で同じ型になる変更は通す。
#[must_use]
pub fn changes_creo_type(from: &str, to: &str) -> bool {
    creo_content_type(from) != creo_content_type(to)
}

/// draw.io の本文を Creo が受ける `<mxfile>` に揃える（calculation）。`.drawio.svg` は root `<svg>` の
/// `content` 属性に `<mxfile>` を持つので取り出す。規則は vp-app `drawio::normalize_mxfile` と同じ
/// （片方を変えたらもう片方も）。
pub fn mxfile_of(xml: &str) -> Result<String, String> {
    let text = strip_public_doctype(xml);
    let opts = roxmltree::ParsingOptions {
        allow_dtd: false,
        ..roxmltree::ParsingOptions::default()
    };
    let doc = roxmltree::Document::parse_with_options(&text, opts)
        .map_err(|e| format!("draw.io の XML を読めません: {e}"))?;
    let root = doc.root_element();
    if root.tag_name().name() != "svg" {
        return Ok(text.into_owned());
    }
    root.attribute("content")
        .filter(|c| !c.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| "SVG に draw.io の図が埋め込まれていません".to_string())
}

/// `<!DOCTYPE name PUBLIC "…" "…">` を同じ長さの空白に置き換える（roxmltree は DTD を一律に拒否するため。
/// 内部 subset を持つもの・SYSTEM は残して parse に拒否させる）。vp-app `drawio::strip_public_doctype` と同じ。
fn strip_public_doctype(xml: &str) -> std::borrow::Cow<'_, str> {
    let Some(start) = xml.find("<!DOCTYPE") else {
        return std::borrow::Cow::Borrowed(xml);
    };
    let Some(len) = xml[start..].find('>') else {
        return std::borrow::Cow::Borrowed(xml);
    };
    let decl = &xml[start..=start + len];
    let is_public = decl.split_whitespace().nth(2) == Some("PUBLIC");
    if !is_public || decl.contains('[') {
        return std::borrow::Cow::Borrowed(xml);
    }
    let mut out = String::with_capacity(xml.len());
    out.push_str(&xml[..start]);
    out.push_str(&" ".repeat(decl.len()));
    out.push_str(&xml[start + decl.len()..]);
    std::borrow::Cow::Owned(out)
}

/// Creo から取り込んだ本文を Board の (本文, content_type) へ（calculation）。
/// image は本文が説明文で画像は添付なので、Board の画像を説明文で潰さないよう断る。
pub fn pulled_board_content(
    item_ct: &str,
    fetched: &FetchedMemory,
) -> Result<(String, &'static str), String> {
    if item_ct.eq_ignore_ascii_case("image") {
        return Err(IMAGE_PULL_REFUSED.to_string());
    }
    let ct = board_content_type_of(fetched.content_type.as_deref()).ok_or_else(|| {
        format!(
            "Creo の本文の型（{}）は Board で表示できません",
            fetched.content_type.as_deref().unwrap_or("?")
        )
    })?;
    Ok((fetched.content.clone(), ct))
}

/// Creo Web でその memory を開く URL（calculation）。
#[must_use]
pub fn memory_web_url(base: &str, id: &str) -> String {
    let base = base.trim_end_matches('/');
    let mut encoded = String::new();
    for b in id.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            encoded.push(b as char);
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    format!("{base}/memories/{encoded}")
}

/// Repo の実効 Primary Atlas（calculation）。`repos.kdl` のローカル設定（None = `.vp.kdl` に従う、
/// 空 = 所属解除）→ `.vp.kdl` の `creo { atlas }` の先頭。どちらも無ければ None（= Personal に置く）。
#[must_use]
pub fn primary_atlas(local: Option<&str>, manifest: &[String]) -> Option<String> {
    crate::repos_file::AtlasOverride::from_raw(local)
        .effective(manifest)
        .into_iter()
        .next()
}

/// `repos.kdl` から repo のローカル設定を引き、`.vp.kdl` と合わせて Primary Atlas を決める（action）。
pub fn resolve_primary_atlas(repo_dir: &str) -> Option<String> {
    let key = crate::capability::normalize_path_key(std::path::Path::new(repo_dir));
    let local = match crate::repos_file::ReposFile::load() {
        Ok(file) => file
            .repos
            .into_iter()
            .find(|r| crate::capability::normalize_path_key(std::path::Path::new(&r.path)) == key)
            .and_then(|r| r.atlas),
        Err(e) => {
            tracing::warn!("Creorize: repos.kdl を読めません（.vp.kdl だけで決めます）: {e:#}");
            None
        }
    };
    let manifest = vp_paths::manifest::load_manifest_lenient(std::path::Path::new(repo_dir))
        .map(|m| m.creo_atlases)
        .unwrap_or_default();
    primary_atlas(local.as_deref(), &manifest)
}

/// 添付する画像ファイルの上限（VP 側の選択。Creo は 100 MiB まで受けるが、1 リクエスト 9 秒で切るので
/// スクリーンショット・図版が収まる大きさに留める）。
pub const MAX_IMAGE_UPLOAD_BYTES: u64 = 20 * 1024 * 1024;

/// 同期で読む `.drawio` 元ファイルの上限（VP 側の選択）。
pub const MAX_DRAWIO_SOURCE_BYTES: u64 = 8 * 1024 * 1024;

/// 画像ファイルの MIME（calculation）。拡張子の判定は Board の `show` と同じ
/// [`crate::commands::pane::is_image_path`] を正本にする（ここで別の拡張子を足さない）。
fn image_mime_for_path(path: &str) -> Option<&'static str> {
    if !crate::commands::pane::is_image_path(path) {
        return None;
    }
    let ext = std::path::Path::new(path)
        .extension()?
        .to_str()?
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    }
}

/// item の source_path を Creo へ送る前に読む（action）。source_path は agent が MCP で渡せる値なので、
/// symlink を辿った先で「通常ファイル・期待する種類・上限以内」を確かめてから、上限付きで読む
/// （`a.png` → `~/.ssh/id_rsa` の symlink、FIFO、巨大ファイルを Creo に送らない）。
pub async fn read_checked_file(
    path: &str,
    max_bytes: u64,
    kind_ok: fn(&str) -> bool,
) -> Result<(std::path::PathBuf, Vec<u8>), String> {
    use tokio::io::AsyncReadExt as _;
    let resolved = tokio::fs::canonicalize(path)
        .await
        .map_err(|e| format!("ファイルを開けません（{path}）: {e}"))?;
    let resolved_str = resolved.to_string_lossy().into_owned();
    if !kind_ok(&resolved_str) {
        return Err(format!(
            "リンク先がこの種類のファイルではありません: {path} → {resolved_str}"
        ));
    }
    let meta = tokio::fs::metadata(&resolved)
        .await
        .map_err(|e| format!("ファイルを開けません（{path}）: {e}"))?;
    if !meta.is_file() {
        return Err(format!("通常のファイルではありません: {path}"));
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "ファイルが大きすぎます（{} バイト、上限 {max_bytes} バイト）: {path}",
            meta.len()
        ));
    }
    let file = tokio::fs::File::open(&resolved)
        .await
        .map_err(|e| format!("ファイルを開けません（{path}）: {e}"))?;
    let mut bytes = Vec::new();
    // 検査の後に伸びたファイルも上限で止める。
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| format!("ファイルを読めません（{path}）: {e}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!(
            "ファイルが大きすぎます（上限 {max_bytes} バイト）: {path}"
        ));
    }
    Ok((resolved, bytes))
}

/// Board の縮小版 data URI を添付用の画像へ（calculation）。
pub fn image_from_data_uri(uri: &str) -> Result<ImageUpload, String> {
    let rest = uri
        .strip_prefix("data:")
        .ok_or("画像の data URI が不正です")?;
    let (mime, data) = rest
        .split_once(";base64,")
        .ok_or("画像の data URI が base64 ではありません")?;
    let ext = match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        other => return Err(format!("この画像の形式（{other}）は添付できません")),
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| format!("画像の data URI を読めません: {e}"))?;
    Ok(ImageUpload {
        file_name: format!("board-image.{ext}"),
        mime: mime.to_string(),
        bytes,
    })
}

/// 画像の本体を読む（action。元ファイルは読めなければ縮小版に戻らず失敗にする — 黙って画質を落とさない）。
pub async fn load_image(source: &ImageSource) -> Result<ImageUpload, String> {
    match source {
        ImageSource::DataUri(uri) => image_from_data_uri(uri),
        ImageSource::File(path) => {
            crate::commands::pane::check_image_source_path(path)?;
            let (resolved, bytes) = read_checked_file(
                path,
                MAX_IMAGE_UPLOAD_BYTES,
                crate::commands::pane::is_image_path,
            )
            .await?;
            // MIME は辿った先の拡張子で決める（symlink の名前ではなく実体）。
            let mime = image_mime_for_path(&resolved.to_string_lossy())
                .ok_or_else(|| format!("この画像ファイルは添付できません: {path}"))?;
            let file_name = std::path::Path::new(path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "board-image".to_string());
            Ok(ImageUpload {
                file_name,
                mime: mime.to_string(),
                bytes,
            })
        }
    }
}

/// Creorize が使う Creo の口（テストでは偽物に差し替える）。
#[async_trait::async_trait]
pub trait CreoBoardBackend: Send + Sync {
    async fn create_memory(&self, body: serde_json::Value) -> Result<CreatedMemory>;
    async fn attach_image(&self, atlas_id: &str, memory_id: &str, image: ImageUpload)
    -> Result<()>;
    async fn delete_memory(&self, id: &str) -> Result<()>;
    async fn update_content(&self, id: &str, content: &str) -> Result<()>;
    async fn fetch_memory(&self, id: &str) -> Result<FetchedMemory>;
    /// Creo Web の起点（`Creo で開く` の URL に使う）
    fn web_base(&self) -> String;
}

/// 新しい memory を作り、画像なら本体を添付して EntId を返す（action）。
/// 添付に失敗したら作った memory を消して失敗にする（説明文だけの memory を残さない）。
pub async fn creorize(
    backend: &dyn CreoBoardBackend,
    item: &BoardItem,
    payload: &CreoPayload,
    atlas: Option<&str>,
) -> Result<String> {
    // 本体の無い・読めない画像は、memory を作る前に止める。
    anyhow::ensure!(
        payload.image.is_some() || !item.content_type.eq_ignore_ascii_case("image"),
        "画像の本体（元ファイル・縮小版）がありません"
    );
    let image = match payload.image.as_ref() {
        Some(source) => Some(load_image(source).await.map_err(anyhow::Error::msg)?),
        None => None,
    };
    let created = backend
        .create_memory(create_body(payload, atlas, item))
        .await?;
    if let Some(image) = image {
        let attached = match created.atlas_id.as_deref() {
            Some(atlas_id) => backend.attach_image(atlas_id, &created.id, image).await,
            None => Err(anyhow::anyhow!("Creo の応答に atlasId がありません")),
        };
        if let Err(error) = attached {
            if let Err(cleanup) = backend.delete_memory(&created.id).await {
                tracing::warn!(
                    memory = %created.id,
                    "Creorize: 画像の添付に失敗した memory を消せませんでした: {cleanup:#}"
                );
            }
            return Err(error.context("画像を Creo に添付できませんでした"));
        }
    }
    Ok(created.id)
}

/// 本文を Creo の memory に上書きする（action）。
pub async fn push(backend: &dyn CreoBoardBackend, id: &str, payload: &CreoPayload) -> Result<()> {
    backend.update_content(id, &payload.content).await
}

/// 本物の Creo（認証済みの REST）。
pub struct LiveCreo {
    session: super::client::CreoSession,
}

impl LiveCreo {
    /// 未ログインは [`NOT_LOGGED_IN`] の案内で失敗にする（クリックに無反応で終わらせない）。
    pub async fn connect() -> Result<Self> {
        match super::client::authenticated_session().await? {
            Some(mut session) => {
                session.client = reqwest::Client::builder()
                    .timeout(CREO_TIMEOUT)
                    .build()
                    .context("Creo への HTTP client を作れません")?;
                Ok(Self { session })
            }
            None => anyhow::bail!(NOT_LOGGED_IN),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.session.base)
    }

    async fn send(
        &self,
        request: reqwest::RequestBuilder,
        path: &str,
    ) -> Result<serde_json::Value> {
        let response = request
            .bearer_auth(&self.session.token)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("Creo に接続できません（{path}）"))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!(http_failure(status, path, &text, &self.session.token));
        }
        if text.trim().is_empty() {
            return Ok(serde_json::Value::Null);
        }
        serde_json::from_str(&text)
            .with_context(|| format!("Creo の応答を読み取れません（{path}）"))
    }
}

/// 失敗の説明（calculation）。server の `error` 文言を短く添える（token の反射は伏せる）。
fn http_failure(status: reqwest::StatusCode, path: &str, body: &str, token: &str) -> String {
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return format!(
            "Creo の認証が切れています（{path}）。`vp auth login` で入り直してください"
        );
    }
    let reason = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
        .unwrap_or_default();
    let reason = if token.is_empty() {
        reason
    } else {
        reason.replace(token, "***")
    };
    let reason: String = reason
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(ERROR_MESSAGE_CHARS)
        .collect();
    if reason.trim().is_empty() {
        format!("Creo が HTTP {status} を返しました（{path}）")
    } else {
        format!(
            "Creo が HTTP {status} を返しました（{path}）: {}",
            reason.trim()
        )
    }
}

#[async_trait::async_trait]
impl CreoBoardBackend for LiveCreo {
    async fn create_memory(&self, body: serde_json::Value) -> Result<CreatedMemory> {
        let path = "/api/memories";
        let value = self
            .send(self.session.client.post(self.url(path)).json(&body), path)
            .await?;
        let memory = &value["memory"];
        let id = memory["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("Creo の応答に memory の ID がありません")?
            .to_string();
        let atlas_id = memory["atlasId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Ok(CreatedMemory { id, atlas_id })
    }

    async fn attach_image(
        &self,
        atlas_id: &str,
        memory_id: &str,
        image: ImageUpload,
    ) -> Result<()> {
        let path = format!("/api/atlas/{atlas_id}/files");
        let part = reqwest::multipart::Part::bytes(image.bytes)
            .file_name(image.file_name)
            .mime_str(&image.mime)
            .context("画像の MIME が不正です")?;
        let form = reqwest::multipart::Form::new()
            .part("file", part)
            .text("memoryId", memory_id.to_string());
        self.send(
            self.session.client.post(self.url(&path)).multipart(form),
            &path,
        )
        .await?;
        Ok(())
    }

    async fn delete_memory(&self, id: &str) -> Result<()> {
        let path = format!("/api/memories/{id}");
        self.send(
            self.session
                .client
                .delete(self.url(&format!("{path}?confirm=true"))),
            &path,
        )
        .await?;
        Ok(())
    }

    async fn update_content(&self, id: &str, content: &str) -> Result<()> {
        let path = format!("/api/memories/{id}");
        self.send(
            self.session
                .client
                .put(self.url(&path))
                .json(&serde_json::json!({ "content": content })),
            &path,
        )
        .await?;
        Ok(())
    }

    async fn fetch_memory(&self, id: &str) -> Result<FetchedMemory> {
        let path = format!("/api/memories/{id}");
        let value = self
            .send(self.session.client.get(self.url(&path)), &path)
            .await?;
        let memory = &value["memory"];
        let content = memory["content"]
            .as_str()
            .context("Creo の応答に本文がありません")?
            .to_string();
        let content_type = memory["contentType"].as_str().map(str::to_string);
        Ok(FetchedMemory {
            content,
            content_type,
        })
    }

    fn web_base(&self) -> String {
        self.session.base.clone()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn item(ct: &str, content: &str) -> BoardItem {
        BoardItem {
            id: "it-1".into(),
            content: content.into(),
            content_type: ct.into(),
            title: Some("図".into()),
            created_at: "2026-12-20T00:00:00Z".into(),
            updated_at: None,
            source_path: None,
            memory_id: None,
            memory_sync_error: None,
        }
    }

    const PNG_1PX: &str = "data:image/png;base64,iVBORw0KGgo=";

    /// 6 形式（markdown / text / log / html / drawio / image）すべてが Creo の実在する contentType に写る。
    #[test]
    fn every_board_format_maps_to_a_real_creo_content_type() {
        let cases = [
            ("markdown", "# hi", "text/markdown"),
            ("text", "plain", "text/plain"),
            ("log", "line 1", "text/plain"),
            ("html", "<p>x</p>", "text/html"),
            ("drawio", "<mxfile><diagram/></mxfile>", DRAWIO_MIME),
        ];
        for (ct, content, want) in cases {
            let p = creo_payload(&item(ct, content), None).unwrap();
            assert_eq!(p.content_type, want, "{ct}");
            assert_eq!(p.content, content, "{ct} は本文をそのまま運ぶ");
            assert!(p.image.is_none(), "{ct} は添付しない");
        }
        let img = creo_payload(&item("image", PNG_1PX), None).unwrap();
        assert_eq!(img.content_type, "text/markdown");
        assert!(img.content.starts_with("# 図"), "{}", img.content);
        assert_eq!(img.image, Some(ImageSource::DataUri(PNG_1PX.into())));
    }

    /// creo-core `CONTENT_MIME_TYPES` に無い型（image/* など）は送らない。
    #[test]
    fn never_sends_a_content_type_creo_does_not_accept() {
        let accepted = [
            "text/markdown",
            "text/plain",
            "text/html",
            "application/json",
            "application/yaml",
            "text/csv",
            "application/vnd.kdl",
            DRAWIO_MIME,
        ];
        for ct in ["markdown", "md", "text", "log", "html", "drawio", "image"] {
            let mime = creo_content_type(ct).unwrap();
            assert!(accepted.contains(&mime), "{ct} → {mime}");
        }
        assert_eq!(creo_content_type("svg"), None);
        assert!(creo_payload(&item("svg", "<svg/>"), None).is_err());
    }

    #[test]
    fn image_prefers_source_file_and_rejects_missing_body() {
        let mut it = item("image", PNG_1PX);
        it.source_path = Some("/tmp/shot.png".into());
        it.title = None;
        let p = creo_payload(&it, None).unwrap();
        assert_eq!(p.image, Some(ImageSource::File("/tmp/shot.png".into())));
        assert!(p.content.starts_with("# shot.png"), "{}", p.content);
        let bodiless = creo_payload(&item("image", ""), None).expect("説明文の同期はできる");
        assert_eq!(bodiless.image, None);
    }

    /// `.drawio.svg` は SVG のまま送らず、埋め込みの `<mxfile>` を取り出す（Creo は root が mxfile 以外を拒否）。
    #[test]
    fn drawio_svg_sends_the_embedded_mxfile() {
        let svg = r#"<?xml version="1.0"?>
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg xmlns="http://www.w3.org/2000/svg" content="&lt;mxfile&gt;&lt;diagram name=&quot;p&quot;/&gt;&lt;/mxfile&gt;"><g/></svg>"#;
        let want = r#"<mxfile><diagram name="p"/></mxfile>"#;
        let pinned = creo_payload(&item("drawio", svg), None).unwrap();
        assert_eq!(pinned.content, want, "Board に貼った SVG 本文");
        let mut it = item("drawio", "<mxfile>old</mxfile>");
        it.source_path = Some("/tmp/a.drawio.svg".into());
        assert_eq!(
            creo_payload(&it, Some(svg)).unwrap().content,
            want,
            "元ファイルの SVG"
        );
        assert!(
            creo_payload(
                &item("drawio", r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#),
                None
            )
            .is_err(),
            "図の埋め込まれていない SVG は送らない"
        );
    }

    #[test]
    fn pull_is_refused_for_images_and_drawio_with_a_source_file() {
        assert_eq!(pull_refusal(&item("image", "x")), Some(IMAGE_PULL_REFUSED));
        assert_eq!(pull_refusal(&item("drawio", "<mxfile/>")), None);
        let mut it = item("drawio", "<mxfile/>");
        it.source_path = Some("/tmp/a.drawio".into());
        assert_eq!(pull_refusal(&it), Some(DRAWIO_SOURCE_PULL_REFUSED));
        assert_eq!(pull_refusal(&item("markdown", "x")), None);
    }

    #[test]
    fn type_changes_are_judged_by_the_creo_type() {
        assert!(
            !changes_creo_type("log", "text"),
            "Creo では同じ text/plain"
        );
        assert!(!changes_creo_type("md", "markdown"));
        assert!(changes_creo_type("markdown", "html"));
        assert!(changes_creo_type("drawio", "markdown"));
    }

    #[test]
    fn drawio_prefers_the_latest_source_file() {
        let mut it = item("drawio", "<mxfile>old</mxfile>");
        it.source_path = Some("/tmp/a.drawio".into());
        let p = creo_payload(&it, Some("<mxfile>new</mxfile>")).unwrap();
        assert_eq!(p.content, "<mxfile>new</mxfile>");
        let p = creo_payload(&it, Some("  ")).unwrap();
        assert_eq!(
            p.content, "<mxfile>old</mxfile>",
            "空の元ファイルでは潰さない"
        );
    }

    #[test]
    fn empty_text_is_refused_before_any_http() {
        assert!(creo_payload(&item("markdown", "  \n"), None).is_err());
    }

    #[test]
    fn create_body_omits_atlas_for_personal_and_tags_provenance() {
        let it = item("markdown", "# hi");
        let p = creo_payload(&it, None).unwrap();
        let personal = create_body(&p, None, &it);
        assert!(personal.get("atlasId").is_none());
        assert_eq!(personal["contentType"], "text/markdown");
        assert_eq!(personal["metadata"]["vp"]["boardItemId"], "it-1");
        let with = create_body(&p, Some(" vantage-point "), &it);
        assert_eq!(with["atlasId"], "vantage-point");
        assert!(create_body(&p, Some(""), &it).get("atlasId").is_none());
    }

    #[test]
    fn creo_types_map_back_to_board_types() {
        assert_eq!(board_content_type_of(None), Some("markdown"));
        assert_eq!(
            board_content_type_of(Some("text/markdown; charset=utf-8")),
            Some("markdown")
        );
        assert_eq!(board_content_type_of(Some("text")), Some("text"));
        assert_eq!(board_content_type_of(Some("text/html")), Some("html"));
        assert_eq!(board_content_type_of(Some("drawio")), Some("drawio"));
        assert_eq!(board_content_type_of(Some(DRAWIO_MIME)), Some("drawio"));
        assert_eq!(board_content_type_of(Some("application/json")), None);
    }

    #[test]
    fn pull_refuses_images_and_unknown_types() {
        let fetched = FetchedMemory {
            content: "# new".into(),
            content_type: Some("text/markdown".into()),
        };
        assert_eq!(
            pulled_board_content("markdown", &fetched).unwrap(),
            ("# new".to_string(), "markdown")
        );
        assert!(pulled_board_content("image", &fetched).is_err());
        let json = FetchedMemory {
            content: "{}".into(),
            content_type: Some("application/json".into()),
        };
        assert!(pulled_board_content("markdown", &json).is_err());
    }

    /// Primary Atlas: `repos.kdl` の先頭 > `.vp.kdl` の先頭 > Personal（None）。
    #[test]
    fn primary_atlas_prefers_local_then_manifest_then_personal() {
        let manifest = vec!["vantage-point".to_string(), "plugins".to_string()];
        assert_eq!(
            primary_atlas(Some("creo-memories, vp"), &manifest).as_deref(),
            Some("creo-memories")
        );
        assert_eq!(
            primary_atlas(None, &manifest).as_deref(),
            Some("vantage-point")
        );
        assert_eq!(primary_atlas(None, &[]), None);
        assert_eq!(
            primary_atlas(Some(""), &manifest),
            None,
            "ローカルで所属を外した repo は Personal に置く"
        );
    }

    #[test]
    fn web_url_follows_creo_entity_path() {
        assert_eq!(
            memory_web_url("https://app.creo-memories.in/", "mem_1CiA"),
            "https://app.creo-memories.in/memories/mem_1CiA"
        );
        assert_eq!(memory_web_url("http://x", "a b"), "http://x/memories/a%20b");
    }

    #[test]
    fn data_uri_decodes_with_a_matching_file_name() {
        let up = image_from_data_uri(PNG_1PX).unwrap();
        assert_eq!(up.mime, "image/png");
        assert_eq!(up.file_name, "board-image.png");
        assert!(up.bytes.starts_with(b"\x89PNG"));
        assert!(image_from_data_uri("data:text/plain;base64,aGk=").is_err());
        assert!(image_from_data_uri("nope").is_err());
    }

    #[test]
    fn http_failure_explains_login_and_redacts_token() {
        let unauthorized = http_failure(
            reqwest::StatusCode::UNAUTHORIZED,
            "/api/memories",
            "",
            "tok",
        );
        assert!(unauthorized.contains("vp auth login"), "{unauthorized}");
        let bad = http_failure(
            reqwest::StatusCode::BAD_REQUEST,
            "/api/memories",
            r#"{"error":"本文が Draw.io として読めません tok\nline2"}"#,
            "tok",
        );
        assert!(bad.contains("Draw.io として読めません"), "{bad}");
        assert!(!bad.contains("tok"), "{bad}");
        assert!(!bad.contains('\n'), "{bad}");
    }
}

/// 偽物の Creo（テスト用。呼ばれた操作を記録し、指定した操作だけ失敗させる）。
#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct FakeCreo {
        pub calls: Mutex<Vec<String>>,
        pub fail: Mutex<Vec<&'static str>>,
        pub stored: Mutex<Option<FetchedMemory>>,
        pub atlas_id: Option<String>,
    }

    impl FakeCreo {
        pub fn new() -> Self {
            Self {
                atlas_id: Some("atl_test".into()),
                ..Default::default()
            }
        }
        pub fn failing(op: &'static str) -> Self {
            let me = Self::new();
            me.fail.lock().unwrap().push(op);
            me
        }
        pub fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        fn hit(&self, op: &'static str, detail: String) -> Result<()> {
            self.calls.lock().unwrap().push(format!("{op} {detail}"));
            if self.fail.lock().unwrap().contains(&op) {
                anyhow::bail!("fake: {op} 失敗");
            }
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl CreoBoardBackend for FakeCreo {
        async fn create_memory(&self, body: serde_json::Value) -> Result<CreatedMemory> {
            self.hit("create", body.to_string())?;
            Ok(CreatedMemory {
                id: "mem_fake".into(),
                atlas_id: self.atlas_id.clone(),
            })
        }
        async fn attach_image(
            &self,
            atlas_id: &str,
            memory_id: &str,
            image: ImageUpload,
        ) -> Result<()> {
            self.hit("attach", format!("{atlas_id} {memory_id} {}", image.mime))
        }
        async fn delete_memory(&self, id: &str) -> Result<()> {
            self.hit("delete", id.to_string())
        }
        async fn update_content(&self, id: &str, content: &str) -> Result<()> {
            self.hit("update", format!("{id} {content}"))
        }
        async fn fetch_memory(&self, id: &str) -> Result<FetchedMemory> {
            self.hit("fetch", id.to_string())?;
            self.stored.lock().unwrap().clone().context("fake: 未登録")
        }
        fn web_base(&self) -> String {
            "https://creo.test".into()
        }
    }

    #[tokio::test]
    async fn image_attach_failure_removes_the_half_made_memory() {
        let it = super::tests::item("image", "data:image/png;base64,iVBORw0KGgo=");
        let p = creo_payload(&it, None).unwrap();
        let ok = FakeCreo::new();
        assert_eq!(creorize(&ok, &it, &p, None).await.unwrap(), "mem_fake");
        assert!(ok.calls()[1].starts_with("attach atl_test mem_fake image/png"));

        let broken = FakeCreo::failing("attach");
        assert!(creorize(&broken, &it, &p, None).await.is_err());
        let calls = broken.calls();
        assert_eq!(calls.last().unwrap(), "delete mem_fake", "{calls:?}");
    }

    #[tokio::test]
    async fn bodiless_image_is_refused_before_creating() {
        let it = super::tests::item("image", "");
        let p = creo_payload(&it, None).unwrap();
        let fake = FakeCreo::new();
        let err = creorize(&fake, &it, &p, None).await.unwrap_err();
        assert!(format!("{err:#}").contains("本体"), "{err:#}");
        assert!(fake.calls().is_empty());
        // 同期（説明文の上書き）は本体が無くてもできる。
        push(&fake, "mem_1", &p).await.unwrap();
        assert_eq!(fake.calls().len(), 1);
    }

    /// `a.png` という名前の symlink でも、辿った先が画像でなければ読まない（秘密鍵などを送らない）。
    #[cfg(unix)]
    #[tokio::test]
    async fn image_symlink_to_non_image_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join("id_rsa");
        std::fs::write(&secret, "SECRET").unwrap();
        let link = dir.path().join("shot.png");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        let err = load_image(&ImageSource::File(link.to_string_lossy().into_owned()))
            .await
            .unwrap_err();
        assert!(err.contains("リンク先"), "{err}");
    }

    #[tokio::test]
    async fn checked_read_refuses_directories_and_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("dir.png");
        std::fs::create_dir(&folder).unwrap();
        let err = read_checked_file(
            &folder.to_string_lossy(),
            1024,
            crate::commands::pane::is_image_path,
        )
        .await
        .unwrap_err();
        assert!(err.contains("通常のファイルではありません"), "{err}");

        let big = dir.path().join("big.png");
        std::fs::write(&big, [0u8; 10]).unwrap();
        let err = read_checked_file(
            &big.to_string_lossy(),
            4,
            crate::commands::pane::is_image_path,
        )
        .await
        .unwrap_err();
        assert!(err.contains("大きすぎます"), "{err}");

        let (_, bytes) = read_checked_file(
            &big.to_string_lossy(),
            10,
            crate::commands::pane::is_image_path,
        )
        .await
        .unwrap();
        assert_eq!(bytes.len(), 10);
    }

    /// 添付する拡張子は Board の `show` と同じ（gif のファイルは Board に貼れないので添付もしない）。
    #[test]
    fn image_file_types_follow_the_board_show_rule() {
        assert_eq!(image_mime_for_path("/a/b.PNG"), Some("image/png"));
        assert_eq!(image_mime_for_path("/a/b.gif"), None);
        assert_eq!(image_mime_for_path("/a/b.drawio.svg"), None);
    }

    #[tokio::test]
    async fn unreadable_image_creates_nothing() {
        let mut it = super::tests::item("image", "");
        it.source_path = Some("/nonexistent/vp-creorize-test.png".into());
        let p = creo_payload(&it, None).unwrap();
        let fake = FakeCreo::new();
        assert!(creorize(&fake, &it, &p, None).await.is_err());
        assert!(fake.calls().is_empty(), "読めない画像で memory を作らない");
    }
}
