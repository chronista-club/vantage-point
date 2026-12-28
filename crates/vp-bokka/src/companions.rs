//! 育つ常駐 Bokka（companion）のローカル Context 正本。GPUI 非依存。
//!
//! ```text
//! <vp_data_dir>/bokka/companions/<id>/
//!   bokka.kdl    名前・頭脳・色・enabled・mixin 予約枠・schedule
//!   CONTEXT.md   今の役割・口調・関心事
//!   MEMORY.md    覚えたこと・約束・出来事
//!   chat.json    会話履歴
//!   schedule-state.json  予定の実行状態（[`crate::schedule`]）
//! ```
//!
//! - 役割と記憶は推論エンジンの外（このディレクトリ）に置く。頭脳（[`BrainSpec`]）を替えても引き継がれる。
//! - `CONTEXT.md` / `MEMORY.md` を書くのは、人の保存と「反映する」を押した提案だけ。
//! - 保存は読んだ時点の revision（SHA-256）と突き合わせ、外部で変わっていたら上書きしない。
//! - GUI と daemon の両方が書く。読む → 突き合わせる → 書く、は OS のファイルロックで直列にする。
//! - ディレクトリもファイルも symlink は拒否し、companions の外へは読み書きしない。

use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use club_kdl::{KdlDeserialize, KdlSerialize};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{BokkaError, Result};
use crate::schedule::{Schedule, ScheduleNode, validate_schedules, withdraw_requests_locked};
use crate::store::{atomic_write_bytes, hex_lower};

pub mod turn;

pub const META_FILE: &str = "bokka.kdl";
pub const CONTEXT_FILE: &str = "CONTEXT.md";
pub const MEMORY_FILE: &str = "MEMORY.md";
pub const CHAT_FILE: &str = "chat.json";
/// 解析できなかった会話履歴の退避先（次の保存で元の内容を失わないため）。
pub const CORRUPT_CHAT_FILE: &str = "chat.corrupt.json";

pub const MAX_ID_LEN: usize = 48;
pub const MAX_NAME_CHARS: usize = 40;
const MAX_MODEL_LEN: usize = 160;
/// 予定の prompt も入るので広めに取る。
const MAX_META_BYTES: u64 = 256 * 1024;
/// `CONTEXT.md` / `MEMORY.md` 1 つの上限。
pub const MAX_DOC_BYTES: u64 = 256 * 1024;
pub const MAX_CHAT_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_CHAT_MESSAGES: usize = 400;

/// 1 応答から拾う提案の上限。
pub const MAX_PROPOSALS: usize = 8;
/// 提案 1 件の本文の上限（文字）。
pub const MAX_PROPOSAL_CHARS: usize = 8_000;
const MAX_PROPOSAL_REASON_CHARS: usize = 400;
const PROPOSAL_INFO: &str = "bokka-proposal";

/// 予定が書いた発言の ID はここから上を使う。GUI が振る ID（小さい連番）と、保存前でも重ならない。
const SCHEDULED_ID_BASE: u64 = 1 << 52;
/// `<data_dir>/bokka/` に置くロックファイル。
const LOCK_FILE: &str = "companions.lock";

/// 同じプロセスの中の直列化。プロセス間は [`LOCK_FILE`] が受け持つ。
static WRITE_LOCK: Mutex<()> = Mutex::new(());

// ── 語彙 ────────────────────────────────────────────────────────────────────────────────────

/// 頭脳に使えるフロンティア engine。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FrontierEngine {
    Claude,
    Codex,
    Agy,
}

impl FrontierEngine {
    pub const ALL: [Self; 3] = [Self::Claude, Self::Codex, Self::Agy];

    /// `bokka.kdl` の値であり、CLI の実行名でもある。
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Agy => "Antigravity",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.id() == raw.trim())
    }
}

/// 今の頭脳。`model` は省略時に自動選択（ローカル）／ CLI の既定（フロンティア）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrainSpec {
    Local {
        model: Option<String>,
    },
    Frontier {
        engine: FrontierEngine,
        model: Option<String>,
    },
}

impl Default for BrainSpec {
    fn default() -> Self {
        Self::Local { model: None }
    }
}

impl BrainSpec {
    /// ツリーのバッジ。
    #[must_use]
    pub const fn badge(&self) -> &'static str {
        match self {
            Self::Local { .. } => "local",
            Self::Frontier { .. } => "frontier",
        }
    }

    #[must_use]
    pub fn model(&self) -> Option<&str> {
        match self {
            Self::Local { model } | Self::Frontier { model, .. } => model.as_deref(),
        }
    }
}

/// 外部 Context を差し込む予約枠。Phase 1 は保存と表示だけで、読みに行かない。
#[derive(Debug, Clone, PartialEq, Eq, KdlDeserialize, KdlSerialize)]
#[kdl(name = "mixin")]
pub struct ContextMixinSpec {
    /// 種類（例: `creo-atlas`）。
    #[kdl(argument)]
    pub kind: String,
    /// 差し込み元の識別子（例: Atlas の ID）。
    #[kdl(property)]
    pub source: Option<String>,
}

/// `bokka.kdl` の中身。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionMeta {
    pub id: String,
    pub name: String,
    pub brain: BrainSpec,
    pub color: Option<String>,
    pub enabled: bool,
    pub mixins: Vec<ContextMixinSpec>,
    pub schedules: Vec<Schedule>,
}

#[derive(Debug, KdlDeserialize, KdlSerialize)]
#[kdl(name = "id")]
struct IdNode {
    #[kdl(argument)]
    value: String,
}

