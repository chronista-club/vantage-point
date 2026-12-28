use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use crate::conversation::{EngineSettings, SessionSeed};

use super::session_store::sanitize;

pub use vp_paths::{SESSION_ID_PREFIX, SESSION_SHORT_CODE_LEN};

pub type SessionKey = u32;

const SHORT_CODE_COLLISION_RETRIES: usize = 64;

/// Global セッション個体識別子（Creo EntId 互換 `ses_<Base58(UUIDv7)>`）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionId(String);

impl SessionId {
    #[must_use]
    pub fn generate() -> Self {
        Self(format!(
            "{SESSION_ID_PREFIX}{}",
            crate::node::node_id::encode_base58_uuid(uuid::Uuid::now_v7())
        ))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[must_use]
    pub fn is_valid_str(s: &str) -> bool {
        vp_paths::is_valid_session_entid(s)
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        Self::is_valid_str(&self.0)
    }

    /// UUIDv7 の先頭はタイムスタンプで同日衝突するため、乱数部の末尾 3 文字（[`SESSION_SHORT_CODE_LEN`]）を使う。
    #[must_use]
    pub fn short_code(&self) -> &str {
        self.suffix_code(SESSION_SHORT_CODE_LEN)
    }

    /// 末尾 `len` 文字の Base58 コードを返す（衝突時の 4〜22 文字伸長用）。
    #[must_use]
    pub fn suffix_code(&self, len: usize) -> &str {
        let body = self.0.strip_prefix(SESSION_ID_PREFIX).unwrap_or(&self.0);
        if len == 0 {
            return "";
        }
        match body.char_indices().rev().nth(len - 1) {
            Some((idx, _)) => &body[idx..],
            None => body,
        }
    }

    #[must_use]
    pub fn address_for_agent(&self, agent: &str) -> String {
        format!("{agent}@{}", self.short_code())
    }
}

impl From<String> for SessionId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for SessionId {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// CLI / MCP / Wire で個体セッションを指すハンドル（`ses_...` または `<agent>@<3〜22文字>`）。
///
/// 既存の役割アドレス（`agent@<repo>` / `board@<repo>` / `theworld@world`）と衝突しないよう、
/// `<agent>` 左辺は実在 engine（[`crate::conversation::EngineKind::from_agent`]）または `"shell"` のみ許可する。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SessionHandle {
    EntId(String),
    AgentCode { agent: String, code: String },
}

impl SessionHandle {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
            return None;
        }
        if SessionId::is_valid_str(trimmed) {
            return Some(Self::EntId(trimmed.to_string()));
        }
        let (left, right) = trimmed.split_once('@')?;
        if right.contains('@') {
            return None;
        }
        let agent = left.to_ascii_lowercase();
        let is_session_agent =
            crate::conversation::EngineKind::from_agent(&agent).is_some() || agent == "shell";
        if !is_session_agent {
            return None;
        }
        if let Some(body) = right.strip_prefix(SESSION_ID_PREFIX) {
            if SessionId::is_valid_str(right) {
                return Some(Self::AgentCode {
                    agent,
                    code: body.to_string(),
                });
            }
            return None;
        }
        if (SESSION_SHORT_CODE_LEN..=22).contains(&right.len())
            && right.chars().all(crate::node::node_id::is_creo_base58_char)
        {
            return Some(Self::AgentCode {
                agent,
                code: right.to_string(),
            });
        }
        None
    }

    #[must_use]
    pub fn matches_id_and_agent(&self, id: &SessionId, entry_agent: &str) -> bool {
        if !id.is_valid() {
            return false;
        }
        match self {
            Self::EntId(ent_id) => id.as_str() == ent_id,
            Self::AgentCode { agent, code } => {
                entry_agent.eq_ignore_ascii_case(agent)
                    && id
                        .as_str()
                        .strip_prefix(SESSION_ID_PREFIX)
                        .is_some_and(|body| body.ends_with(code))
            }
        }
    }

    #[must_use]
    pub fn matches_entry(&self, entry: &SessionEntry) -> bool {
        self.matches_id_and_agent(&entry.id, &entry.agent)
    }
}

impl std::fmt::Display for SessionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EntId(id) => f.write_str(id),
            Self::AgentCode { agent, code } => write!(f, "{agent}@{code}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSession {
    pub id: SessionId,
    pub lane: crate::repo::lane::LaneAddress,
    pub lane_label: String,
    pub session_key: SessionKey,
    pub agent: String,
    pub mode: SessionMode,
    pub is_root: bool,
}

impl ResolvedSession {
    #[must_use]
    pub fn short_address(&self) -> String {
        self.id.address_for_agent(&self.agent)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveSessionError {
    NotFound(String),
    Ambiguous(Vec<String>),
}

impl std::fmt::Display for ResolveSessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(query) => write!(f, "セッションが見つかりません: '{query}'"),
            Self::Ambiguous(candidates) => write!(
                f,
                "セッション指定が複数候補に一致しました（より長い末尾コード `<agent>@<4〜6文字>` またはフル EntId `ses_...` で指定してください）: {}",
                candidates.join(", ")
            ),
        }
    }
}

impl std::error::Error for ResolveSessionError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    #[default]
    Tui,
    Gui,
}

impl SessionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionMode::Tui => "tui",
            SessionMode::Gui => "gui",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "tui" => Some(SessionMode::Tui),
            "gui" => Some(SessionMode::Gui),
            _ => None,
        }
    }
}

/// session 名の由来。`Manual`（明示命名・旧 JSON 互換）は裏自動命名から保護される。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TitleOrigin {
    Manual,
    Auto,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEntry {
    /// 旧 JSON で欠落している場合は空文字既定で読み、`load_in` で採番・write-through 永続化する。
    #[serde(default)]
    pub id: SessionId,
    pub key: SessionKey,
    pub agent: String,
    // mode の無い旧 file は Tui として読む。
    #[serde(default)]
    pub mode: SessionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<EngineSettings>,
    /// 権限 mode を `settings` に持たない engine（Claude / Codex / VPCode）の mode。`None` は engine ごとの起動時の既定。
    /// Codex は会話自身が権限を覚えるので、新しい会話を始める時だけ使う。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    /// 新しい会話を始める時だけ使う Codex の model。effort と組にできた設定は `settings` が持つ。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_model: Option<String>,
    /// 最終応答の完了。会話IDを伴うので新しい会話へ時刻を流用しない。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_response: Option<ResponseStamp>,
    /// session の表示名。None は既定名（lead / slug）に倒す。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// session 名の由来。旧 JSON で `title: Some(_)` かつ本欄が `None` の場合は実効 `Manual` とみなす。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_origin: Option<TitleOrigin>,
    /// engine が最後に送ってきた題（agy の `session_info_update`。`Manual` で採用しなかった分も含む）。
    /// engine は会話を開くたびに同じ題を送り直すので、これと同じなら新しい題とはみなさず、その後に付いた新しい自動タイトルを巻き戻さない。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponseStamp {
    pub conversation: String,
    pub at: u64,
}

impl SessionEntry {
    pub fn response_at(&self) -> Option<u64> {
        self.last_response
            .as_ref()
            .filter(|stamp| {
                stamp.at > 0 && self.conversation.as_deref() == Some(stamp.conversation.as_str())
            })
            .map(|stamp| stamp.at)
    }

    /// 実効的なタイトル由来を返す。
    /// 無題なら `None`。旧 JSON で `title: Some(_)` かつ `title_origin: None` の場合は `Manual` として保護する。
    pub fn effective_title_origin(&self) -> Option<TitleOrigin> {
        let has_title = self.title.as_deref().is_some_and(|t| !t.trim().is_empty());
        if !has_title {
            return None;
        }
        Some(self.title_origin.unwrap_or(TitleOrigin::Manual))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRegistry {
    pub focused: SessionKey,
    // root の無い旧 file では、従来の代表 session である key 1 を使う。
    #[serde(default = "default_root")]
    pub root: SessionKey,
    pub next: SessionKey,
    pub sessions: Vec<SessionEntry>,
}

fn default_root() -> SessionKey {
    1
}

impl SessionRegistry {
    /// 台帳が無い・読めない時の既定。保存できていない root も既定プロファイルで動かす
    /// （ここで権限の指定が欠けると、engine の緩い既定で始まる）。
    fn single(default_agent: &str) -> Self {
        let seed = crate::conversation::engine_profile::seed_for_new_session(default_agent, None);
        Self {
            focused: 1,
            root: 1,
            next: 2,
            sessions: vec![SessionEntry {
                id: SessionId::generate(),
                key: 1,
                agent: default_agent.to_string(),
                mode: SessionMode::Tui,
                conversation: None,
                settings: seed.settings,
                permission_mode: seed.permission_mode,
                start_model: seed.start_model,
                last_response: None,
                title: None,
                title_origin: None,
                engine_title: None,
            }],
        }
    }

    fn needs_id_backfill(&self) -> bool {
        let mut seen = std::collections::HashSet::with_capacity(self.sessions.len());
        self.sessions
            .iter()
            .any(|s| !s.id.is_valid() || !seen.insert(s.id.as_str()))
    }

    fn ensure_session_ids_avoiding(
        &mut self,
        used_ids: &mut std::collections::HashSet<String>,
        used_short_codes: &mut std::collections::HashSet<String>,
    ) -> bool {
        let mut changed = false;
        let mut local_seen = std::collections::HashSet::with_capacity(self.sessions.len());
        for entry in &self.sessions {
            if entry.id.is_valid() && local_seen.insert(entry.id.as_str().to_string()) {
                used_ids.insert(entry.id.as_str().to_string());
                used_short_codes.insert(entry.id.short_code().to_string());
            }
        }
        let mut seen = std::collections::HashSet::with_capacity(self.sessions.len());
        for entry in &mut self.sessions {
            if !entry.id.is_valid() || !seen.insert(entry.id.clone()) {
                let fresh =
                    mint_unique_session_id_with(used_ids, used_short_codes, SessionId::generate);
                seen.insert(fresh.clone());
                entry.id = fresh;
                changed = true;
            }
        }
        changed
    }

    fn is_valid(&self) -> bool {
        !self.sessions.is_empty()
            && self.sessions.iter().all(|s| s.key >= 1)
            && self
                .sessions
                .iter()
                .enumerate()
                .all(|(i, s)| !self.sessions[..i].iter().any(|t| t.key == s.key))
            && self.sessions.iter().any(|s| s.key == self.focused)
            && self.sessions.iter().any(|s| s.key == self.root)
            && self.sessions.iter().all(|s| s.key < self.next)
    }
}

// key 1 は旧 state file と同じ素の lane 名を使い、key 2 以降だけ suffix を付ける。
pub fn session_label(lane_label: &str, key: SessionKey) -> String {
    if key <= 1 {
        lane_label.to_string()
    } else {
        format!("{lane_label}#{key}")
    }
}

fn registry_file_in(base: &Path, repo: &str, lane: &str) -> PathBuf {
    base.join("conversation_sessions")
        .join(format!("{}__{}.json", sanitize(repo), sanitize(lane)))
}

// 並行 load-modify-save で更新を失わないよう、registry の変更は共通 lock で直列化する。
static MUTATION: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn mutation_guard() -> std::sync::MutexGuard<'static, ()> {
    MUTATION.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn parse_session_label(label: &str) -> (&str, SessionKey) {
    if let Some((prefix, suffix)) = label.rsplit_once('#')
        && !prefix.is_empty()
        && let Ok(key) = suffix.parse::<SessionKey>()
        && key >= 1
    {
        return (prefix, key);
    }
    (label, 1)
}

fn is_valid_conversation(agent: &str, id: &str) -> bool {
    use crate::conversation::EngineKind;
    match EngineKind::from_agent(agent) {
        Some(EngineKind::Claude) => super::cc_session::is_valid_session_id(id),
        Some(EngineKind::Codex) => super::codex_session::is_valid_thread_id(id),
        Some(EngineKind::Grok | EngineKind::Agy | EngineKind::Muse | EngineKind::Bokka) => {
            !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        }
        Some(EngineKind::OpenCode) => id.strip_prefix("ses_").is_some_and(|rest| {
            !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric())
        }),
        Some(EngineKind::Vpcode) => {
            !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        }
        None => false,
    }
}

pub fn default_mode_for_agent(agent: &str) -> SessionMode {
    match crate::conversation::EngineKind::from_agent(agent) {
        Some(k) if k.chat_capable() => SessionMode::Gui,
        _ => SessionMode::Tui,
    }
}

pub fn exists_in(base: &Path, repo: &str, lane: &str) -> bool {
    registry_file_in(base, repo, lane).exists()
}

pub fn exists(repo: &str, lane: &str) -> bool {
    exists_in(&crate::config::vp_state_dir(), repo, lane)
}

fn migrate_legacy_settings(v: &mut serde_json::Value) {
    let Some(sessions) = v.get_mut("sessions").and_then(|s| s.as_array_mut()) else {
        return;
    };
    for entry in sessions.iter_mut() {
        let Some(obj) = entry.as_object_mut() else {
            continue;
        };
        let legacy_model = obj.remove("model");
        let legacy_codex = obj.remove("codex_selection");
        if obj.contains_key("settings") {
            continue;
        }
        let agent = obj.get("agent").and_then(|a| a.as_str()).unwrap_or("");
        let kind = crate::conversation::EngineKind::from_agent(agent);
        let migrated = match (kind, legacy_codex, legacy_model) {
            (Some(crate::conversation::EngineKind::Codex), Some(sel), _) if !sel.is_null() => {
                Some(serde_json::json!({ "codex": sel }))
            }
            (Some(kind), _, Some(serde_json::Value::String(model))) => {
                EngineSettings::from_model(kind, model).and_then(|s| serde_json::to_value(s).ok())
            }
            _ => None,
        };
        if let Some(settings) = migrated {
            obj.insert("settings".to_string(), settings);
        }
    }
}

fn parse_raw_registry(raw: &str) -> Option<SessionRegistry> {
    serde_json::from_str::<serde_json::Value>(raw)
        .map(|mut v| {
            migrate_legacy_settings(&mut v);
            v
        })
        .and_then(serde_json::from_value::<SessionRegistry>)
        .ok()
        .filter(SessionRegistry::is_valid)
}

fn collect_existing_ids_and_short_codes(
    base: &Path,
) -> (
    std::collections::HashSet<String>,
    std::collections::HashSet<String>,
) {
    let mut ids = std::collections::HashSet::new();
    let mut shorts = std::collections::HashSet::new();
    let Ok(entries) = std::fs::read_dir(base.join("conversation_sessions")) else {
        return (ids, shorts);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Some(reg) = parse_raw_registry(&raw) else {
            continue;
        };
        for s in &reg.sessions {
            if s.id.is_valid() {
                ids.insert(s.id.as_str().to_string());
                shorts.insert(s.id.short_code().to_string());
            }
        }
    }
    (ids, shorts)
}

fn mint_unique_session_id_with(
    used_ids: &mut std::collections::HashSet<String>,
    used_short_codes: &mut std::collections::HashSet<String>,
    mut gen_fn: impl FnMut() -> SessionId,
) -> SessionId {
    for _ in 0..SHORT_CODE_COLLISION_RETRIES {
        let cand = gen_fn();
        if cand.is_valid()
            && !used_ids.contains(cand.as_str())
            && !used_short_codes.contains(cand.short_code())
        {
            used_ids.insert(cand.as_str().to_string());
            used_short_codes.insert(cand.short_code().to_string());
            return cand;
        }
    }
    loop {
        let cand = gen_fn();
        if cand.is_valid() && used_ids.insert(cand.as_str().to_string()) {
            used_short_codes.insert(cand.short_code().to_string());
            return cand;
        }
    }
}

fn mint_unique_session_id_in(base: &Path, current_reg: &SessionRegistry) -> SessionId {
    let (mut used_ids, mut used_shorts) = collect_existing_ids_and_short_codes(base);
    for s in &current_reg.sessions {
        if s.id.is_valid() {
            used_ids.insert(s.id.as_str().to_string());
            used_shorts.insert(s.id.short_code().to_string());
        }
    }
    mint_unique_session_id_with(&mut used_ids, &mut used_shorts, SessionId::generate)
}

fn single_in(base: &Path, default_agent: &str) -> SessionRegistry {
    let (mut used_ids, mut used_shorts) = collect_existing_ids_and_short_codes(base);
    let mut reg = SessionRegistry::single(default_agent);
    if let Some(root) = reg.sessions.first_mut() {
        root.id = mint_unique_session_id_with(&mut used_ids, &mut used_shorts, SessionId::generate);
    }
    reg
}

fn load_in_locked(base: &Path, repo: &str, lane: &str, default_agent: &str) -> SessionRegistry {
    match std::fs::read_to_string(registry_file_in(base, repo, lane)) {
        Ok(raw) => match parse_raw_registry(&raw) {
            Some(mut reg) => {
                if reg.needs_id_backfill() {
                    let (mut used_ids, mut used_shorts) =
                        collect_existing_ids_and_short_codes(base);
                    if reg.ensure_session_ids_avoiding(&mut used_ids, &mut used_shorts)
                        && let Err(e) = save_in(base, repo, lane, &reg)
                    {
                        tracing::warn!(
                            "session registry の EntId バックフィル保存に失敗（repo={repo}, lane={lane}）: {e}"
                        );
                    }
                }
                reg
            }
            None => {
                tracing::warn!(
                    "session registry が不正のため既定形に解決（repo={repo}, lane={lane}）"
                );
                single_in(base, default_agent)
            }
        },
        Err(_) => single_in(base, default_agent),
    }
}

pub fn load_in(base: &Path, repo: &str, lane: &str, default_agent: &str) -> SessionRegistry {
    match std::fs::read_to_string(registry_file_in(base, repo, lane)) {
        Ok(raw) => match parse_raw_registry(&raw) {
            Some(reg) if !reg.needs_id_backfill() => reg,
            Some(_) => {
                let _guard = mutation_guard();
                load_in_locked(base, repo, lane, default_agent)
            }
            None => {
                tracing::warn!(
                    "session registry が不正のため既定形に解決（repo={repo}, lane={lane}）"
                );
                SessionRegistry::single(default_agent)
            }
        },
        Err(_) => SessionRegistry::single(default_agent),
    }
}

// 別 process の reader が書きかけを読んで既定へ戻らないよう、tmp + rename で置換する。
pub fn save_in(base: &Path, repo: &str, lane: &str, reg: &SessionRegistry) -> std::io::Result<()> {
    if !reg.is_valid() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("session registry が不変条件違反（repo={repo}, lane={lane}）"),
        ));
    }
    let path = registry_file_in(base, repo, lane);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let json = if reg.needs_id_backfill() {
        let (mut used_ids, mut used_shorts) = collect_existing_ids_and_short_codes(base);
        let mut filled = reg.clone();
        filled.ensure_session_ids_avoiding(&mut used_ids, &mut used_shorts);
        serde_json::to_string_pretty(&filled).map_err(std::io::Error::other)?
    } else {
        serde_json::to_string_pretty(reg).map_err(std::io::Error::other)?
    };
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, &path)
}

pub fn create_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    agent: &str,
    mode: SessionMode,
    focus: bool,
) -> std::io::Result<SessionKey> {
    create_with_conversation_in(
        base,
        repo,
        lane,
        default_agent,
        agent,
        mode,
        focus,
        None,
        SessionSeed::default(),
    )
}

/// 会話 id と設定を持った session を 1 回の保存で作る。
///
/// 作ってから会話 id を書くと、その間に engine が起きて新規の会話を始め、id を上書きし得る。
#[allow(clippy::too_many_arguments)]
pub fn create_with_conversation_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    agent: &str,
    mode: SessionMode,
    focus: bool,
    conversation: Option<&str>,
    seed: SessionSeed,
) -> std::io::Result<SessionKey> {
    if let Some(id) = conversation
        && !is_valid_conversation(agent, id)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("会話 id の形式が違います（agent={agent}, id={id}）"),
        ));
    }
    let _guard = mutation_guard();
    let mut reg = load_in_locked(base, repo, lane, default_agent);
    let id = mint_unique_session_id_in(base, &reg);
    let key = reg.next;
    reg.next += 1;
    reg.sessions.push(SessionEntry {
        id,
        key,
        agent: agent.to_string(),
        mode,
        conversation: conversation.map(str::to_string),
        settings: seed.settings,
        permission_mode: seed.permission_mode,
        start_model: seed.start_model,
        last_response: None,
        title: None,
        title_origin: None,
        engine_title: None,
    });
    if focus {
        reg.focused = key;
    }
    save_in(base, repo, lane, &reg)?;
    Ok(key)
}

pub fn create_root_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    agent: &str,
    mode: SessionMode,
    seed: SessionSeed,
) -> std::io::Result<SessionKey> {
    let _guard = mutation_guard();
    let mut reg = load_in_locked(base, repo, lane, default_agent);
    let id = mint_unique_session_id_in(base, &reg);
    let key = reg.next;
    reg.next += 1;
    reg.sessions.push(SessionEntry {
        id,
        key,
        agent: agent.to_string(),
        mode,
        conversation: None,
        settings: seed.settings,
        permission_mode: seed.permission_mode,
        start_model: seed.start_model,
        last_response: None,
        title: None,
        title_origin: None,
        engine_title: None,
    });
    reg.focused = key;
    reg.root = key;
    save_in(base, repo, lane, &reg)?;
    Ok(key)
}

pub fn focus_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    key: SessionKey,
) -> std::io::Result<()> {
    let _guard = mutation_guard();
    let mut reg = load_in_locked(base, repo, lane, default_agent);
    if !reg.sessions.iter().any(|s| s.key == key) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("session が存在しません（repo={repo}, lane={lane}, session={key}）"),
        ));
    }
    reg.focused = key;
    save_in(base, repo, lane, &reg)
}

pub fn set_root_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    key: SessionKey,
) -> std::io::Result<()> {
    let _guard = mutation_guard();
    let mut reg = load_in_locked(base, repo, lane, default_agent);
    if !reg.sessions.iter().any(|s| s.key == key) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("session が存在しません（repo={repo}, lane={lane}, session={key}）"),
        ));
    }
    reg.focused = key;
    reg.root = key;
    save_in(base, repo, lane, &reg)
}

pub fn remove_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    key: SessionKey,
) -> std::io::Result<SessionKey> {
    let _guard = mutation_guard();
    let mut reg = load_in_locked(base, repo, lane, default_agent);
    if !reg.sessions.iter().any(|s| s.key == key) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("session が存在しません（repo={repo}, lane={lane}, session={key}）"),
        ));
    }
    if key == reg.root {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "root session は取り除けません（repo={repo}, lane={lane}, session={key}。root を移すか fresh restart で素に戻せます）"
            ),
        ));
    }
    reg.sessions.retain(|s| s.key != key);
    if reg.focused == key {
        reg.focused = reg.sessions[0].key;
    }
    save_in(base, repo, lane, &reg)?;
    Ok(reg.focused)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportTrigger {
    Issued,
    Spoken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationRecordOutcome {
    Recorded,
    Unchanged,
    KeptExisting,
    IgnoredNonClaude,
    RejectedInvalid,
    // 名乗った session が無い時に root へ落とすと、無関係な会話 ID を上書きしてしまう。
    UnknownSession,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportTarget {
    // session を名乗らない旧 binary からの報告は、互換性のため root 宛として扱う。
    Unspecified,
    Session(SessionKey),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConversationReport<'a> {
    pub target: ReportTarget,
    pub conversation: &'a str,
    pub trigger: ReportTrigger,
}

pub fn record_conversation_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    report: ConversationReport<'_>,
    has_conversation: impl Fn(&str) -> bool,
) -> std::io::Result<ConversationRecordOutcome> {
    let _guard = mutation_guard();
    let mut reg = load_in_locked(base, repo, lane, default_agent);
    let session_id = report.conversation;
    let key = match report.target {
        // session を名乗らない旧 sender の報告は、従来の宛先に相当する root へ記録する。
        ReportTarget::Unspecified => reg.root,
        ReportTarget::Session(k) => k,
    };
    let Some(entry) = reg.sessions.iter_mut().find(|s| s.key == key) else {
        // Unspecified で来た場合は is_valid が root 実在を保証するため到達しない。
        // Session(k) の不在はここ = **root に落とさず** UnknownSession で返す。
        return Ok(ConversationRecordOutcome::UnknownSession);
    };
    if !matches!(
        crate::conversation::EngineKind::from_agent(&entry.agent),
        Some(crate::conversation::EngineKind::Claude)
    ) {
        return Ok(ConversationRecordOutcome::IgnoredNonClaude);
    }
    if !is_valid_conversation(&entry.agent, session_id) {
        return Ok(ConversationRecordOutcome::RejectedInvalid);
    }
    match &entry.conversation {
        Some(cur) if cur == session_id => Ok(ConversationRecordOutcome::Unchanged),
        Some(cur) if report.trigger == ReportTrigger::Issued && has_conversation(cur) => {
            // resume 失敗の fallback が発行した幻 session で、健在な会話への復帰路を上書きしない。
            Ok(ConversationRecordOutcome::KeptExisting)
        }
        _ => {
            entry.conversation = Some(session_id.to_string());
            save_in(base, repo, lane, &reg)?;
            Ok(ConversationRecordOutcome::Recorded)
        }
    }
}

pub fn record_codex_conversation_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    session: SessionKey,
    thread_id: &str,
) -> std::io::Result<bool> {
    let _guard = mutation_guard();
    let mut reg = load_in_locked(base, repo, lane, default_agent);
    let entry = reg
        .sessions
        .iter_mut()
        .find(|s| s.key == session)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "unknown Codex Console session",
            )
        })?;
    if !matches!(
        crate::conversation::EngineKind::from_agent(&entry.agent),
        Some(crate::conversation::EngineKind::Codex)
    ) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Codex report targets a different engine",
        ));
    }
    if !super::codex_session::is_valid_thread_id(thread_id)
        || uuid::Uuid::parse_str(thread_id).is_err()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid Codex thread ID",
        ));
    }
    if entry.conversation.as_deref() == Some(thread_id) {
        return Ok(false);
    }
    entry.conversation = Some(thread_id.to_owned());
    save_in(base, repo, lane, &reg)?;
    Ok(true)
}

pub fn set_conversation_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    key: SessionKey,
    conversation: Option<&str>,
) -> std::io::Result<bool> {
    let _guard = mutation_guard();
    let mut reg = load_in_locked(base, repo, lane, default_agent);
    let Some(entry) = reg.sessions.iter_mut().find(|s| s.key == key) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("session が存在しません（repo={repo}, lane={lane}, session={key}）"),
        ));
    };
    if let Some(id) = conversation
        && !is_valid_conversation(&entry.agent, id)
    {
        tracing::warn!(
            "会話 id が形式外のため書かず（repo={repo}, lane={lane}, session={key}, agent={}）",
            entry.agent
        );
        return Ok(false);
    }
    let new = conversation.map(str::to_string);
    if entry.conversation == new {
        return Ok(false);
    }
    entry.conversation = new;
    save_in(base, repo, lane, &reg)?;
    Ok(true)
}

pub fn record_response_in(
    base: &Path,
    repo: &str,
    lane: &str,
    key: SessionKey,
    conversation: &str,
    at: u64,
) -> std::io::Result<bool> {
    let _guard = mutation_guard();
    let mut reg = load_in_locked(base, repo, lane, "");
    let Some(entry) = reg.sessions.iter_mut().find(|s| s.key == key) else {
        return Ok(false);
    };
    if at == 0
        || conversation.is_empty()
        || entry.conversation.as_deref() != Some(conversation)
        || entry.response_at().is_some_and(|previous| previous >= at)
    {
        return Ok(false);
    }
    entry.last_response = Some(ResponseStamp {
        conversation: conversation.to_string(),
        at,
    });
    save_in(base, repo, lane, &reg)?;
    Ok(true)
}

pub fn set_settings_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    key: SessionKey,
    settings: Option<EngineSettings>,
) -> std::io::Result<bool> {
    update_settings_in(base, repo, lane, default_agent, key, |_| settings)
}