#[derive(Debug, KdlDeserialize, KdlSerialize)]
#[kdl(name = "name")]
struct NameNode {
    #[kdl(argument)]
    value: String,
}

#[derive(Debug, KdlDeserialize, KdlSerialize)]
#[kdl(name = "brain")]
struct BrainNode {
    #[kdl(argument)]
    kind: String,
    #[kdl(property)]
    engine: Option<String>,
    #[kdl(property)]
    model: Option<String>,
}

#[derive(Debug, KdlDeserialize, KdlSerialize)]
#[kdl(name = "color")]
struct ColorNode {
    #[kdl(argument)]
    value: String,
}

#[derive(Debug, KdlDeserialize, KdlSerialize)]
#[kdl(name = "enabled")]
struct EnabledNode {
    #[kdl(argument)]
    value: bool,
}

#[derive(Debug, KdlDeserialize, KdlSerialize)]
#[kdl(document)]
struct MetaDoc {
    #[kdl(child, name = "id")]
    id: Option<IdNode>,
    #[kdl(child, name = "name")]
    name: Option<NameNode>,
    #[kdl(child, name = "brain")]
    brain: Option<BrainNode>,
    #[kdl(child, name = "color")]
    color: Option<ColorNode>,
    #[kdl(child, name = "enabled")]
    enabled: Option<EnabledNode>,
    #[kdl(children, name = "mixin")]
    mixins: Vec<ContextMixinSpec>,
    #[kdl(children, name = "schedule")]
    schedules: Vec<ScheduleNode>,
}

impl CompanionMeta {
    /// `bokka.kdl` を読む。`dir_id`（ディレクトリ名）と `id` が食い違うものは拒否する。
    pub fn parse_kdl(content: &str, dir_id: &str) -> Result<Self> {
        let invalid = |message: String| BokkaError::InvalidCompanion {
            id: dir_id.to_string(),
            message,
        };
        let doc: MetaDoc = club_kdl::from_str(content).map_err(|e| invalid(e.to_string()))?;
        if let Some(id) = &doc.id
            && id.value != dir_id
        {
            return Err(invalid(format!(
                "id \"{}\" がディレクトリ名と一致しません",
                id.value
            )));
        }
        let brain = match doc.brain {
            None => BrainSpec::default(),
            Some(b) => match b.kind.as_str() {
                "local" => BrainSpec::Local { model: b.model },
                "frontier" => {
                    let raw = b.engine.unwrap_or_default();
                    let engine = FrontierEngine::parse(&raw)
                        .ok_or_else(|| invalid(format!("未知の frontier engine \"{raw}\"")))?;
                    BrainSpec::Frontier {
                        engine,
                        model: b.model,
                    }
                }
                other => return Err(invalid(format!("未知の brain \"{other}\""))),
            },
        };
        let schedules = doc
            .schedules
            .into_iter()
            .map(|n| n.into_schedule(&brain))
            .collect::<Result<Vec<_>>>()
            .map_err(|e| invalid(e.to_string()))?;
        let meta = Self {
            id: dir_id.to_string(),
            name: doc.name.map_or_else(|| dir_id.to_string(), |n| n.value),
            brain,
            color: doc.color.map(|c| c.value),
            enabled: doc.enabled.is_none_or(|e| e.value),
            mixins: doc.mixins,
            schedules,
        };
        meta.validated()
    }

    pub fn to_kdl(&self) -> Result<String> {
        let brain = match &self.brain {
            BrainSpec::Local { model } => BrainNode {
                kind: "local".into(),
                engine: None,
                model: model.clone(),
            },
            BrainSpec::Frontier { engine, model } => BrainNode {
                kind: "frontier".into(),
                engine: Some(engine.id().into()),
                model: model.clone(),
            },
        };
        let doc = MetaDoc {
            id: Some(IdNode {
                value: self.id.clone(),
            }),
            name: Some(NameNode {
                value: self.name.clone(),
            }),
            brain: Some(brain),
            color: self.color.clone().map(|value| ColorNode { value }),
            enabled: Some(EnabledNode {
                value: self.enabled,
            }),
            mixins: self.mixins.clone(),
            schedules: self.schedules.iter().map(ScheduleNode::from).collect(),
        };
        club_kdl::to_string_pretty(&doc).map_err(|e| BokkaError::InvalidCompanion {
            id: self.id.clone(),
            message: format!("シリアライズ失敗: {e}"),
        })
    }

    /// 値を検証し、前後空白を落とした形で返す。
    fn validated(mut self) -> Result<Self> {
        validate_companion_id(&self.id)?;
        let invalid = |message: &str| BokkaError::InvalidCompanion {
            id: self.id.clone(),
            message: message.to_string(),
        };
        let name = self.name.trim().to_string();
        if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
            return Err(invalid("名前は 1〜40 文字で指定してください"));
        }
        if name.chars().any(char::is_control) {
            return Err(invalid("名前に制御文字は使えません"));
        }
        let model = match self.brain.model().map(str::trim) {
            None | Some("") => None,
            Some(m) if is_safe_model_name(m) => Some(m.to_string()),
            Some(_) => return Err(invalid("モデル名に使えない文字が含まれています")),
        };
        self.brain = match self.brain {
            BrainSpec::Local { .. } => BrainSpec::Local { model },
            BrainSpec::Frontier { engine, .. } => BrainSpec::Frontier { engine, model },
        };
        self.name = name;
        validate_schedules(&self.brain, &self.schedules).map_err(|e| invalid(&e.to_string()))?;
        Ok(self)
    }
}