// engine の応答待ちを挟んで読み書きを分けると、並行した設定変更で片方の軸が消える。
pub fn update_settings_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    key: SessionKey,
    f: impl FnOnce(Option<&EngineSettings>) -> Option<EngineSettings>,
) -> std::io::Result<bool> {
    let _guard = mutation_guard();
    let mut reg = load_in_locked(base, repo, lane, default_agent);
    let Some(entry) = reg.sessions.iter_mut().find(|s| s.key == key) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("session が存在しません（repo={repo}, lane={lane}, session={key}）"),
        ));
    };
    let settings = f(entry.settings.as_ref());
    if let Some(s) = &settings {
        let expected = s.kind().agent_name();
        if entry.agent != expected {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "settings の engine が session と一致しません（repo={repo}, lane={lane}, session={key}, agent={}, settings={expected}）",
                    entry.agent
                ),
            ));
        }
        if let Err(e) = s.validate_shape() {
            tracing::warn!(
                "settings が形式外のため書かず（repo={repo}, lane={lane}, session={key}）: {e}"
            );
            return Ok(false);
        }
    }
    if entry.settings == settings {
        return Ok(false);
    }
    entry.settings = settings;
    save_in(base, repo, lane, &reg)?;
    Ok(true)
}

pub fn set_permission_mode_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    key: SessionKey,
    mode: Option<&str>,
) -> std::io::Result<bool> {
    let _guard = mutation_guard();
    let mut reg = load_in_locked(base, repo, lane, default_agent);
    let Some(entry) = reg.sessions.iter_mut().find(|s| s.key == key) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("session が存在しません（repo={repo}, lane={lane}, session={key}）"),
        ));
    };
    if entry.permission_mode.as_deref() == mode {
        return Ok(false);
    }
    entry.permission_mode = mode.map(str::to_string);
    save_in(base, repo, lane, &reg)?;
    Ok(true)
}

pub fn set_permission_mode(
    repo: &str,
    lane: &str,
    default_agent: &str,
    key: SessionKey,
    mode: Option<&str>,
) -> std::io::Result<bool> {
    set_permission_mode_in(
        &crate::config::vp_state_dir(),
        repo,
        lane,
        default_agent,
        key,
        mode,
    )
}

/// すでに台帳にある、まだ会話の無い session に初期設定を書く。
/// 権限だけが欠けた台帳を残さないよう、1 回の保存で書く。
pub fn apply_seed(
    repo: &str,
    lane: &str,
    default_agent: &str,
    key: SessionKey,
    seed: SessionSeed,
) -> std::io::Result<()> {
    let base = crate::config::vp_state_dir();
    if seed.is_empty() && !exists_in(&base, repo, lane) {
        return Ok(());
    }
    let _guard = mutation_guard();
    let mut reg = load_in_locked(&base, repo, lane, default_agent);
    let entry = reg
        .sessions
        .iter_mut()
        .find(|s| s.key == key)
        .filter(|s| {
            seed.settings
                .as_ref()
                .is_none_or(|settings| settings.kind().agent_name() == s.agent)
        })
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("初期設定を書ける session がありません（repo={repo}, lane={lane}, session={key}）"),
            )
        })?;
    // 空の軸も書く。作りかけで終わった同名の lane の設定が残っていることがある。
    entry.settings = seed.settings;
    entry.permission_mode = seed.permission_mode;
    entry.start_model = seed.start_model;
    save_in(&base, repo, lane, &reg)
}

/// 一度も発話しないまま畳まれた、同じ名前の lane の台帳を消す。会話があれば続きなので残す。
pub fn clear_unspoken_in(base: &Path, repo: &str, lane: &str) -> std::io::Result<()> {
    let _guard = mutation_guard();
    let path = registry_file_in(base, repo, lane);
    let unspoken = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<SessionRegistry>(&raw).ok())
        .is_some_and(|reg| reg.sessions.iter().all(|s| s.conversation.is_none()));
    if unspoken {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

pub fn set_model_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    key: SessionKey,
    model: Option<&str>,
) -> std::io::Result<bool> {
    let agent = {
        let _guard = mutation_guard();
        load_in_locked(base, repo, lane, default_agent)
            .sessions
            .iter()
            .find(|s| s.key == key)
            .map(|s| s.agent.clone())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("session が存在しません（repo={repo}, lane={lane}, session={key}）"),
                )
            })?
    };
    let settings = match model {
        None => None,
        Some(m) => {
            let Some(kind) = crate::conversation::EngineKind::from_agent(&agent) else {
                tracing::warn!(
                    "agent {agent:?} は engine を持たないため model を書かず（repo={repo}, lane={lane}, session={key}）"
                );
                return Ok(false);
            };
            match EngineSettings::from_model(kind, m.to_string()) {
                Some(s) => Some(s),
                None => {
                    tracing::warn!(
                        "{agent} は VP からの model 指定を受けないため書かず（repo={repo}, lane={lane}, session={key}, model={m:?}）"
                    );
                    return Ok(false);
                }
            }
        }
    };
    set_settings_in(base, repo, lane, default_agent, key, settings)
}

pub fn set_settings(
    repo: &str,
    lane: &str,
    default_agent: &str,
    key: SessionKey,
    settings: Option<EngineSettings>,
) -> std::io::Result<bool> {
    set_settings_in(
        &crate::config::vp_state_dir(),
        repo,
        lane,
        default_agent,
        key,
        settings,
    )
}

pub fn update_settings(
    repo: &str,
    lane: &str,
    default_agent: &str,
    key: SessionKey,
    f: impl FnOnce(Option<&EngineSettings>) -> Option<EngineSettings>,
) -> std::io::Result<bool> {
    update_settings_in(
        &crate::config::vp_state_dir(),
        repo,
        lane,
        default_agent,
        key,
        f,
    )
}

pub fn set_model(
    repo: &str,
    lane: &str,
    default_agent: &str,
    key: SessionKey,
    model: Option<&str>,
) -> std::io::Result<bool> {
    set_model_in(
        &crate::config::vp_state_dir(),
        repo,
        lane,
        default_agent,
        key,
        model,
    )
}

pub fn focused_in(base: &Path, repo: &str, lane: &str) -> SessionKey {
    let Ok(raw) = std::fs::read_to_string(registry_file_in(base, repo, lane)) else {
        return 1;
    };
    match serde_json::from_str::<SessionRegistry>(&raw) {
        Ok(reg) if reg.is_valid() => reg.focused,
        _ => 1,
    }
}

pub fn root_in(base: &Path, repo: &str, lane: &str) -> SessionKey {
    let Ok(raw) = std::fs::read_to_string(registry_file_in(base, repo, lane)) else {
        return 1;
    };
    match serde_json::from_str::<SessionRegistry>(&raw) {
        Ok(reg) if reg.is_valid() => reg.root,
        _ => 1,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootSessionSnapshot {
    pub key: SessionKey,
    pub agent: String,
    pub mode: SessionMode,
    pub conversation: Option<String>,
}

// agent・mode・conversation を一体で読み、別の情報源を混ぜた torn read を避ける。
pub fn root_snapshot_in(base: &Path, repo: &str, lane: &str) -> Option<RootSessionSnapshot> {
    let raw = std::fs::read_to_string(registry_file_in(base, repo, lane)).ok()?;
    let reg = serde_json::from_str::<SessionRegistry>(&raw).ok()?;
    if !reg.is_valid() {
        return None;
    }
    let entry = reg.sessions.iter().find(|s| s.key == reg.root)?;
    Some(RootSessionSnapshot {
        key: entry.key,
        agent: entry.agent.clone(),
        mode: entry.mode,
        conversation: entry.conversation.clone(),
    })
}

pub fn session_snapshot_in(
    base: &Path,
    repo: &str,
    lane: &str,
    key: SessionKey,
) -> Option<RootSessionSnapshot> {
    let raw = std::fs::read_to_string(registry_file_in(base, repo, lane)).ok()?;
    let reg = serde_json::from_str::<SessionRegistry>(&raw).ok()?;
    if !reg.is_valid() {
        return None;
    }
    let entry = reg.sessions.iter().find(|s| s.key == key)?;
    Some(RootSessionSnapshot {
        key: entry.key,
        agent: entry.agent.clone(),
        mode: entry.mode,
        conversation: entry.conversation.clone(),
    })
}

pub fn root_mode_in(base: &Path, repo: &str, lane: &str) -> SessionMode {
    root_snapshot_in(base, repo, lane)
        .map(|s| s.mode)
        .unwrap_or(SessionMode::Tui)
}

pub fn set_root_mode_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    mode: SessionMode,
) -> std::io::Result<bool> {
    let _guard = mutation_guard();
    let mut reg = load_in_locked(base, repo, lane, default_agent);
    let root = reg.root;
    let Some(entry) = reg.sessions.iter_mut().find(|s| s.key == root) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("root session が存在しません（repo={repo}, lane={lane}, root={root}）"),
        ));
    };
    if entry.mode == mode && exists_in(base, repo, lane) {
        return Ok(false);
    }
    let changed = entry.mode != mode;
    entry.mode = mode;
    save_in(base, repo, lane, &reg)?;
    Ok(changed)
}

pub fn set_session_mode_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    session: SessionKey,
    mode: SessionMode,
) -> std::io::Result<bool> {
    let _guard = mutation_guard();
    let mut reg = load_in_locked(base, repo, lane, default_agent);
    let Some(entry) = reg.sessions.iter_mut().find(|s| s.key == session) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("session が存在しません（repo={repo}, lane={lane}, session={session}）"),
        ));
    };
    if entry.mode == mode && exists_in(base, repo, lane) {
        return Ok(false);
    }
    let changed = entry.mode != mode;
    entry.mode = mode;
    save_in(base, repo, lane, &reg)?;
    Ok(changed)
}

/// session 名の上限（文字数）。sidebar の 1 行に収まらない長さは保存しても読めない。
pub const SESSION_TITLE_MAX_CHARS: usize = 80;

/// 入力された session 名を保存できる形にそろえる（data → data）。
/// 制御文字（改行を含む）は空白に倒して 1 行にし、連続空白を 1 つに詰める。
/// 空になったら None（= 既定名に戻す）。
pub fn normalize_session_title(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    let flat: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let joined = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.is_empty() {
        return None;
    }
    // 切った境目が空白なら末尾に残るので、切った後にもう一度詰める。
    let clamped: String = joined.chars().take(SESSION_TITLE_MAX_CHARS).collect();
    Some(clamped.trim_end().to_string())
}

/// session 名を更新する。`session` 省略時は focused（root 決め打ちにしない）。
/// 戻り値は対象 key と保存した（正規化後の）名前。
pub fn set_title_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    session: Option<SessionKey>,
    title: Option<&str>,
) -> std::io::Result<(SessionKey, Option<String>)> {
    let _guard = mutation_guard();
    let mut reg = load_in_locked(base, repo, lane, default_agent);
    let key = session.unwrap_or(reg.focused);
    let Some(entry) = reg.sessions.iter_mut().find(|s| s.key == key) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("session が存在しません（repo={repo}, lane={lane}, session={key}）"),
        ));
    };
    let title = normalize_session_title(title);
    let origin = title.as_ref().map(|_| TitleOrigin::Manual);
    if entry.title != title || entry.title_origin != origin {
        entry.title = title.clone();
        entry.title_origin = origin;
        save_in(base, repo, lane, &reg)?;
    }
    Ok((key, title))
}

pub fn set_title(
    repo: &str,
    lane: &str,
    default_agent: &str,
    session: Option<SessionKey>,
    title: Option<&str>,
) -> std::io::Result<(SessionKey, Option<String>)> {
    set_title_in(
        &crate::config::vp_state_dir(),
        repo,
        lane,
        default_agent,
        session,
        title,
    )
}

/// engine 側で付いた名前（Claude の `/rename` など）を取り込む。人が付けた名前なので `Manual`。
/// 同じ名前なら由来も変えない（`Auto` を `Manual` に変えると自動命名が止まる）。
/// 消えた lane の registry を作り直さないよう、file が無ければ何もしない。変更した時だけ `Ok(true)`。
pub fn adopt_engine_title_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    session: SessionKey,
    title: &str,
) -> std::io::Result<bool> {
    let Some(title) = normalize_session_title(Some(title)) else {
        return Ok(false);
    };
    let _guard = mutation_guard();
    if !exists_in(base, repo, lane) {
        return Ok(false);
    }
    let mut reg = load_in_locked(base, repo, lane, default_agent);
    let Some(entry) = reg.sessions.iter_mut().find(|s| s.key == session) else {
        return Ok(false);
    };
    if entry.title.as_deref() == Some(title.as_str()) {
        return Ok(false);
    }
    entry.title = Some(title);
    entry.title_origin = Some(TitleOrigin::Manual);
    save_in(base, repo, lane, &reg)?;
    Ok(true)
}

pub fn adopt_engine_title(
    repo: &str,
    lane: &str,
    default_agent: &str,
    session: SessionKey,
    title: &str,
) -> std::io::Result<bool> {
    adopt_engine_title_in(
        &crate::config::vp_state_dir(),
        repo,
        lane,
        default_agent,
        session,
        title,
    )
}

/// 裏自動命名専用の更新入口。`mutation_guard()` 内で最新の `entry` を検証し、
/// 無題または `TitleOrigin::Auto` のときだけ保存する（`Manual` や旧 JSON タイトルは絶対に上書きしない）。
/// 保存が発生したときのみ `Ok(true)`（同値・保護・不在・空入力は `Ok(false)`）。
pub fn set_auto_title_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    session: SessionKey,
    title: &str,
) -> std::io::Result<bool> {
    set_auto_title_checked_in(base, repo, lane, default_agent, session, title, || false)
}

pub fn set_auto_title_checked_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    session: SessionKey,
    title: &str,
    is_cancelled: impl FnOnce() -> bool,
) -> std::io::Result<bool> {
    let Some(normalized) = normalize_session_title(Some(title)) else {
        return Ok(false);
    };
    let _guard = mutation_guard();
    if is_cancelled() {
        return Ok(false);
    }
    let mut reg = load_in_locked(base, repo, lane, default_agent);
    let Some(entry) = reg.sessions.iter_mut().find(|s| s.key == session) else {
        return Ok(false);
    };
    if entry.effective_title_origin() == Some(TitleOrigin::Manual) {
        return Ok(false);
    }
    if entry.title.as_deref() == Some(normalized.as_str())
        && entry.title_origin == Some(TitleOrigin::Auto)
    {
        return Ok(false);
    }
    entry.title = Some(normalized);
    entry.title_origin = Some(TitleOrigin::Auto);
    save_in(base, repo, lane, &reg)?;
    Ok(true)
}

/// engine が付けた題を自動タイトルの枠に採用する。`Manual` は上書きしない。
/// 前に届いた題の送り直しは、無題に戻っている時だけ採用する（[`SessionEntry::engine_title`]）。
/// 表示名が変わった時だけ `Ok(true)`。
pub fn set_engine_title_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    session: SessionKey,
    title: &str,
) -> std::io::Result<bool> {
    let Some(normalized) = normalize_session_title(Some(title)) else {
        return Ok(false);
    };
    let _guard = mutation_guard();
    let mut reg = load_in_locked(base, repo, lane, default_agent);
    let Some(entry) = reg.sessions.iter_mut().find(|s| s.key == session) else {
        return Ok(false);
    };
    let origin = entry.effective_title_origin();
    let restated = entry.engine_title.as_deref() == Some(normalized.as_str());
    if origin.is_some() && restated {
        return Ok(false);
    }
    if origin == Some(TitleOrigin::Manual) {
        // 採用しなくても、届いたことは残す（後で自動名に替わった時、送り直しを新しい題と取り違えない）。
        entry.engine_title = Some(normalized);
        save_in(base, repo, lane, &reg)?;
        return Ok(false);
    }
    let changed = entry.title.as_deref() != Some(normalized.as_str());
    entry.title = Some(normalized.clone());
    entry.title_origin = Some(TitleOrigin::Auto);
    entry.engine_title = Some(normalized);
    save_in(base, repo, lane, &reg)?;
    Ok(changed)
}

/// 明示の `vp lane rename --auto --force` 専用。人が自分で頼んだ時だけ `Manual` も `Auto` で上書きする
/// （以後は話題追従の対象に戻る）。同値・不在・空入力は `Ok(false)`。
pub fn set_auto_title_forced_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    session: SessionKey,
    title: &str,
) -> std::io::Result<bool> {
    set_auto_title_forced_checked_in(base, repo, lane, default_agent, session, title, || false)
}

pub fn set_auto_title_forced_checked_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    session: SessionKey,
    title: &str,
    is_cancelled: impl FnOnce() -> bool,
) -> std::io::Result<bool> {
    let Some(normalized) = normalize_session_title(Some(title)) else {
        return Ok(false);
    };
    let _guard = mutation_guard();
    if is_cancelled() {
        return Ok(false);
    }
    let mut reg = load_in_locked(base, repo, lane, default_agent);
    let Some(entry) = reg.sessions.iter_mut().find(|s| s.key == session) else {
        return Ok(false);
    };
    if entry.title.as_deref() == Some(normalized.as_str())
        && entry.title_origin == Some(TitleOrigin::Auto)
    {
        return Ok(false);
    }
    entry.title = Some(normalized);
    entry.title_origin = Some(TitleOrigin::Auto);
    save_in(base, repo, lane, &reg)?;
    Ok(true)
}

pub fn set_auto_title(
    repo: &str,
    lane: &str,
    default_agent: &str,
    session: SessionKey,
    title: &str,
) -> std::io::Result<bool> {
    set_auto_title_in(
        &crate::config::vp_state_dir(),
        repo,
        lane,
        default_agent,
        session,
        title,
    )
}

pub fn clear_in(base: &Path, repo: &str, lane: &str) -> std::io::Result<()> {
    let _guard = mutation_guard();
    match std::fs::remove_file(registry_file_in(base, repo, lane)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

// file 不在の既定は reader によって異なるため、Reset は削除せず 1 回の save で確定させる。
pub fn reset_to_single_in(
    base: &Path,
    repo: &str,
    lane: &str,
    default_agent: &str,
    mode: SessionMode,
    seed: SessionSeed,
) -> std::io::Result<()> {
    let _guard = mutation_guard();
    let (mut used_ids, mut used_shorts) = collect_existing_ids_and_short_codes(base);
    let mut reg = SessionRegistry::single(default_agent);
    // `single()` は mode=Tui 固定なので、呼び手の意図（Reset 直前の mode）を必ず上書きする。
    if let Some(root) = reg.sessions.first_mut() {
        root.id = mint_unique_session_id_with(&mut used_ids, &mut used_shorts, SessionId::generate);
        root.mode = mode;
        root.settings = seed.settings;
        root.permission_mode = seed.permission_mode;
        root.start_model = seed.start_model;
    }
    save_in(base, repo, lane, &reg)
}

pub fn reset_to_single(
    repo: &str,
    lane: &str,
    default_agent: &str,
    mode: SessionMode,
    seed: SessionSeed,
) -> std::io::Result<()> {
    reset_to_single_in(
        &crate::config::vp_state_dir(),
        repo,
        lane,
        default_agent,
        mode,
        seed,
    )
}

pub fn load(repo: &str, lane: &str, default_agent: &str) -> SessionRegistry {
    load_in(&crate::config::vp_state_dir(), repo, lane, default_agent)
}

pub fn create(
    repo: &str,
    lane: &str,
    default_agent: &str,
    agent: &str,
    mode: SessionMode,
    focus: bool,
) -> std::io::Result<SessionKey> {
    create_in(
        &crate::config::vp_state_dir(),
        repo,
        lane,
        default_agent,
        agent,
        mode,
        focus,
    )
}

/// 初期設定を持った session を作る。作ってから設定を書くと、その間に engine が起き得る。
pub fn create_seeded(
    repo: &str,
    lane: &str,
    default_agent: &str,
    agent: &str,
    mode: SessionMode,
    focus: bool,
    seed: SessionSeed,
) -> std::io::Result<SessionKey> {
    create_with_conversation_in(
        &crate::config::vp_state_dir(),
        repo,
        lane,
        default_agent,
        agent,
        mode,
        focus,
        None,
        seed,
    )
}

pub fn create_root(
    repo: &str,
    lane: &str,
    default_agent: &str,
    agent: &str,
    mode: SessionMode,
) -> std::io::Result<SessionKey> {
    create_root_seeded(
        repo,
        lane,
        default_agent,
        agent,
        mode,
        SessionSeed::default(),
    )
}

pub fn create_root_seeded(
    repo: &str,
    lane: &str,
    default_agent: &str,
    agent: &str,
    mode: SessionMode,
    seed: SessionSeed,
) -> std::io::Result<SessionKey> {
    create_root_in(
        &crate::config::vp_state_dir(),
        repo,
        lane,
        default_agent,
        agent,
        mode,
        seed,
    )
}

pub fn root_snapshot(repo: &str, lane: &str) -> Option<RootSessionSnapshot> {
    root_snapshot_in(&crate::config::vp_state_dir(), repo, lane)
}

pub fn root_mode(repo: &str, lane: &str) -> SessionMode {
    root_mode_in(&crate::config::vp_state_dir(), repo, lane)
}

pub fn set_root_mode(
    repo: &str,
    lane: &str,
    default_agent: &str,
    mode: SessionMode,
) -> std::io::Result<bool> {
    set_root_mode_in(
        &crate::config::vp_state_dir(),
        repo,
        lane,
        default_agent,
        mode,
    )
}

pub fn set_session_mode(
    repo: &str,
    lane: &str,
    default_agent: &str,
    session: SessionKey,
    mode: SessionMode,
) -> std::io::Result<bool> {
    set_session_mode_in(
        &crate::config::vp_state_dir(),
        repo,
        lane,
        default_agent,
        session,
        mode,
    )
}

pub fn focus(repo: &str, lane: &str, default_agent: &str, key: SessionKey) -> std::io::Result<()> {
    focus_in(
        &crate::config::vp_state_dir(),
        repo,
        lane,
        default_agent,
        key,
    )
}

pub fn set_root(
    repo: &str,
    lane: &str,
    default_agent: &str,
    key: SessionKey,
) -> std::io::Result<()> {
    set_root_in(
        &crate::config::vp_state_dir(),
        repo,
        lane,
        default_agent,
        key,
    )
}

pub fn remove(
    repo: &str,
    lane: &str,
    default_agent: &str,
    key: SessionKey,
) -> std::io::Result<SessionKey> {
    remove_in(
        &crate::config::vp_state_dir(),
        repo,
        lane,
        default_agent,
        key,
    )
}

pub fn focused(repo: &str, lane: &str) -> SessionKey {
    focused_in(&crate::config::vp_state_dir(), repo, lane)
}

pub fn root(repo: &str, lane: &str) -> SessionKey {
    root_in(&crate::config::vp_state_dir(), repo, lane)
}

pub fn clear(repo: &str, lane: &str) -> std::io::Result<()> {
    clear_in(&crate::config::vp_state_dir(), repo, lane)
}

pub fn set_conversation(
    repo: &str,
    lane: &str,
    default_agent: &str,
    key: SessionKey,
    conversation: Option<&str>,
) -> std::io::Result<bool> {
    set_conversation_in(
        &crate::config::vp_state_dir(),
        repo,
        lane,
        default_agent,
        key,
        conversation,
    )
}

pub fn record_conversation(
    repo: &str,
    lane: &str,
    default_agent: &str,
    report: ConversationReport<'_>,
) -> std::io::Result<ConversationRecordOutcome> {
    record_conversation_in(
        &crate::config::vp_state_dir(),
        repo,
        lane,
        default_agent,
        report,
        super::cc_session::transcript_has_conversation,
    )
}

#[must_use]
pub fn known_repos_from_config(config: &crate::config::Config) -> Vec<String> {
    let mut repos: Vec<String> = config.repos.iter().map(|r| r.name.clone()).collect();
    let world = crate::resolve::WORLD_REPO_NAME.to_string();
    if !repos.contains(&world) {
        repos.push(world);
    }
    repos
}

fn split_registry_stem<'a>(
    stem: &'a str,
    known_sanitized: &[(String, String)],
) -> Option<(String, &'a str)> {
    for (sanitized, original) in known_sanitized {
        let prefix = format!("{sanitized}__");
        if let Some(lane_part) = stem.strip_prefix(&prefix)
            && !lane_part.is_empty()
        {
            return Some((original.clone(), lane_part));
        }
    }
    let (repo_part, lane_part) = stem.split_once("__")?;
    if repo_part.is_empty() || lane_part.is_empty() {
        return None;
    }
    Some((repo_part.to_string(), lane_part))
}

pub fn resolve_handle_in(
    base: &Path,
    known_repos: &[String],
    handle: &SessionHandle,
) -> Result<ResolvedSession, ResolveSessionError> {
    let dir = base.join("conversation_sessions");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(_) => return Err(ResolveSessionError::NotFound(handle.to_string())),
    };

    let mut known_sanitized: Vec<(String, String)> = Vec::new();
    let mut sorted_known: Vec<String> = known_repos.to_vec();
    sorted_known.sort();
    sorted_known.dedup();
    for repo in sorted_known {
        if repo.is_empty() {
            continue;
        }
        let san = sanitize(&repo);
        if !known_sanitized.iter().any(|(s, _)| s == &san) {
            known_sanitized.push((san, repo));
        }
    }
    // `__` を含む repo 名が短い repo 名に前方一致で吸われないよう、長い sanitized 名を先に照合する。
    known_sanitized.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.1.cmp(&b.1)));

    let mut matches: Vec<ResolvedSession> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some((repo, file_lane)) = split_registry_stem(stem, &known_sanitized) else {
            continue;
        };
        if vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&file_lane)
            && exists_in(base, &repo, crate::repo::lane::ROOT_LANE_NAME)
        {
            // 新名 `__lead.json` と旧名が併存しているときは現役の新名だけを正本として扱う。
            continue;
        }
        let (lane_addr, canonical_label) = if file_lane == crate::repo::lane::ROOT_LANE_NAME
            || vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&file_lane)
        {
            (
                crate::repo::lane::LaneAddress::root(&repo),
                file_lane.to_string(),
            )
        } else {
            (
                crate::repo::lane::LaneAddress::sub(&repo, file_lane),
                file_lane.to_string(),
            )
        };

        let reg = load_in(base, &repo, file_lane, "");
        for session in &reg.sessions {
            if handle.matches_entry(session) {
                matches.push(ResolvedSession {
                    id: session.id.clone(),
                    lane: lane_addr.clone(),
                    lane_label: canonical_label.clone(),
                    session_key: session.key,
                    agent: session.agent.clone(),
                    mode: session.mode,
                    is_root: session.key == reg.root,
                });
            }
        }
    }

    matches.sort_by(|a, b| {
        a.lane
            .canonical()
            .cmp(&b.lane.canonical())
            .then_with(|| a.session_key.cmp(&b.session_key))
            .then_with(|| a.id.as_str().cmp(b.id.as_str()))
    });

    match matches.len() {
        0 => Err(ResolveSessionError::NotFound(handle.to_string())),
        1 => Ok(matches.into_iter().next().expect("len == 1")),
        _ => {
            let candidates = matches
                .into_iter()
                .map(|m| format!("{}#{} ({})", m.lane.canonical(), m.session_key, m.id))
                .collect();
            Err(ResolveSessionError::Ambiguous(candidates))
        }
    }
}

pub fn resolve_handle_with_config(
    handle: &SessionHandle,
    config: &crate::config::Config,
) -> Result<ResolvedSession, ResolveSessionError> {
    let known = known_repos_from_config(config);
    resolve_handle_in(&crate::config::vp_state_dir(), &known, handle)
}