/// モデル名は CLI の引数になる。フラグに化ける先頭 `-` と、空白・制御文字を通さない。
fn is_safe_model_name(model: &str) -> bool {
    model.len() <= MAX_MODEL_LEN
        && !model.starts_with('-')
        && model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._:/@+[]".contains(c))
}

/// companion ID を検証する（`[a-z0-9-]`、先頭は英数字、最大 [`MAX_ID_LEN`] 文字）。
pub fn validate_companion_id(id: &str) -> Result<()> {
    let reason = if id.is_empty() {
        "空です"
    } else if id.len() > MAX_ID_LEN {
        "長すぎます"
    } else if !id
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        "使えるのは a-z・0-9・- だけです"
    } else if id.starts_with('-') {
        "先頭は英数字にしてください"
    } else if is_windows_reserved(id) {
        "予約名は使えません"
    } else {
        return Ok(());
    };
    Err(BokkaError::InvalidCompanionId {
        raw: id.to_string(),
        reason: reason.to_string(),
    })
}

fn is_windows_reserved(id: &str) -> bool {
    matches!(id, "con" | "prn" | "aux" | "nul")
        || (id.len() == 4
            && (id.starts_with("com") || id.starts_with("lpt"))
            && id.as_bytes()[3].is_ascii_digit())
}

/// 名前から ID の元を作る。日本語だけの名前は英数字が残らないので `bokka` に倒す。
fn slug_from_name(name: &str) -> String {
    let mut slug = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
        // 重複回避の連番（`-9999`）を足す余地を残す。
        if slug.len() >= MAX_ID_LEN - 8 {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    if validate_companion_id(slug).is_ok() {
        slug.to_string()
    } else {
        "bokka".to_string()
    }
}

// ── path jail とファイル入出力 ──────────────────────────────────────────────────────────────

/// `<data_dir>/bokka/companions`。
#[must_use]
pub fn companions_root(data_dir: &Path) -> PathBuf {
    data_dir.join("bokka").join("companions")
}

pub(crate) fn io_err(context: &str, path: &Path, source: std::io::Error) -> BokkaError {
    BokkaError::Io {
        context: format!("{context} ({})", path.display()),
        source,
    }
}

/// 実ディレクトリなら `true`、無ければ `false`。symlink や通常ファイルはエラー。
fn is_real_dir(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => Ok(true),
        Ok(_) => Err(BokkaError::PathEscape {
            path: path.to_path_buf(),
            root: path.parent().unwrap_or(path).to_path_buf(),
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io_err("ディレクトリ確認", path, e)),
    }
}

/// companions root を正規化して返す。まだ無ければ `None`。
fn existing_root(data_dir: &Path) -> Result<Option<PathBuf>> {
    // `data_dir` 自体はユーザーが symlink で置き換えてよい。その下の 2 段は VP の持ち物なので認めない。
    let root = companions_root(data_dir);
    if !is_real_dir(&data_dir.join("bokka"))? || !is_real_dir(&root)? {
        return Ok(None);
    }
    dunce::canonicalize(&root)
        .map(Some)
        .map_err(|e| io_err("companions 正規化", &root, e))
}

fn ensure_root(data_dir: &Path) -> Result<PathBuf> {
    if let Some(root) = existing_root(data_dir)? {
        return Ok(root);
    }
    let root = companions_root(data_dir);
    fs::create_dir_all(&root).map_err(|e| io_err("companions 作成", &root, e))?;
    existing_root(data_dir)?.ok_or_else(|| BokkaError::PathEscape {
        path: root.clone(),
        root,
    })
}

/// 既存 companion のディレクトリを jail 検証付きで返す。
pub(crate) fn companion_dir(data_dir: &Path, id: &str) -> Result<PathBuf> {
    validate_companion_id(id)?;
    let not_found = || BokkaError::CompanionNotFound { id: id.to_string() };
    let root = existing_root(data_dir)?.ok_or_else(not_found)?;
    let dir = root.join(id);
    if !is_real_dir(&dir)? {
        return Err(not_found());
    }
    let canonical = dunce::canonicalize(&dir).map_err(|e| io_err("companion 正規化", &dir, e))?;
    if canonical.parent() != Some(root.as_path()) {
        return Err(BokkaError::PathEscape {
            path: canonical,
            root,
        });
    }
    Ok(canonical)
}

/// 通常ファイルだけを上限付きで読む。無ければ `None`。
pub(crate) fn read_capped(dir: &Path, file: &str, max: u64) -> Result<Option<Vec<u8>>> {
    let path = dir.join(file);
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err("ファイル確認", &path, e)),
    };
    if !meta.is_file() {
        return Err(BokkaError::PathEscape {
            path,
            root: dir.to_path_buf(),
        });
    }
    let mut bytes = Vec::new();
    fs::File::open(&path)
        .and_then(|f| f.take(max + 1).read_to_end(&mut bytes))
        .map_err(|e| io_err("読み込み", &path, e))?;
    if bytes.len() as u64 > max {
        return Err(BokkaError::CompanionFileTooLarge {
            file: file.to_string(),
            max,
        });
    }
    Ok(Some(bytes))
}