pub fn resolve_handle(handle: &SessionHandle) -> Result<ResolvedSession, ResolveSessionError> {
    let config = crate::config::Config::load().unwrap_or_default();
    resolve_handle_with_config(handle, &config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_session_title_trims_flattens_and_clamps() {
        assert_eq!(normalize_session_title(None), None);
        assert_eq!(normalize_session_title(Some("")), None);
        assert_eq!(normalize_session_title(Some("  \n\t ")), None);
        assert_eq!(
            normalize_session_title(Some("  設計  レビュー \n 2 本目\u{7}")),
            Some("設計 レビュー 2 本目".to_string())
        );
        let long = "あ".repeat(SESSION_TITLE_MAX_CHARS + 20);
        let clamped = normalize_session_title(Some(&long)).unwrap();
        assert_eq!(clamped.chars().count(), SESSION_TITLE_MAX_CHARS);
        // 上限の境目が空白でも末尾に残さない
        let edge = format!("{} b", "a".repeat(SESSION_TITLE_MAX_CHARS - 1));
        assert_eq!(
            normalize_session_title(Some(&edge)),
            Some("a".repeat(SESSION_TITLE_MAX_CHARS - 1))
        );
    }

    #[test]
    fn set_title_targets_focused_session_when_key_omitted() {
        let tmp = tempfile::tempdir().expect("tempdir");
        create_in(
            tmp.path(),
            "vp",
            "t",
            "claude",
            "codex",
            SessionMode::Tui,
            true,
        )
        .unwrap();
        // key 2 が focused。root（key 1）は変わらない。
        let (key, title) =
            set_title_in(tmp.path(), "vp", "t", "claude", None, Some(" 調査 ")).unwrap();
        assert_eq!((key, title.as_deref()), (2, Some("調査")));
        let reg = load_in(tmp.path(), "vp", "t", "claude");
        assert_eq!(reg.sessions[0].title, None);
        assert_eq!(reg.sessions[1].title.as_deref(), Some("調査"));
    }

    #[test]
    fn set_title_explicit_key_and_clear() {
        let tmp = tempfile::tempdir().expect("tempdir");
        create_in(
            tmp.path(),
            "vp",
            "t",
            "claude",
            "codex",
            SessionMode::Tui,
            true,
        )
        .unwrap();
        set_title_in(tmp.path(), "vp", "t", "claude", Some(1), Some("lead 名")).unwrap();
        assert_eq!(
            load_in(tmp.path(), "vp", "t", "claude").sessions[0]
                .title
                .as_deref(),
            Some("lead 名")
        );
        let (key, title) =
            set_title_in(tmp.path(), "vp", "t", "claude", Some(1), Some("   ")).unwrap();
        assert_eq!((key, title), (1, None));
        assert_eq!(
            load_in(tmp.path(), "vp", "t", "claude").sessions[0].title,
            None
        );
    }

    #[test]
    fn set_title_unknown_session_is_not_found() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let err = set_title_in(tmp.path(), "vp", "t", "claude", Some(9), Some("x")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn title_is_optional_in_registry_json() {
        // title の無い旧 file はそのまま読め、None は書き出さない。
        let reg = SessionRegistry::single("claude");
        let wire = serde_json::to_value(&reg).unwrap();
        assert!(wire["sessions"][0].get("title").is_none());
        let mut with = wire.clone();
        with["sessions"][0]["title"] = serde_json::json!("名前");
        let back: SessionRegistry = serde_json::from_value(with).unwrap();
        assert_eq!(back.sessions[0].title.as_deref(), Some("名前"));
    }

    fn claude_model(entry: &SessionEntry) -> Option<&str> {
        entry
            .settings
            .as_ref()
            .and_then(EngineSettings::claude)
            .and_then(|c| c.model.as_deref())
    }

    #[test]
    fn response_timestamp_survives_registry_roundtrip() {
        let mut wire = serde_json::to_value(SessionRegistry::single("codex")).unwrap();
        wire["sessions"][0]["conversation"] = serde_json::json!("thread-1");
        wire["sessions"][0]["last_response"] =
            serde_json::json!({"conversation":"thread-1", "at": 123456});
        let reg: SessionRegistry = serde_json::from_value(wire).unwrap();
        let restored = serde_json::to_value(reg).unwrap();
        assert_eq!(restored["sessions"][0]["last_response"]["at"], 123456);
    }

    #[test]
    fn legacy_model_and_codex_selection_migrate_into_settings() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let file = registry_file_in(tmp.path(), "vp", "legacy");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            serde_json::json!({
                "focused": 1, "root": 1, "next": 5,
                "sessions": [
                    {"key": 1, "agent": "claude", "model": "claude-sonnet-5"},
                    {"key": 2, "agent": "codex", "codex_selection": {"model": "gpt-5", "effort": "high"}},
                    {"key": 3, "agent": "vpcode", "model": "openai/gpt-oss-20b"},
                    {"key": 4, "agent": "grok", "model": "ignored"}
                ]
            })
            .to_string(),
        )
        .unwrap();
        let reg = load_in(tmp.path(), "vp", "legacy", "claude");
        assert_eq!(claude_model(&reg.sessions[0]), Some("claude-sonnet-5"));
        assert_eq!(
            reg.sessions[1]
                .settings
                .as_ref()
                .and_then(EngineSettings::codex),
            Some(&crate::conversation::codex_settings::CodexSelection {
                model: "gpt-5".into(),
                effort: "high".into()
            })
        );
        assert_eq!(
            reg.sessions[2]
                .settings
                .as_ref()
                .and_then(EngineSettings::vpcode)
                .map(|v| v.model.as_str()),
            Some("openai/gpt-oss-20b")
        );
        assert_eq!(
            reg.sessions[3].settings, None,
            "grok は VP から model 指定を受けない → 旧値は捨てる"
        );
        save_in(tmp.path(), "vp", "legacy", &reg).unwrap();
        let raw = std::fs::read_to_string(&file).unwrap();
        assert!(
            !raw.contains("codex_selection"),
            "旧 key が残っている: {raw}"
        );
        assert!(
            raw.contains("\"settings\""),
            "新 key で書かれていない: {raw}"
        );
    }

    #[test]
    fn create_with_conversation_saves_both_at_once_and_rejects_a_bad_id() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let create = |id: &str| {
            create_with_conversation_in(
                tmp.path(),
                "vp",
                "lead",
                "claude",
                "agy",
                SessionMode::Gui,
                true,
                Some(id),
                SessionSeed {
                    settings: None,
                    permission_mode: Some("plan".into()),
                    start_model: None,
                },
            )
        };
        let key = create("fork-1").expect("作れる");
        let reg = load_in(tmp.path(), "vp", "lead", "claude");
        let entry = reg.sessions.iter().find(|s| s.key == key).unwrap();
        assert_eq!(entry.conversation.as_deref(), Some("fork-1"));
        assert_eq!((reg.focused, entry.agent.as_str()), (key, "agy"));
        assert_eq!(entry.permission_mode.as_deref(), Some("plan"));
        assert!(create("../x").is_err());
        assert_eq!(
            load_in(tmp.path(), "vp", "lead", "claude").sessions.len(),
            reg.sessions.len(),
            "形の違う id では session を作らない"
        );
    }

    #[test]
    fn set_settings_rejects_engine_mismatch() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let key = create_in(
            tmp.path(),
            "vp",
            "root",
            "claude",
            "codex",
            SessionMode::Gui,
            true,
        )
        .expect("create codex");
        let err = set_settings_in(
            tmp.path(),
            "vp",
            "root",
            "claude",
            key,
            Some(EngineSettings::Claude(Default::default())),
        )
        .expect_err("codex session に claude settings は書けない");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(
            !set_model_in(tmp.path(), "vp", "root", "claude", key, Some("gpt-5")).unwrap(),
            "codex は model 単独の指定を受けない → Ok(false)"
        );
    }

    #[test]
    fn update_settings_reads_current_and_keeps_other_axes() {
        use crate::conversation::agy_settings::AgySettings;
        let tmp = tempfile::tempdir().expect("tempdir");
        let key = create_in(
            tmp.path(),
            "vp",
            "root",
            "claude",
            "agy",
            SessionMode::Gui,
            true,
        )
        .expect("create agy");
        let set_axis = |id: &'static str, value: &'static str| {
            update_settings_in(tmp.path(), "vp", "root", "claude", key, |cur| {
                let intent = cur
                    .and_then(EngineSettings::agy)
                    .cloned()
                    .unwrap_or_default();
                intent.with_value(id, value).map(EngineSettings::Agy)
            })
        };
        assert!(set_axis("mode", "plan").unwrap());
        assert!(set_axis("thought_level", "low").unwrap());
        let reg = load_in(tmp.path(), "vp", "root", "claude");
        assert_eq!(
            reg.sessions
                .iter()
                .find(|s| s.key == key)
                .and_then(|s| s.settings.clone()),
            Some(EngineSettings::Agy(AgySettings {
                thought_level: Some("low".into()),
                mode: Some("plan".into()),
                ..Default::default()
            })),
            "先に書いた mode が後の thought_level で消えない"
        );
        assert!(!set_axis("mode", "plan").unwrap(), "同値は書かない");
        let err = update_settings_in(tmp.path(), "vp", "root", "claude", key, |_| {
            Some(EngineSettings::Claude(Default::default()))
        })
        .expect_err("agy session に claude settings は書けない");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn codex_console_rejects_wrong_session_engine_and_id_without_changing_registry() {
        let dir = tempfile::tempdir().unwrap();
        let key = create_in(
            dir.path(),
            "vp",
            "lead",
            "claude",
            "codex",
            SessionMode::Tui,
            false,
        )
        .unwrap();
        let thread = "01a09005-f22f-7dd3-9e7b-0ad53926478b";
        assert!(
            record_codex_conversation_in(dir.path(), "vp", "lead", "claude", key, thread).unwrap()
        );
        assert!(
            !record_codex_conversation_in(dir.path(), "vp", "lead", "claude", key, thread).unwrap()
        );
        let original = load_in(dir.path(), "vp", "lead", "claude");
        for (target, id) in [
            (0, thread),
            (99, thread),
            (1, thread),
            (key, ""),
            (key, "not-a-uuid"),
            (key, "a'; echo unsafe"),
            (key, "{01a09005-f22f-7dd3-9e7b-0ad53926478b}"),
        ] {
            assert!(
                record_codex_conversation_in(dir.path(), "vp", "lead", "claude", target, id)
                    .is_err(),
                "must reject {target}: {id}"
            );
            assert_eq!(load_in(dir.path(), "vp", "lead", "claude"), original);
        }
    }

    #[test]
    fn load_without_file_resolves_to_single_default() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let reg = load_in(tmp.path(), "vp", "root", "claude");
        assert_eq!(reg.sessions.len(), 1);
        assert!(reg.sessions[0].id.is_valid());
        let expected_id = reg.sessions[0].id.clone();
        assert_eq!(
            reg,
            SessionRegistry {
                focused: 1,
                root: 1,
                next: 2,
                sessions: vec![SessionEntry {
                    id: expected_id,
                    key: 1,
                    agent: "claude".to_string(),
                    mode: SessionMode::Tui,
                    conversation: None,
                    settings: None,
                    permission_mode: None,
                    start_model: None,
                    last_response: None,
                    title: None,
                    title_origin: None,
                    engine_title: None,
                }],
            }
        );
        assert_eq!(focused_in(tmp.path(), "vp", "root"), 1);
        assert_eq!(root_in(tmp.path(), "vp", "root"), 1);
    }

    #[test]
    fn registry_without_root_field_reads_as_root_1() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("conversation_sessions");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("vp__root.json"),
            r#"{"focused":2,"next":3,"sessions":[{"key":1,"agent":"claude"},{"key":2,"agent":"codex"}]}"#,
        )
        .unwrap();
        let reg = load_in(tmp.path(), "vp", "root", "claude");
        assert_eq!(reg.root, 1, "root 無し file は root=1（従来の #1 化身）");
        assert_eq!(reg.focused, 2, "focused は file の値を維持");
        assert_eq!(root_in(tmp.path(), "vp", "root"), 1);
    }

    #[test]
    fn create_assigns_monotonic_keys_and_persists() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let k2 = create_in(
            tmp.path(),
            "vp",
            "root",
            "claude",
            "codex",
            SessionMode::Gui,
            true,
        )
        .expect("create");
        assert_eq!(k2, 2);
        let reg = load_in(tmp.path(), "vp", "root", "claude");
        assert_eq!(reg.focused, 2, "focus=true は新 session に focus が移る");
        assert_eq!(reg.sessions.len(), 2);
        assert_eq!(reg.sessions[0].agent, "claude", "session #1 は lane agent");
        assert_eq!(reg.sessions[1].agent, "codex");

        let k3 = create_in(
            tmp.path(),
            "vp",
            "root",
            "claude",
            "claude",
            SessionMode::Gui,
            false,
        )
        .expect("create");
        assert_eq!(k3, 3);
        let reg = load_in(tmp.path(), "vp", "root", "claude");
        assert_eq!(reg.focused, 2, "focus=false は focused を動かさない");
        assert_eq!(reg.next, 4);
    }

    #[test]
    fn focus_rejects_unknown_key() {
        let tmp = tempfile::tempdir().expect("tempdir");
        create_in(
            tmp.path(),
            "vp",
            "root",
            "claude",
            "codex",
            SessionMode::Gui,
            false,
        )
        .expect("create");
        focus_in(tmp.path(), "vp", "root", "claude", 2).expect("実在 key への focus");
        assert_eq!(focused_in(tmp.path(), "vp", "root"), 2);
        assert!(
            focus_in(tmp.path(), "vp", "root", "claude", 99).is_err(),
            "不在 key への focus は Err"
        );
    }

    #[test]
    fn corrupt_or_invalid_file_falls_back_to_default() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("conversation_sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("vp__root.json");

        std::fs::write(&file, "not json").unwrap();
        let reg = load_in(tmp.path(), "vp", "root", "claude");
        assert_eq!(reg.sessions.len(), 1);
        assert_eq!(reg.focused, 1);

        std::fs::write(
            &file,
            r#"{"focused":9,"next":3,"sessions":[{"key":1,"agent":"claude"}]}"#,
        )
        .unwrap();
        let reg = load_in(tmp.path(), "vp", "root", "claude");
        assert_eq!(reg.focused, 1, "focused 不在の file は既定形に解決");
        assert_eq!(focused_in(tmp.path(), "vp", "root"), 1);

        std::fs::write(
            &file,
            r#"{"focused":1,"next":3,"sessions":[{"key":1,"agent":"claude"},{"key":1,"agent":"codex"}]}"#,
        )
        .unwrap();
        let reg = load_in(tmp.path(), "vp", "root", "claude");
        assert_eq!(reg.sessions.len(), 1, "key 重複の file は既定形に解決");

        std::fs::write(
            &file,
            r#"{"focused":1,"root":9,"next":3,"sessions":[{"key":1,"agent":"claude"},{"key":2,"agent":"codex"}]}"#,
        )
        .unwrap();
        let reg = load_in(tmp.path(), "vp", "root", "claude");
        assert_eq!(reg.root, 1, "root 不在の file は既定形に解決");
        assert_eq!(root_in(tmp.path(), "vp", "root"), 1);
    }

    #[test]
    fn remove_validates_and_moves_focus_deterministically() {
        let tmp = tempfile::tempdir().expect("tempdir");
        create_in(
            tmp.path(),
            "vp",
            "root",
            "claude",
            "codex",
            SessionMode::Gui,
            true,
        )
        .expect("create #2");
        create_in(
            tmp.path(),
            "vp",
            "root",
            "claude",
            "cursor",
            SessionMode::Gui,
            false,
        )
        .expect("create #3");

        assert!(remove_in(tmp.path(), "vp", "root", "claude", 9).is_err());

        assert!(
            remove_in(tmp.path(), "vp", "root", "claude", 1).is_err(),
            "root session の remove は Err"
        );

        let focused = remove_in(tmp.path(), "vp", "root", "claude", 2).expect("remove #2");
        assert_eq!(focused, 1, "focused の remove は残り先頭へ fallback");
        let reg = load_in(tmp.path(), "vp", "root", "claude");
        assert_eq!(
            reg.sessions.iter().map(|s| s.key).collect::<Vec<_>>(),
            vec![1, 3]
        );
        assert_eq!(reg.next, 4, "採番は据え置き（key 再利用なし）");

        let focused = remove_in(tmp.path(), "vp", "root", "claude", 3).expect("remove #3");
        assert_eq!(focused, 1);

        assert!(
            remove_in(tmp.path(), "vp", "root", "claude", 1).is_err(),
            "最後の session の remove は Err"
        );
    }

    #[test]
    fn create_root_moves_root_and_focus_atomically() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let k2 = create_root_in(
            tmp.path(),
            "vp",
            "root",
            "claude",
            "claude",
            SessionMode::Tui,
            SessionSeed::default(),
        )
        .expect("create_root #2");
        assert_eq!(k2, 2);
        let reg = load_in(tmp.path(), "vp", "root", "claude");
        assert_eq!(reg.root, 2, "root は新 session へ");
        assert_eq!(reg.focused, 2, "focused も新 session へ（追加して focus）");
        assert_eq!(reg.sessions.len(), 2, "旧 root(#1) は一覧に残る（非破壊）");
        assert_eq!(root_in(tmp.path(), "vp", "root"), 2);

        let focused = remove_in(tmp.path(), "vp", "root", "claude", 1).expect("remove #1");
        assert_eq!(focused, 2);
        assert!(remove_in(tmp.path(), "vp", "root", "claude", 2).is_err());
    }

    #[test]
    fn set_root_switches_to_existing_session() {
        let tmp = tempfile::tempdir().expect("tempdir");
        create_root_in(
            tmp.path(),
            "vp",
            "root",
            "claude",
            "codex",
            SessionMode::Tui,
            SessionSeed::default(),
        )
        .expect("create_root #2");
        set_root_in(tmp.path(), "vp", "root", "claude", 1).expect("set_root #1");
        let reg = load_in(tmp.path(), "vp", "root", "claude");
        assert_eq!(reg.root, 1, "root は既存 #1 へ");
        assert_eq!(reg.focused, 1, "focused も追従（create_root と同じ意味論）");
        assert_eq!(reg.sessions.len(), 2, "非破壊 — 両 session が一覧に残る");
        remove_in(tmp.path(), "vp", "root", "claude", 2).expect("remove #2");
        assert!(set_root_in(tmp.path(), "vp", "root", "claude", 99).is_err());
    }

    #[test]
    fn clear_resets_to_default_and_is_idempotent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        create_in(
            tmp.path(),
            "vp",
            "root",
            "claude",
            "codex",
            SessionMode::Gui,
            true,
        )
        .expect("create");
        clear_in(tmp.path(), "vp", "root").expect("clear");
        let reg = load_in(tmp.path(), "vp", "root", "claude");
        assert_eq!(reg.sessions.len(), 1);
        assert_eq!(reg.next, 2, "fresh 後は採番もやり直し");
        clear_in(tmp.path(), "vp", "root").expect("二重 clear は Ok");
    }

    #[test]
    fn session_label_is_bare_for_key1_and_hash_suffixed_after() {
        assert_eq!(session_label("root", 1), "root");
        assert_eq!(session_label("root", 2), "root#2");
        assert_eq!(session_label("feat-x", 10), "feat-x#10");
        assert_eq!(sanitize("root#2"), "root#2", "# は sanitize 安全");
    }

    #[test]
    fn set_conversation_roundtrips_validates_and_rejects_unknown_key() {
        let tmp = tempfile::tempdir().expect("tempdir");
        create_in(
            tmp.path(),
            "vp",
            "root",
            "claude",
            "claude",
            SessionMode::Gui,
            true,
        )
        .expect("create #2");

        assert!(
            set_conversation_in(tmp.path(), "vp", "root", "claude", 2, Some("id-alpha"))
                .expect("set"),
            "初回 set は disk 変化あり"
        );
        let reg = load_in(tmp.path(), "vp", "root", "claude");
        assert_eq!(reg.sessions[1].conversation.as_deref(), Some("id-alpha"));

        assert!(
            !set_conversation_in(tmp.path(), "vp", "root", "claude", 2, Some("id-alpha"))
                .expect("same"),
            "同値 set は no-op（Diff::Update 不要の合図）"
        );
        assert!(
            !set_conversation_in(tmp.path(), "vp", "root", "claude", 2, Some("bad id'; rm"))
                .expect("invalid"),
            "形式外 id は書かずに Ok(false)"
        );
        assert_eq!(
            load_in(tmp.path(), "vp", "root", "claude").sessions[1]
                .conversation
                .as_deref(),
            Some("id-alpha"),
            "形式外 set 後も既存値が守られる"
        );
        assert!(
            set_conversation_in(tmp.path(), "vp", "root", "claude", 99, Some("id-x")).is_err(),
            "不在 key は Err"
        );
    }

    #[test]
    fn set_model_roundtrips_validates_and_rejects_unknown_key() {
        let tmp = tempfile::tempdir().expect("tempdir");
        create_in(
            tmp.path(),
            "vp",
            "root",
            "claude",
            "claude",
            SessionMode::Gui,
            true,
        )
        .expect("create #2");

        assert!(
            set_model_in(
                tmp.path(),
                "vp",
                "root",
                "claude",
                2,
                Some("claude-sonnet-5")
            )
            .expect("set"),
            "初回 set は disk 変化あり"
        );
        let reg = load_in(tmp.path(), "vp", "root", "claude");
        assert_eq!(claude_model(&reg.sessions[1]), Some("claude-sonnet-5"));
        assert_eq!(
            reg.sessions[0].settings, None,
            "他 session は無傷（per-session）"
        );

        assert!(
            !set_model_in(
                tmp.path(),
                "vp",
                "root",
                "claude",
                2,
                Some("claude-sonnet-5")
            )
            .expect("same"),
            "同値 set は no-op"
        );
        assert!(
            !set_model_in(
                tmp.path(),
                "vp",
                "root",
                "claude",
                2,
                Some("opus --dangerous")
            )
            .expect("invalid"),
            "形式外 model は書かずに Ok(false)（--model injection 防壁）"
        );
        assert_eq!(
            claude_model(&load_in(tmp.path(), "vp", "root", "claude").sessions[1]),
            Some("claude-sonnet-5"),
            "形式外 set 後も既存値が守られる"
        );
        assert!(
            set_model_in(tmp.path(), "vp", "root", "claude", 2, None).expect("clear"),
            "None = engine 既定へ戻す（disk 変化あり）"
        );
        assert_eq!(
            load_in(tmp.path(), "vp", "root", "claude").sessions[1].settings,
            None
        );
        assert!(
            set_model_in(
                tmp.path(),
                "vp",
                "root",
                "claude",
                99,
                Some("claude-sonnet-5")
            )
            .is_err(),
            "不在 key は Err"
        );
    }

    #[test]
    fn is_valid_conversation_per_engine_form() {
        assert!(is_valid_conversation(
            "opencode",
            "ses_089ead04bffe5oIJcQTHwwTZo8"
        ));
        assert!(
            !is_valid_conversation("opencode", "089ead04"),
            "ses_ prefix 必須"
        );
        assert!(
            !is_valid_conversation("opencode", "ses_"),
            "rest が空は不可"
        );
        assert!(
            !is_valid_conversation("opencode", "ses_bad'; rm"),
            "quote 破りは reject（single-quote 埋め込み防壁）"
        );
        assert!(is_valid_conversation("grok", "0199a2ff-eeee-7abc"));
        assert!(!is_valid_conversation("grok", "ses_089ead04"));
        assert!(is_valid_conversation(
            "agy",
            "29fa9ed4-cd23-429f-9a63-a5d490b0d9b3"
        ));
        assert!(!is_valid_conversation("agy", "ses_089ead04"));
        assert!(!is_valid_conversation("agy", "bad'; rm"));
        assert!(!is_valid_conversation("shell", "ses_089ead04"));
    }

    #[test]
    fn clear_conversation_resets_entry_to_none() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(
            set_conversation_in(tmp.path(), "vp", "root", "claude", 1, Some("cc-old"))
                .expect("set")
        );
        assert_eq!(
            load_in(tmp.path(), "vp", "root", "claude").sessions[0]
                .conversation
                .as_deref(),
            Some("cc-old")
        );

        assert!(set_conversation_in(tmp.path(), "vp", "root", "claude", 1, None).expect("clear"));
        assert_eq!(
            load_in(tmp.path(), "vp", "root", "claude").sessions[0].conversation,
            None,
            "clear 後は conversation が None（backfill 蘇生源は存在しない）"
        );
    }

    #[test]
    fn record_root_policies_follow_doc40_table() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let rec = |sid: &str, trigger: ReportTrigger, transcript: bool| {
            record_conversation_in(
                tmp.path(),
                "vp",
                "root",
                "claude",
                ConversationReport {
                    target: ReportTarget::Unspecified,
                    conversation: sid,
                    trigger,
                },
                |_| transcript,
            )
            .expect("record_conversation")
        };
        let conv = || {
            let reg = load_in(tmp.path(), "vp", "root", "claude");
            let root = reg.root;
            reg.sessions
                .iter()
                .find(|s| s.key == root)
                .and_then(|s| s.conversation.clone())
        };

        assert_eq!(
            rec("id-a", ReportTrigger::Issued, false),
            ConversationRecordOutcome::Recorded
        );
        assert_eq!(conv().as_deref(), Some("id-a"));

        assert_eq!(
            rec("id-a", ReportTrigger::Issued, true),
            ConversationRecordOutcome::Unchanged
        );

        assert_eq!(
            rec("id-phantom", ReportTrigger::Issued, true),
            ConversationRecordOutcome::KeptExisting
        );
        assert_eq!(conv().as_deref(), Some("id-a"), "健在な旧会話が守られる");

        assert_eq!(
            rec("id-b", ReportTrigger::Spoken, true),
            ConversationRecordOutcome::Recorded
        );
        assert_eq!(conv().as_deref(), Some("id-b"));

        assert_eq!(
            rec("id-c", ReportTrigger::Issued, false),
            ConversationRecordOutcome::Recorded
        );
        assert_eq!(conv().as_deref(), Some("id-c"));

        assert_eq!(
            rec("bad id'; rm", ReportTrigger::Spoken, false),
            ConversationRecordOutcome::RejectedInvalid
        );
        assert_eq!(conv().as_deref(), Some("id-c"));

        create_root_in(
            tmp.path(),
            "vp",
            "root",
            "claude",
            "codex",
            SessionMode::Tui,
            SessionSeed::default(),
        )
        .expect("root=codex");
        assert_eq!(
            rec("id-d", ReportTrigger::Spoken, false),
            ConversationRecordOutcome::IgnoredNonClaude
        );
    }

    #[test]
    fn non_root_report_does_not_clobber_root_conversation() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        set_conversation_in(base, "vp", "root", "claude", 1, Some("root-conv")).expect("root conv");
        let k2 = create_in(
            base,
            "vp",
            "root",
            "claude",
            "claude",
            SessionMode::Tui,
            false,
        )
        .expect("create #2");
        assert_eq!(k2, 2);

        let outcome = record_conversation_in(
            base,
            "vp",
            "root",
            "claude",
            ConversationReport {
                target: ReportTarget::Session(2),
                conversation: "roommate-conv",
                trigger: ReportTrigger::Spoken,
            },
            |_| true,
        )
        .expect("record");
        assert_eq!(outcome, ConversationRecordOutcome::Recorded);

        let reg = load_in(base, "vp", "root", "claude");
        assert_eq!(reg.root, 1, "root は動かない（報告は root を移さない）");
        assert_eq!(
            reg.sessions[0].conversation.as_deref(),
            Some("root-conv"),
            "root の会話 id は同居人の報告で上書きされない（本 PR の核心）"
        );
        assert_eq!(
            reg.sessions[1].conversation.as_deref(),
            Some("roommate-conv"),
            "報告した本人の session に着地する"
        );
    }

    #[test]
    fn report_for_unknown_session_is_not_folded_into_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        set_conversation_in(base, "vp", "root", "claude", 1, Some("root-conv")).expect("root conv");

        let outcome = record_conversation_in(
            base,
            "vp",
            "root",
            "claude",
            ConversationReport {
                target: ReportTarget::Session(9),
                conversation: "ghost-conv",
                trigger: ReportTrigger::Spoken,
            },
            |_| false,
        )
        .expect("record");
        assert_eq!(outcome, ConversationRecordOutcome::UnknownSession);

        let reg = load_in(base, "vp", "root", "claude");
        assert_eq!(reg.sessions.len(), 1, "session は増えない");
        assert_eq!(
            reg.sessions[0].conversation.as_deref(),
            Some("root-conv"),
            "実在しない session の報告は root に化けない"
        );
    }

    #[test]
    fn unspecified_report_still_records_into_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let k2 = create_root_in(
            base,
            "vp",
            "root",
            "claude",
            "claude",
            SessionMode::Tui,
            SessionSeed::default(),
        )
        .expect("create_root #2");
        assert_eq!(k2, 2);

        let outcome = record_conversation_in(
            base,
            "vp",
            "root",
            "claude",
            ConversationReport {
                target: ReportTarget::Unspecified,
                conversation: "legacy-conv",
                trigger: ReportTrigger::Spoken,
            },
            |_| false,
        )
        .expect("record");
        assert_eq!(outcome, ConversationRecordOutcome::Recorded);

        let reg = load_in(base, "vp", "root", "claude");
        assert_eq!(reg.sessions[0].conversation, None, "旧 root(#1) は無傷");
        assert_eq!(
            reg.sessions[1].conversation.as_deref(),
            Some("legacy-conv"),
            "名乗らない報告は現 root（#2）へ = session 粒度化前と同じ着地"
        );
    }

    #[test]
    fn explicit_root_report_matches_unspecified() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let root = load_in(base, "vp", "root", "claude").root;
        let outcome = record_conversation_in(
            base,
            "vp",
            "root",
            "claude",
            ConversationReport {
                target: ReportTarget::Session(root),
                conversation: "explicit-root",
                trigger: ReportTrigger::Issued,
            },
            |_| false,
        )
        .expect("record");
        assert_eq!(outcome, ConversationRecordOutcome::Recorded);
        assert_eq!(
            load_in(base, "vp", "root", "claude").sessions[0]
                .conversation
                .as_deref(),
            Some("explicit-root")
        );
    }

    #[test]
    fn f1_f2_guard_applies_per_session() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        create_in(
            base,
            "vp",
            "root",
            "claude",
            "claude",
            SessionMode::Tui,
            false,
        )
        .expect("create #2");
        set_conversation_in(base, "vp", "root", "claude", 2, Some("live-conv")).expect("#2 conv");

        let outcome = record_conversation_in(
            base,
            "vp",
            "root",
            "claude",
            ConversationReport {
                target: ReportTarget::Session(2),
                conversation: "phantom-conv",
                trigger: ReportTrigger::Issued,
            },
            |_| true,
        )
        .expect("record");
        assert_eq!(outcome, ConversationRecordOutcome::KeptExisting);
        assert_eq!(
            load_in(base, "vp", "root", "claude").sessions[1]
                .conversation
                .as_deref(),
            Some("live-conv"),
            "非 root session でも健在な会話が守られる"
        );
    }

    #[test]
    fn parse_session_label_inverts_session_label() {
        assert_eq!(parse_session_label("root"), ("root", 1));
        assert_eq!(parse_session_label("root#2"), ("root", 2));
        assert_eq!(parse_session_label("feat-x#10"), ("feat-x", 10));
        assert_eq!(
            parse_session_label("a#b"),
            ("a#b", 1),
            "非数値 suffix は素の名前"
        );
        assert_eq!(parse_session_label("root#1"), ("root", 1));
        for (label, key) in [("root", 1u32), ("root", 2), ("feat-x", 10)] {
            let l = session_label(label, key);
            assert_eq!(parse_session_label(&l), (label, key), "roundtrip: {l}");
        }
    }

    #[test]
    fn registry_file_sanitizes_repo_and_lane() {
        let p = registry_file_in(Path::new("/base"), "creo.memories", "root");
        assert_eq!(
            p,
            Path::new("/base/conversation_sessions/creo-memories__root.json")
        );
        let p = registry_file_in(Path::new("/base"), "a/b", "../evil");
        assert_eq!(
            p,
            Path::new("/base/conversation_sessions/a-b__---evil.json")
        );
    }

    #[test]
    fn root_mode_follows_the_root_session() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        assert_eq!(root_mode_in(base, "vp", "root"), SessionMode::Tui);

        assert!(
            set_root_mode_in(base, "vp", "root", "claude", SessionMode::Gui).expect("set"),
            "変化したので true"
        );
        assert_eq!(root_mode_in(base, "vp", "root"), SessionMode::Gui);
        assert!(
            !set_root_mode_in(base, "vp", "root", "claude", SessionMode::Gui).expect("set 2"),
            "同値は no-op（false）"
        );

        let k2 = create_in(
            base,
            "vp",
            "root",
            "claude",
            "claude",
            SessionMode::Tui,
            false,
        )
        .expect("create #2");
        set_root_in(base, "vp", "root", "claude", k2).expect("set_root");
        assert_eq!(
            root_mode_in(base, "vp", "root"),
            SessionMode::Tui,
            "mode は lane ではなく root session に付く"
        );
    }

    #[test]
    fn legacy_registry_without_mode_reads_as_tui() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let path = registry_file_in(base, "vp", "root");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"focused":1,"root":1,"next":2,"sessions":[{"key":1,"agent":"claude"}]}"#,
        )
        .unwrap();
        assert_eq!(root_mode_in(base, "vp", "root"), SessionMode::Tui);
        let reg = load_in(base, "vp", "root", "claude");
        assert_eq!(reg.sessions[0].mode, SessionMode::Tui);
    }

    #[test]
    fn default_mode_for_agent_is_gui_for_engines_tui_for_shell() {
        for engine in ["claude", "codex", "grok", "opencode", "agy"] {
            assert_eq!(
                default_mode_for_agent(engine),
                SessionMode::Gui,
                "engine {engine} の既定レンズは Chat（われわれの ChatView）"
            );
        }
        for non_engine in ["shell", "tmux", "cursor", "unknown-agent", ""] {
            assert_eq!(
                default_mode_for_agent(non_engine),
                SessionMode::Tui,
                "{non_engine:?} は chat レンズを持てない = Tui（定義）"
            );
        }
    }

    #[test]
    fn title_origin_legacy_json_is_treated_as_manual_and_protected() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let path = registry_file_in(base, "vp", "legacy-title");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // 旧 JSON: title あり、title_origin なし → 実効 origin は Manual
        std::fs::write(
            &path,
            r#"{"focused":1,"root":1,"next":2,"sessions":[{"key":1,"agent":"claude","title":"人間が付けた名前"}]}"#,
        )
        .unwrap();
        let reg = load_in(base, "vp", "legacy-title", "claude");
        assert_eq!(reg.sessions[0].title.as_deref(), Some("人間が付けた名前"));
        assert_eq!(reg.sessions[0].title_origin, None);
        assert_eq!(
            reg.sessions[0].effective_title_origin(),
            Some(TitleOrigin::Manual)
        );
        // 裏自動命名は絶対に上書きしない
        assert!(
            !set_auto_title_in(base, "vp", "legacy-title", "claude", 1, "自動タイトル").unwrap()
        );
        let after = load_in(base, "vp", "legacy-title", "claude");
        assert_eq!(after.sessions[0].title.as_deref(), Some("人間が付けた名前"));
        assert_eq!(
            after.sessions[0].effective_title_origin(),
            Some(TitleOrigin::Manual)
        );
    }

    #[test]
    fn set_title_records_manual_and_clear_restores_auto_eligibility() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();

        // 1. 無題に対して auto 命名が成功する
        assert!(set_auto_title_in(base, "vp", "t", "claude", 1, "初回自動名").unwrap());
        let reg = load_in(base, "vp", "t", "claude");
        assert_eq!(reg.sessions[0].title.as_deref(), Some("初回自動名"));
        assert_eq!(reg.sessions[0].title_origin, Some(TitleOrigin::Auto));
        assert_eq!(
            reg.sessions[0].effective_title_origin(),
            Some(TitleOrigin::Auto)
        );

        // 2. 同値の auto 更新は保存スキップ（Ok(false)）
        assert!(!set_auto_title_in(base, "vp", "t", "claude", 1, "初回自動名").unwrap());

        // 3. Auto 同士なら新しいタイトルへ追従更新できる
        assert!(set_auto_title_in(base, "vp", "t", "claude", 1, "設計フェーズ").unwrap());
        let reg = load_in(base, "vp", "t", "claude");
        assert_eq!(reg.sessions[0].title.as_deref(), Some("設計フェーズ"));
        assert_eq!(reg.sessions[0].title_origin, Some(TitleOrigin::Auto));

        // 4. 明示 set_title で同名を指定しても Manual へ昇格して保護される
        let (_, saved) =
            set_title_in(base, "vp", "t", "claude", Some(1), Some("設計フェーズ")).unwrap();
        assert_eq!(saved.as_deref(), Some("設計フェーズ"));
        let reg = load_in(base, "vp", "t", "claude");
        assert_eq!(reg.sessions[0].title_origin, Some(TitleOrigin::Manual));

        // 5. Manual に昇格した後は auto が絶対に上書きできない（TOCTOU 保護）
        assert!(!set_auto_title_in(base, "vp", "t", "claude", 1, "上書き試行").unwrap());
        let reg = load_in(base, "vp", "t", "claude");
        assert_eq!(reg.sessions[0].title.as_deref(), Some("設計フェーズ"));
        assert_eq!(reg.sessions[0].title_origin, Some(TitleOrigin::Manual));

        // 6. 空文字 / None でクリアすると title=None, title_origin=None に戻り再び Auto 対象になれる
        let (_, cleared) = set_title_in(base, "vp", "t", "claude", Some(1), Some("   ")).unwrap();
        assert_eq!(cleared, None);
        let reg = load_in(base, "vp", "t", "claude");
        assert_eq!(reg.sessions[0].title, None);
        assert_eq!(reg.sessions[0].title_origin, None);
        assert_eq!(reg.sessions[0].effective_title_origin(), None);

        assert!(set_auto_title_in(base, "vp", "t", "claude", 1, "再自動命名").unwrap());
        let reg = load_in(base, "vp", "t", "claude");
        assert_eq!(reg.sessions[0].title.as_deref(), Some("再自動命名"));
        assert_eq!(reg.sessions[0].title_origin, Some(TitleOrigin::Auto));
    }

    #[test]
    fn engine_title_fills_the_auto_slot_without_undoing_later_names() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let adopt = |title: &str| set_engine_title_in(base, "vp", "t", "agy", 1, title).unwrap();
        let title = || {
            let entry = load_in(base, "vp", "t", "agy").sessions.remove(0);
            (entry.title.clone(), entry.effective_title_origin())
        };
        let auto = |t: &str| (Some(t.to_string()), Some(TitleOrigin::Auto));

        assert!(adopt("engine の題"));
        assert_eq!(title(), auto("engine の題"));
        assert!(!adopt("engine の題"), "同じ題は通知しない");

        // 話題追従で付いた新しい名前を、会話を開き直した時の送り直しで戻さない。
        assert!(set_auto_title_in(base, "vp", "t", "agy", 1, "話題追従の題").unwrap());
        assert!(!adopt("engine の題"));
        assert_eq!(title(), auto("話題追従の題"));
        assert!(adopt("engine の新しい題"));
        assert_eq!(title(), auto("engine の新しい題"));

        // 人が付けた名前は守り、消して無題に戻したら同じ題でも採用する。
        set_title_in(base, "vp", "t", "agy", Some(1), Some("手動名")).unwrap();
        assert!(!adopt("engine の別の題"));
        assert_eq!(title(), (Some("手動名".into()), Some(TitleOrigin::Manual)));
        set_title_in(base, "vp", "t", "agy", Some(1), None).unwrap();
        assert!(adopt("engine の新しい題"));

        // 手動名の間に届いた題も見たことにする: 後で自動名に替わっても、送り直しで戻さない。
        set_title_in(base, "vp", "t", "agy", Some(1), Some("手動名")).unwrap();
        assert!(!adopt("手動の間の題"));
        assert!(set_auto_title_forced_in(base, "vp", "t", "agy", 1, "付け直した題").unwrap());
        assert!(!adopt("手動の間の題"));
        assert_eq!(title(), auto("付け直した題"));

        assert!(!adopt("  "));
        assert!(!set_engine_title_in(base, "vp", "t", "agy", 9, "不在").unwrap());
    }

    #[test]
    fn forced_auto_title_overrides_manual_only_when_explicitly_requested() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        set_title_in(base, "vp", "t", "claude", Some(1), Some("手動名")).unwrap();
        // 通常の自動命名は Manual を守る。
        assert!(!set_auto_title_in(base, "vp", "t", "claude", 1, "自動の候補").unwrap());
        // 明示の --auto --force だけが上書きでき、以後は Auto（話題追従の対象）に戻る。
        assert!(set_auto_title_forced_in(base, "vp", "t", "claude", 1, "明示の自動名").unwrap());
        let reg = load_in(base, "vp", "t", "claude");
        assert_eq!(reg.sessions[0].title.as_deref(), Some("明示の自動名"));
        assert_eq!(reg.sessions[0].title_origin, Some(TitleOrigin::Auto));
        assert!(!set_auto_title_forced_in(base, "vp", "t", "claude", 1, "明示の自動名").unwrap());
        assert!(!set_auto_title_forced_in(base, "vp", "t", "claude", 9, "不在").unwrap());
        assert!(!set_auto_title_forced_in(base, "vp", "t", "claude", 1, "  ").unwrap());
    }

    #[test]
    fn adopt_engine_title_keeps_origin_on_same_name_and_never_creates_registry() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        assert!(!adopt_engine_title_in(base, "vp", "t", "claude", 1, "名前").unwrap());
        assert!(
            !exists_in(base, "vp", "t"),
            "消えた lane の file を作らない"
        );

        assert!(set_auto_title_in(base, "vp", "t", "claude", 1, "自動名").unwrap());
        assert!(!adopt_engine_title_in(base, "vp", "t", "claude", 1, " 自動名 ").unwrap());
        assert!(!adopt_engine_title_in(base, "vp", "t", "claude", 9, "不在").unwrap());
        let origin = |b| load_in(b, "vp", "t", "claude").sessions[0].title_origin;
        assert_eq!(origin(base), Some(TitleOrigin::Auto));

        assert!(adopt_engine_title_in(base, "vp", "t", "claude", 1, "人の名前").unwrap());
        assert_eq!(origin(base), Some(TitleOrigin::Manual));
        assert!(!set_auto_title_in(base, "vp", "t", "claude", 1, "自動の候補").unwrap());
    }

    #[test]
    fn set_auto_title_ignores_blank_and_unknown_session_and_serializes_snake_case() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        assert!(!set_auto_title_in(base, "vp", "t", "claude", 1, "  \n\t ").unwrap());
        assert!(!set_auto_title_in(base, "vp", "t", "claude", 99, "存在しない").unwrap());

        assert!(set_auto_title_in(base, "vp", "t", "claude", 1, "自動名").unwrap());
        let raw = std::fs::read_to_string(registry_file_in(base, "vp", "t")).unwrap();
        assert!(raw.contains("\"title_origin\": \"auto\""), "raw={raw}");

        set_title_in(base, "vp", "t", "claude", Some(1), Some("手動名")).unwrap();
        let raw = std::fs::read_to_string(registry_file_in(base, "vp", "t")).unwrap();
        assert!(raw.contains("\"title_origin\": \"manual\""), "raw={raw}");

        set_title_in(base, "vp", "t", "claude", Some(1), None).unwrap();
        let raw = std::fs::read_to_string(registry_file_in(base, "vp", "t")).unwrap();
        assert!(!raw.contains("title_origin"), "None は省略される: {raw}");
    }

    #[test]
    fn session_id_is_creo_entid_shaped_and_formats_three_char_agent_address() {
        let generated = SessionId::generate();
        assert!(generated.is_valid(), "generated={generated}");
        assert!(generated.as_str().starts_with("ses_1"), "{generated}");
        assert!(!generated.as_str().contains(['0', 'O', 'I', 'l']));
        assert_eq!(generated.short_code().len(), 3);

        let fixed = SessionId::from("ses_1CXK2Q8WPAUUueD7jdRJCt".to_string());
        assert!(fixed.is_valid());
        assert_eq!(fixed.short_code(), "JCt");
        assert_eq!(fixed.suffix_code(4), "RJCt");
        assert_eq!(fixed.suffix_code(6), "jdRJCt");
        assert_eq!(fixed.address_for_agent("agy"), "agy@JCt");

        for invalid in ["", "nd_1CXK2Q8WPAUUueD7jdRJCt", "ses_0OIl12", "ses_abc"] {
            assert!(
                !SessionId::from(invalid.to_string()).is_valid(),
                "invalid should be rejected: {invalid}"
            );
        }
    }

    #[test]
    fn session_handle_parses_entid_and_three_plus_char_codes_without_colliding_with_role_addresses()
    {
        assert_eq!(
            SessionHandle::parse("agy@JCt"),
            Some(SessionHandle::AgentCode {
                agent: "agy".into(),
                code: "JCt".into(),
            })
        );
        assert_eq!(
            SessionHandle::parse("agy@jdRJCt"),
            Some(SessionHandle::AgentCode {
                agent: "agy".into(),
                code: "jdRJCt".into(),
            })
        );
        assert_eq!(
            SessionHandle::parse("claude@mia"),
            Some(SessionHandle::AgentCode {
                agent: "claude".into(),
                code: "mia".into(),
            })
        );
        assert_eq!(
            SessionHandle::parse("shell@p2m"),
            Some(SessionHandle::AgentCode {
                agent: "shell".into(),
                code: "p2m".into(),
            })
        );
        assert_eq!(
            SessionHandle::parse("ses_1CXK2Q8WPAUUueD7jdRJCt"),
            Some(SessionHandle::EntId("ses_1CXK2Q8WPAUUueD7jdRJCt".into()))
        );

        for non_handle in [
            "agent@vantage-point",
            "agent@vp",
            "agent@vp/sub",
            "board@vantage-point",
            "theworld@world",
            "vantage-point/lane/lead",
            "agy@0OI",
            "agy@0OIl12",
            "agy@ab",
            "agy@a",
            "agy@vp/sub",
        ] {
            assert_eq!(
                SessionHandle::parse(non_handle),
                None,
                "must not parse as SessionHandle: {non_handle}"
            );
        }
    }

    #[test]
    fn load_in_backfills_missing_session_ids_and_persists_them_stably() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let file = registry_file_in(base, "vp", "lead");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            r#"{"focused":1,"root":1,"next":3,"sessions":[{"key":1,"agent":"claude","mode":"gui"},{"key":2,"agent":"agy","mode":"gui"}]}"#,
        )
        .unwrap();

        let first = load_in(base, "vp", "lead", "claude");
        assert_eq!(first.sessions.len(), 2);
        assert!(first.sessions[0].id.is_valid());
        assert!(first.sessions[1].id.is_valid());
        assert_ne!(first.sessions[0].id, first.sessions[1].id);

        // write-through 保存されているので 2 回目の load_in でも全く同じ EntId が返る
        let second = load_in(base, "vp", "lead", "claude");
        assert_eq!(first.sessions[0].id, second.sessions[0].id);
        assert_eq!(first.sessions[1].id, second.sessions[1].id);
    }

    #[test]
    fn resolve_handle_in_finds_unique_session_across_world_and_detects_ambiguity() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let known = vec!["anycreative.tech".to_string(), "vantage-point".to_string()];

        let reg_a = SessionRegistry {
            focused: 1,
            root: 1,
            next: 2,
            sessions: vec![SessionEntry {
                id: SessionId::from("ses_1CXK2Q8WPAUUueD7jdRJCt".to_string()),
                key: 1,
                agent: "agy".to_string(),
                mode: SessionMode::Gui,
                conversation: None,
                settings: None,
                permission_mode: None,
                start_model: None,
                last_response: None,
                title: None,
                title_origin: None,
                engine_title: None,
            }],
        };
        save_in(base, "anycreative.tech", "lead", &reg_a).unwrap();

        let reg_b = SessionRegistry {
            focused: 2,
            root: 1,
            next: 3,
            sessions: vec![
                SessionEntry {
                    id: SessionId::from("ses_1Ci5sYuD1iE3dmBy88Mmia".to_string()),
                    key: 1,
                    agent: "claude".to_string(),
                    mode: SessionMode::Gui,
                    conversation: None,
                    settings: None,
                    permission_mode: None,
                    start_model: None,
                    last_response: None,
                    title: None,
                    title_origin: None,
                    engine_title: None,
                },
                SessionEntry {
                    id: SessionId::from("ses_1Ci5sb4aPCk94yGqiK5os9".to_string()),
                    key: 2,
                    agent: "agy".to_string(),
                    mode: SessionMode::Tui,
                    conversation: None,
                    settings: None,
                    permission_mode: None,
                    start_model: None,
                    last_response: None,
                    title: None,
                    title_origin: None,
                    engine_title: None,
                },
            ],
        };
        save_in(base, "vantage-point", "sub-x", &reg_b).unwrap();

        let h1 = SessionHandle::parse("agy@JCt").unwrap();
        let r1 = resolve_handle_in(base, &known, &h1).unwrap();
        assert_eq!(r1.lane.canonical(), "anycreative.tech/lane/lead");
        assert_eq!(r1.session_key, 1);
        assert!(r1.is_root);

        let h2 = SessionHandle::parse("agy@os9").unwrap();
        let r2 = resolve_handle_in(base, &known, &h2).unwrap();
        assert_eq!(r2.lane.canonical(), "vantage-point/lane/sub-x");
        assert_eq!(r2.session_key, 2);
        assert!(!r2.is_root);

        let full = SessionHandle::parse("ses_1Ci5sYuD1iE3dmBy88Mmia").unwrap();
        let r3 = resolve_handle_in(base, &known, &full).unwrap();
        assert_eq!(r3.lane.canonical(), "vantage-point/lane/sub-x");
        assert_eq!(r3.session_key, 1);

        // 末尾 3 文字衝突時は黙って誤配送せず Ambiguous を返し、4 文字以上またはフル EntId で一意解決できる
        let colliding = SessionRegistry {
            focused: 1,
            root: 1,
            next: 2,
            sessions: vec![SessionEntry {
                id: SessionId::from("ses_1ZZZZZZZZZZZZZZZZZZJCt".to_string()),
                key: 1,
                agent: "agy".to_string(),
                mode: SessionMode::Gui,
                conversation: None,
                settings: None,
                permission_mode: None,
                start_model: None,
                last_response: None,
                title: None,
                title_origin: None,
                engine_title: None,
            }],
        };
        save_in(base, "vantage-point", "other", &colliding).unwrap();
        assert!(matches!(
            resolve_handle_in(base, &known, &h1),
            Err(ResolveSessionError::Ambiguous(_))
        ));
        let four_char_a = SessionHandle::parse("agy@RJCt").unwrap();
        assert_eq!(
            resolve_handle_in(base, &known, &four_char_a)
                .unwrap()
                .lane
                .canonical(),
            "anycreative.tech/lane/lead"
        );
        let four_char_b = SessionHandle::parse("agy@ZJCt").unwrap();
        assert_eq!(
            resolve_handle_in(base, &known, &four_char_b)
                .unwrap()
                .lane
                .canonical(),
            "vantage-point/lane/other"
        );
        let full_a = SessionHandle::parse("ses_1CXK2Q8WPAUUueD7jdRJCt").unwrap();
        assert_eq!(
            resolve_handle_in(base, &known, &full_a)
                .unwrap()
                .lane
                .canonical(),
            "anycreative.tech/lane/lead"
        );
    }

    #[test]
    fn load_in_backfills_invalid_and_duplicate_session_ids_and_handle_accepts_agent_entid() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let file = registry_file_in(base, "vp", "dup");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            r#"{"focused":1,"root":1,"next":4,"sessions":[
                {"id":"ses_1CXK2Q8WPAUUueD7jdRJCt","key":1,"agent":"claude","mode":"gui"},
                {"id":"ses_1CXK2Q8WPAUUueD7jdRJCt","key":2,"agent":"agy","mode":"gui"},
                {"id":"ses_0OIl12","key":3,"agent":"codex","mode":"tui"}
            ]}"#,
        )
        .unwrap();

        let loaded = load_in(base, "vp", "dup", "claude");
        assert_eq!(loaded.sessions[0].id.as_str(), "ses_1CXK2Q8WPAUUueD7jdRJCt");
        assert!(loaded.sessions[1].id.is_valid());
        assert!(loaded.sessions[2].id.is_valid());
        assert_ne!(loaded.sessions[0].id, loaded.sessions[1].id);
        assert_ne!(loaded.sessions[1].id, loaded.sessions[2].id);

        let again = load_in(base, "vp", "dup", "claude");
        assert_eq!(loaded, again);

        let qualified_full =
            SessionHandle::parse(&format!("AGY@{}", loaded.sessions[1].id)).unwrap();
        let resolved = resolve_handle_in(base, &["vp".to_string()], &qualified_full).unwrap();
        assert_eq!(resolved.session_key, 2);
        assert_eq!(resolved.agent, "agy");
    }

    #[test]
    fn mint_unique_session_id_retries_on_three_char_short_code_collision() {
        let mut used_ids =
            std::collections::HashSet::from(["ses_1CXK2Q8WPAUUueD7jdRJCt".to_string()]);
        let mut used_shorts = std::collections::HashSet::from(["JCt".to_string()]);
        let seq = [
            "ses_1AAAAAAAAAAAAAAAAAAJCt",
            "ses_1BBBBBBBBBBBBBBBBBBJCt",
            "ses_1CCCCCCCCCCCCCCCCCCx9Z",
        ];
        let mut idx = 0usize;
        let minted = mint_unique_session_id_with(&mut used_ids, &mut used_shorts, || {
            let s = seq[idx];
            idx += 1;
            SessionId::from(s)
        });
        assert_eq!(minted.as_str(), "ses_1CCCCCCCCCCCCCCCCCCx9Z");
        assert_eq!(minted.short_code(), "x9Z");
        assert!(used_shorts.contains("x9Z"));
    }

    #[test]
    fn set_root_mode_persists_tui_default_lane_and_avoids_short_code_collisions_on_session_one() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        assert!(!exists_in(base, "vp", "shell-lane"));

        // Tui 既定の shell lane でも初回 set_root_mode_in で registry ファイルが永続化され、
        // `resolve_handle_in` で `shell@<3文字>` を一意解決できる（戻り値は mode 変化なしのため false 互換）
        assert!(
            !set_root_mode_in(base, "vp", "shell-lane", "shell", SessionMode::Tui).unwrap(),
            "mode 自体は既定 Tui と同値なので false"
        );
        assert!(
            exists_in(base, "vp", "shell-lane"),
            "初回でも EntId 確定のため永続化される"
        );
        let shell_reg = load_in(base, "vp", "shell-lane", "shell");
        let shell_addr = shell_reg.sessions[0].id.address_for_agent("shell");
        let handle = SessionHandle::parse(&shell_addr).unwrap();
        let resolved = resolve_handle_in(base, &["vp".to_string()], &handle).unwrap();
        assert_eq!(resolved.lane.canonical(), "vp/lane/shell-lane");
        assert_eq!(resolved.session_key, 1);

        // 別 lane を新規作成する際も `#1` が single_in で採番され、既存 short_code を避ける
        let mut shorts = std::collections::HashSet::new();
        shorts.insert(shell_reg.sessions[0].id.short_code().to_string());
        for i in 0..8 {
            let lane = format!("sub-{i}");
            set_root_mode_in(base, "vp", &lane, "claude", SessionMode::Gui).unwrap();
            let reg = load_in(base, "vp", &lane, "claude");
            assert!(
                shorts.insert(reg.sessions[0].id.short_code().to_string()),
                "#1 short_code must remain unique across newly created lanes"
            );
        }
    }
}