pub(crate) fn write_capped(dir: &Path, file: &str, bytes: &[u8], max: u64) -> Result<()> {
    if bytes.len() as u64 > max {
        return Err(BokkaError::CompanionFileTooLarge {
            file: file.to_string(),
            max,
        });
    }
    let path = dir.join(file);
    match fs::symlink_metadata(&path) {
        Ok(m) if !m.is_file() => {
            return Err(BokkaError::PathEscape {
                path,
                root: dir.to_path_buf(),
            });
        }
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(io_err("ファイル確認", &path, e));
        }
        _ => {}
    }
    atomic_write_bytes(&path, bytes)
}

/// 持っている間、VP のどのプロセスも companions を書き換えない。
pub(crate) struct WriteGuard {
    // 宣言順に drop される。ファイルロックを放してから、プロセス内の順番を譲る。
    _file: Option<fs::File>,
    _process: std::sync::MutexGuard<'static, ()>,
}

pub(crate) fn write_lock(data_dir: &Path) -> Result<WriteGuard> {
    let process = WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let bokka = data_dir.join("bokka");
    // まだ 1 体も居なければ守るものが無い（この後の処理は「見つからない」で終わる）。
    let file = if is_real_dir(&bokka)? {
        let path = bokka.join(LOCK_FILE);
        if fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file()) {
            return Err(BokkaError::PathEscape { path, root: bokka });
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .and_then(|f| f.lock().map(|()| f))
            .map_err(|e| io_err("companions のロック", &path, e))?;
        Some(file)
    } else {
        None
    };
    Ok(WriteGuard {
        _file: file,
        _process: process,
    })
}

// ── Markdown 2 枚 ───────────────────────────────────────────────────────────────────────────

/// 育つ 2 枚の Markdown。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompanionDocKind {
    Context,
    Memory,
}

impl CompanionDocKind {
    #[must_use]
    pub const fn file_name(self) -> &'static str {
        match self {
            Self::Context => CONTEXT_FILE,
            Self::Memory => MEMORY_FILE,
        }
    }
}

/// 読んだ時点の本文と revision（本文の SHA-256）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionDoc {
    pub text: String,
    pub revision: String,
}

impl CompanionDoc {
    #[must_use]
    pub fn new(text: String) -> Self {
        let revision = hex_lower(&Sha256::digest(text.as_bytes()));
        Self { text, revision }
    }
}

/// companion 1 体の読み込み結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Companion {
    pub meta: CompanionMeta,
    pub context: CompanionDoc,
    pub memory: CompanionDoc,
}

impl Companion {
    #[must_use]
    pub const fn doc(&self, kind: CompanionDocKind) -> &CompanionDoc {
        match kind {
            CompanionDocKind::Context => &self.context,
            CompanionDocKind::Memory => &self.memory,
        }
    }
}

/// 一覧の 1 行。`bokka.kdl` が壊れていても消さずに理由付きで出す。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionEntry {
    pub id: String,
    pub meta: std::result::Result<CompanionMeta, String>,
}

pub(crate) fn read_meta(dir: &Path, id: &str) -> Result<CompanionMeta> {
    let invalid = |message: &str| BokkaError::InvalidCompanion {
        id: id.to_string(),
        message: message.to_string(),
    };
    let bytes = read_capped(dir, META_FILE, MAX_META_BYTES)?
        .ok_or_else(|| invalid("bokka.kdl がありません"))?;
    let text =
        String::from_utf8(bytes).map_err(|_| invalid("bokka.kdl が UTF-8 ではありません"))?;
    CompanionMeta::parse_kdl(&text, id)
}

fn read_doc(dir: &Path, kind: CompanionDocKind) -> Result<CompanionDoc> {
    let bytes = read_capped(dir, kind.file_name(), MAX_DOC_BYTES)?.unwrap_or_default();
    // 読めない文字を置換して返すと、次の保存で元の内容を壊す。
    let text = String::from_utf8(bytes).map_err(|_| BokkaError::CompanionDocNotUtf8 {
        file: kind.file_name().to_string(),
    })?;
    Ok(CompanionDoc::new(text))
}

/// 名前（と任意の頭脳）だけで新しい companion を作る。
pub fn create_companion(data_dir: &Path, name: &str, brain: BrainSpec) -> Result<CompanionMeta> {
    create_companion_avoiding(data_dir, name, brain, |_| false)
}

/// `in_use` が `true` を返す ID を避けて作る。ディスクから消えていても画面が開いたままの ID を
/// 使い回すと、その下書きや会話が新しい companion と混ざる。
pub fn create_companion_avoiding(
    data_dir: &Path,
    name: &str,
    brain: BrainSpec,
    in_use: impl Fn(&str) -> bool,
) -> Result<CompanionMeta> {
    let base = slug_from_name(name);
    // 書き込み先に触る前に値を確かめる。
    let mut meta = CompanionMeta {
        id: base.clone(),
        name: name.to_string(),
        brain,
        color: None,
        enabled: true,
        mixins: Vec::new(),
        schedules: Vec::new(),
    }
    .validated()?;

    let root = ensure_root(data_dir)?;
    let _guard = write_lock(data_dir)?;
    for n in 1..=9_999u32 {
        let id = if n == 1 {
            base.clone()
        } else {
            format!("{base}-{n}")
        };
        if in_use(&id) {
            continue;
        }
        let dir = root.join(&id);
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io_err("companion 作成", &dir, e)),
        }
        meta.id = id;
        let written = (|| {
            write_capped(&dir, CONTEXT_FILE, b"", MAX_DOC_BYTES)?;
            write_capped(&dir, MEMORY_FILE, b"", MAX_DOC_BYTES)?;
            write_capped(&dir, META_FILE, meta.to_kdl()?.as_bytes(), MAX_META_BYTES)
        })();
        if let Err(e) = written {
            // 今作ったばかりの自分のディレクトリだけを片付ける。
            let _ = fs::remove_dir_all(&dir);
            return Err(e);
        }
        return Ok(meta);
    }
    Err(BokkaError::InvalidCompanionId {
        raw: base,
        reason: "同じ名前の Bokka が多すぎます".to_string(),
    })
}

/// 全 companion を ID 順に返す。
pub fn list_companions(data_dir: &Path) -> Result<Vec<CompanionEntry>> {
    let Some(root) = existing_root(data_dir)? else {
        return Ok(Vec::new());
    };
    let mut ids = BTreeSet::new();
    for entry in fs::read_dir(&root).map_err(|e| io_err("companions 走査", &root, e))? {
        let entry = entry.map_err(|e| io_err("companions 走査", &root, e))?;
        // `file_type` は symlink を辿らない。
        if entry.file_type().is_ok_and(|t| t.is_dir())
            && let Ok(id) = entry.file_name().into_string()
            && validate_companion_id(&id).is_ok()
        {
            ids.insert(id);
        }
    }
    Ok(ids
        .into_iter()
        .map(|id| CompanionEntry {
            meta: read_meta(&root.join(&id), &id).map_err(|e| e.to_string()),
            id,
        })
        .collect())
}

pub fn load_companion(data_dir: &Path, id: &str) -> Result<Companion> {
    let dir = companion_dir(data_dir, id)?;
    Ok(Companion {
        meta: read_meta(&dir, id)?,
        context: read_doc(&dir, CompanionDocKind::Context)?,
        memory: read_doc(&dir, CompanionDocKind::Memory)?,
    })
}

pub fn load_doc(data_dir: &Path, id: &str, kind: CompanionDocKind) -> Result<CompanionDoc> {
    read_doc(&companion_dir(data_dir, id)?, kind)
}

pub fn save_meta(data_dir: &Path, meta: &CompanionMeta) -> Result<CompanionMeta> {
    let meta = meta.clone().validated()?;
    let _guard = write_lock(data_dir)?;
    let dir = companion_dir(data_dir, &meta.id)?;
    write_capped(&dir, META_FILE, meta.to_kdl()?.as_bytes(), MAX_META_BYTES)?;
    Ok(meta)
}

/// `bokka.kdl` をディスク上の最新から書き換える。呼び出し側が [`write_lock`] を持っていること。
pub(crate) fn update_meta_locked(
    dir: &Path,
    id: &str,
    edit: impl FnOnce(&mut CompanionMeta) -> Result<()>,
) -> Result<CompanionMeta> {
    let mut meta = read_meta(dir, id)?;
    edit(&mut meta)?;
    let meta = meta.validated()?;
    write_capped(dir, META_FILE, meta.to_kdl()?.as_bytes(), MAX_META_BYTES)?;
    Ok(meta)
}

/// 頭脳だけを差し替える。他の項目はディスク上の最新を保つ。
///
/// 会話を外へ送る相手が増える・変わる切り替えでは、予定をすべて OFF にする
/// （無人のまま別の会社へ送り始めない）。待っている「今すぐ実行」も取り消す。
pub fn set_brain(data_dir: &Path, id: &str, brain: BrainSpec) -> Result<CompanionMeta> {
    let _guard = write_lock(data_dir)?;
    let dir = companion_dir(data_dir, id)?;
    update_meta_locked(&dir, id, |meta| {
        if let BrainSpec::Frontier { engine, .. } = &brain
            && !matches!(&meta.brain, BrainSpec::Frontier { engine: e, .. } if e == engine)
        {
            withdraw_requests_locked(&dir, id)?;
            for s in &mut meta.schedules {
                s.enabled = false;
            }
        }
        meta.brain = brain;
        Ok(())
    })
}

/// `expected_revision` を渡すと、読んだ後に外部で変わっていた時は書かずに
/// [`BokkaError::CompanionConflict`] を返す。
pub fn save_doc(
    data_dir: &Path,
    id: &str,
    kind: CompanionDocKind,
    text: &str,
    expected_revision: Option<&str>,
) -> Result<CompanionDoc> {
    let _guard = write_lock(data_dir)?;
    let dir = companion_dir(data_dir, id)?;
    if let Some(expected) = expected_revision {
        ensure_revision(&read_doc(&dir, kind)?, kind, expected)?;
    }
    write_capped(&dir, kind.file_name(), text.as_bytes(), MAX_DOC_BYTES)?;
    Ok(CompanionDoc::new(text.to_string()))
}

fn ensure_revision(current: &CompanionDoc, kind: CompanionDocKind, expected: &str) -> Result<()> {
    if current.revision == expected {
        return Ok(());
    }
    Err(BokkaError::CompanionConflict {
        file: kind.file_name().to_string(),
    })
}

pub fn save_context_md(
    data_dir: &Path,
    id: &str,
    text: &str,
    expected_revision: Option<&str>,
) -> Result<CompanionDoc> {
    save_doc(
        data_dir,
        id,
        CompanionDocKind::Context,
        text,
        expected_revision,
    )
}

pub fn save_memory_md(
    data_dir: &Path,
    id: &str,
    text: &str,
    expected_revision: Option<&str>,
) -> Result<CompanionDoc> {
    save_doc(
        data_dir,
        id,
        CompanionDocKind::Memory,
        text,
        expected_revision,
    )
}

/// 提案を対象ファイルに反映する。
///
/// 追記は今のファイルの末尾へ足す。置換は全文を消すので、Bokka が全文を読んでいて
/// （`base_revision` がある）、そこから変わっていないときだけ通す。
pub fn apply_proposal(
    data_dir: &Path,
    id: &str,
    proposal: &ContextProposal,
    base_revision: Option<&str>,
) -> Result<CompanionDoc> {
    let _guard = write_lock(data_dir)?;
    let dir = companion_dir(data_dir, id)?;
    let current = read_doc(&dir, proposal.target)?;
    if proposal.mode == ProposalMode::Replace {
        let base = base_revision.ok_or_else(|| BokkaError::CompanionPartialRead {
            file: proposal.target.file_name().to_string(),
        })?;
        ensure_revision(&current, proposal.target, base)?;
    }
    let next = proposal.preview(&current.text);
    write_capped(
        &dir,
        proposal.target.file_name(),
        next.as_bytes(),
        MAX_DOC_BYTES,
    )?;
    Ok(CompanionDoc::new(next))
}

/// companion をディレクトリごと消す。壊れた `bokka.kdl` のものも消せる。
pub fn delete_companion(data_dir: &Path, id: &str) -> Result<()> {
    let _guard = write_lock(data_dir)?;
    let dir = companion_dir(data_dir, id)?;
    // `remove_dir_all` は中の symlink を辿らず、リンクだけを消す。
    fs::remove_dir_all(&dir).map_err(|e| io_err("companion 削除", &dir, e))
}

// ── 会話履歴 ────────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompanionRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    #[default]
    Pending,
    Applied,
    Dismissed,
}

/// 会話に残す提案カード。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalRecord {
    pub proposal: ContextProposal,
    #[serde(default)]
    pub status: ProposalStatus,
    /// Bokka がこの提案を出す時に全文を読んでいた対象ファイルの revision。
    /// 長くて一部しか読ませていない時は `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_revision: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompanionMessage {
    pub id: u64,
    pub role: CompanionRole,
    pub content: String,
    pub created_at_ms: u64,
    /// 答えた頭脳（例: `Claude`、ローカルのモデル名）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proposals: Vec<ProposalRecord>,
    /// 予定が書いた発言なら、その予定の ID。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompanionChat {
    #[serde(default)]
    pub messages: Vec<CompanionMessage>,
}

impl CompanionChat {
    /// 人の発言に振る次の ID。予定の発言とは別の番号帯を使う。
    #[must_use]
    pub fn next_message_id(&self) -> u64 {
        self.messages
            .iter()
            .map(|m| m.id)
            .filter(|id| *id < SCHEDULED_ID_BASE)
            .max()
            .unwrap_or(0)
            + 1
    }

    /// 予定が書いた最後の発言の ID（無ければ 0）。ここまで見た、という目印になる。
    #[must_use]
    pub fn last_scheduled_id(&self) -> u64 {
        self.messages
            .iter()
            .filter(|m| m.schedule.is_some())
            .map(|m| m.id)
            .max()
            .unwrap_or(0)
    }

    /// `other` にだけある、予定が書いた発言を末尾に足す。足した時だけ `true`。
    ///
    /// GUI は会話をメモリに持ち、daemon はディスクに追記する。どちらの版で書く時もこれで合わせる。
    /// 人の発言は GUI だけが書くので、手元の版を正とする。
    pub fn absorb_scheduled(&mut self, other: &Self) -> bool {
        let known: BTreeSet<u64> = self.messages.iter().map(|m| m.id).collect();
        let before = self.messages.len();
        self.messages.extend(
            other
                .messages
                .iter()
                .filter(|m| m.schedule.is_some() && !known.contains(&m.id))
                .cloned(),
        );
        self.messages.len() > before
    }
}

/// 会話履歴を読む。壊れている・大きすぎる時は [`CORRUPT_CHAT_FILE`] に退避して空で始める。
pub fn load_chat(data_dir: &Path, id: &str) -> Result<CompanionChat> {
    let _guard = write_lock(data_dir)?;
    read_chat_locked(&companion_dir(data_dir, id)?, id)
}

pub(crate) fn read_chat_locked(dir: &Path, id: &str) -> Result<CompanionChat> {
    let parsed = match read_capped(dir, CHAT_FILE, MAX_CHAT_BYTES) {
        Ok(None) => return Ok(CompanionChat::default()),
        Ok(Some(bytes)) => serde_json::from_slice::<CompanionChat>(&bytes).ok(),
        Err(BokkaError::CompanionFileTooLarge { .. }) => None,
        Err(e) => return Err(e),
    };
    if let Some(chat) = parsed {
        return Ok(chat);
    }
    let from = dir.join(CHAT_FILE);
    fs::rename(&from, dir.join(CORRUPT_CHAT_FILE))
        .map_err(|e| io_err("壊れた会話履歴の退避", &from, e))?;
    tracing::warn!(id, "companion の会話履歴を解析できないため退避しました");
    Ok(CompanionChat::default())
}

fn write_chat_locked(dir: &Path, chat: &CompanionChat) -> Result<()> {
    let bytes = encode_chat_within(chat, MAX_CHAT_MESSAGES, MAX_CHAT_BYTES)?;
    write_capped(dir, CHAT_FILE, &bytes, MAX_CHAT_BYTES)
}

/// 会話履歴を保存する。上限を超える分は古い順に落とす。
/// 読んだ後に予定が追記した発言は、`chat` に無くても残す。
pub fn save_chat(data_dir: &Path, id: &str, chat: &CompanionChat) -> Result<()> {
    let _guard = write_lock(data_dir)?;
    let dir = companion_dir(data_dir, id)?;
    let mut merged = chat.clone();
    merged.absorb_scheduled(&read_chat_locked(&dir, id)?);
    write_chat_locked(&dir, &merged)
}

/// 予定 1 回分の往復。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledExchange {
    pub schedule_id: String,
    pub prompt: String,
    pub reply: String,
    pub proposals: Vec<ProposalRecord>,
    pub brain: Option<String>,
    pub now_ms: u64,
    pub elapsed_ms: u64,
}

/// 予定の往復を会話の末尾に足し、返事の ID を返す。呼び出し側が [`write_lock`] を持っていること。
pub(crate) fn append_scheduled_locked(dir: &Path, id: &str, ex: ScheduledExchange) -> Result<u64> {
    let mut chat = read_chat_locked(dir, id)?;
    let after_last = chat.messages.iter().map(|m| m.id).max().unwrap_or(0) + 1;
    // 時刻を混ぜるので、履歴が作り直された後も、GUI が覚えている古い発言と重ならない。
    let user_id = after_last.max(SCHEDULED_ID_BASE.saturating_add(ex.now_ms));
    let base = CompanionMessage {
        id: user_id,
        role: CompanionRole::User,
        content: ex.prompt,
        created_at_ms: ex.now_ms,
        brain: None,
        elapsed_ms: None,
        error: None,
        proposals: Vec::new(),
        schedule: Some(ex.schedule_id),
    };
    let reply = CompanionMessage {
        id: user_id + 1,
        role: CompanionRole::Assistant,
        content: ex.reply,
        brain: ex.brain,
        elapsed_ms: Some(ex.elapsed_ms),
        proposals: ex.proposals,
        ..base.clone()
    };
    chat.messages.extend([base, reply]);
    write_chat_locked(dir, &chat)?;
    Ok(user_id + 1)
}

fn encode_chat_within(
    chat: &CompanionChat,
    max_messages: usize,
    max_bytes: u64,
) -> Result<Vec<u8>> {
    let mut start = chat.messages.len().saturating_sub(max_messages);
    loop {
        let kept = CompanionChat {
            messages: chat.messages[start..].to_vec(),
        };
        let bytes = serde_json::to_vec_pretty(&kept).map_err(|e| BokkaError::Json {
            context: CHAT_FILE.to_string(),
            source: e,
        })?;
        if bytes.len() as u64 <= max_bytes {
            return Ok(bytes);
        }
        if kept.messages.len() <= 1 {
            return Err(BokkaError::CompanionFileTooLarge {
                file: CHAT_FILE.to_string(),
                max: max_bytes,
            });
        }
        start += kept.messages.len().div_ceil(4);
    }
}

// ── 提案 ────────────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalMode {
    Append,
    Replace,
}

/// Bokka からの「覚えておきたい」提案。人が反映するまでファイルは変わらない。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextProposal {
    pub target: CompanionDocKind,
    #[serde(default = "default_mode")]
    pub mode: ProposalMode,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

const fn default_mode() -> ProposalMode {
    ProposalMode::Append
}

impl ContextProposal {
    /// 反映した後の全文。
    #[must_use]
    pub fn preview(&self, current: &str) -> String {
        let body = self.content.trim();
        match self.mode {
            ProposalMode::Append if !current.trim().is_empty() => {
                format!("{}\n\n{body}\n", current.trim_end())
            }
            _ => format!("{body}\n"),
        }
    }

    fn from_json(raw: &str) -> Option<Self> {
        // JSON のエスケープは最大で 1 文字 12 byte（サロゲートペア）。それを超えるものは読むまでもない。
        if raw.len() > (MAX_PROPOSAL_CHARS + MAX_PROPOSAL_REASON_CHARS) * 12 + 1024 {
            return None;
        }
        let mut p: Self = serde_json::from_str(raw).ok()?;
        let len = p.content.chars().count();
        if p.content.trim().is_empty() || len > MAX_PROPOSAL_CHARS {
            return None;
        }
        p.reason = p
            .reason
            .map(|r| r.trim().chars().take(MAX_PROPOSAL_REASON_CHARS).collect())
            .filter(|r: &String| !r.is_empty());
        Some(p)
    }
}

/// Markdown のコードフェンス行なら `(記号, 個数, info)` を返す。
fn fence_line(line: &str) -> Option<(u8, usize, &str)> {
    let line = line.trim_end_matches(['\n', '\r']);
    let body = line.trim_start_matches(' ');
    if line.len() - body.len() > 3 {
        return None;
    }
    let mark = *body.as_bytes().first()?;
    if mark != b'`' && mark != b'~' {
        return None;
    }
    let count = body.bytes().take_while(|&b| b == mark).count();
    let info = body[count..].trim();
    (count >= 3 && !(mark == b'`' && info.contains('`'))).then_some((mark, count, info))
}

/// 応答から提案ブロックを抜き出し、`(残りの本文, 提案)` を返す。
///
/// ````text
/// ```bokka-proposal
/// {"target":"memory","mode":"append","content":"…","reason":"…"}
/// ```
/// ````
///
/// 読めないブロック（不正 JSON・未知の target / mode・空や過大な本文・閉じていないフェンス・上限超え）は
/// 提案にせず、本文にそのまま残す。別のコードフェンスの中の例示も拾わない。
#[must_use]
pub fn parse_proposals(text: &str) -> (String, Vec<ContextProposal>) {
    let scan = scan_proposals(text);
    if scan.proposals.is_empty() {
        return (text.to_string(), scan.proposals);
    }
    (scan.clean.trim().to_string(), scan.proposals)
}

/// ストリーミング途中の表示用。書きかけの提案ブロックを、閉じるまで隠す。
#[must_use]
pub fn visible_streaming_text(text: &str) -> String {
    let scan = scan_proposals(text);
    let shown = match scan.open_proposal_at {
        Some(at) => &scan.clean[..at],
        None => &scan.clean,
    };
    shown.trim_end().to_string()
}

struct ProposalScan {
    clean: String,
    proposals: Vec<ContextProposal>,
    /// 閉じていない提案フェンスの `clean` 内の開始位置。
    open_proposal_at: Option<usize>,
}

fn scan_proposals(text: &str) -> ProposalScan {
    struct Open {
        mark: u8,
        count: usize,
        /// 提案フェンスなら `(clean 内の開始位置, JSON 本文)`。
        proposal: Option<(usize, String)>,
    }
    let mut clean = String::with_capacity(text.len());
    let mut proposals = Vec::new();
    let mut open: Option<Open> = None;

    for line in text.split_inclusive('\n') {
        let fence = fence_line(line);
        let line_start = clean.len();
        clean.push_str(line);
        match &mut open {
            None => {
                if let Some((mark, count, info)) = fence {
                    open = Some(Open {
                        mark,
                        count,
                        proposal: (info == PROPOSAL_INFO).then(|| (line_start, String::new())),
                    });
                }
            }
            Some(o) => {
                let closes = fence
                    .is_some_and(|(m, c, info)| m == o.mark && c >= o.count && info.is_empty());
                if !closes {
                    if let Some((_, body)) = &mut o.proposal {
                        body.push_str(line);
                    }
                    continue;
                }
                if let Some((start, body)) = open.take().and_then(|o| o.proposal)
                    && proposals.len() < MAX_PROPOSALS
                    && let Some(p) = ContextProposal::from_json(&body)
                {
                    clean.truncate(start);
                    proposals.push(p);
                }
            }
        }
    }
    ProposalScan {
        clean,
        proposals,
        open_proposal_at: open.and_then(|o| o.proposal).map(|(start, _)| start),
    }
}

// ── system prompt ───────────────────────────────────────────────────────────────────────────

/// 頭脳ごとに prompt へ入れる `CONTEXT.md` / `MEMORY.md` の上限（文字、1 枚あたり）。
/// ローカルは context window が小さいので控えめにする。
const fn prompt_doc_limit(brain: &BrainSpec) -> usize {
    match brain {
        BrainSpec::Local { .. } => 3_000,
        BrainSpec::Frontier { .. } => 16_000,
    }
}

/// `text` が省略なしで prompt に入るか。
#[must_use]
pub fn fits_in_prompt(brain: &BrainSpec, text: &str) -> bool {
    text.trim().chars().count() <= prompt_doc_limit(brain)
}

const OMITTED: &str = "（長いため省略）";

/// 役割は冒頭ほど大事なので頭を、記憶は追記で伸びるので末尾（新しい方）を残す。
fn clip(text: &str, max_chars: usize, keep_tail: bool) -> String {
    let text = text.trim();
    let len = text.chars().count();
    if len <= max_chars {
        return text.to_string();
    }
    if keep_tail {
        let tail: String = text.chars().skip(len - max_chars).collect();
        format!("{OMITTED}\n{tail}")
    } else {
        let head: String = text.chars().take(max_chars).collect();
        format!("{head}\n{OMITTED}")
    }
}

/// 役割・記憶・提案の書き方を 1 つの system prompt に組む。
#[must_use]
pub fn build_companion_system_prompt(
    meta: &CompanionMeta,
    context_md: &str,
    memory_md: &str,
) -> String {
    let limit = prompt_doc_limit(&meta.brain);
    let or_empty = |s: String, empty: &str| if s.is_empty() { empty.to_string() } else { s };
    let context = or_empty(
        clip(context_md, limit, false),
        "（まだ決まっていません。会話しながら一緒に見つけてください）",
    );
    let memory = or_empty(clip(memory_md, limit, true), "（まだありません）");
    format!(
        "あなたは「{name}」。Vantage Point に常駐する相棒の Bokka です。\
簡潔で自然な日本語で会話してください。ファイル操作やコマンド実行はできません。会話だけで応えてください。\n\
\n\
# 今の役割・口調・関心事（CONTEXT.md）\n{context}\n\
\n\
# 覚えていること（MEMORY.md）\n{memory}\n\
\n\
# 役割や記憶の提案\n\
役割・口調・関心事の変化や、この先も覚えておきたい約束・事実が出てきた時だけ、返事の最後に次の形で提案できます。\
毎回出す必要はありません。相手が「反映する」を押すまで保存されないので、「覚えました」とは言わないでください。\n\
\n\
```{PROPOSAL_INFO}\n\
{{\"target\":\"memory\",\"mode\":\"append\",\"content\":\"残したい内容（Markdown）\",\"reason\":\"理由を短く\"}}\n\
```\n\
\n\
- target: \"context\"（役割・口調・関心事）か \"memory\"（覚えたこと・約束・出来事）\n\
- mode: \"append\"（末尾に追記）か \"replace\"（全文を書き直す。残したい内容もすべて含める。{OMITTED}とある文書には使えません）\n\
- 1 ブロックに JSON オブジェクトを 1 つ。content の改行は \\n と書く",
        name = meta.name,
    )
}

#[cfg(test)]
mod tests;
