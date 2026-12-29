//! 保存済み記録だけを読む。engine / pane の起動経路は依存させない。

use std::sync::LazyLock;

use crate::conversation::event::ConversationEvent;
use base64::Engine;

mod agy;
mod file;
mod opencode;
mod service_log;
pub(crate) use service_log::{record_bokka, record_vpcode};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ObservationItem {
    pub source: String,
    pub position: i64,
    pub timestamp: Option<String>,
    pub events: Vec<ConversationEvent>,
    pub truncated: bool,
    pub content_unavailable: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ObservationPage {
    pub items: Vec<ObservationItem>,
    pub next_cursor: Option<String>,
    pub coverage: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ObservationInspection {
    pub snapshot: String,
    pub items: Vec<ObservationItem>,
    pub coverage: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ObservationTarget {
    pub id: String,
    pub repo: String,
    pub lane: String,
    pub session: u32,
    pub engine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    pub conversation: Option<String>,
    pub source: Option<String>,
    pub availability: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ObservationList {
    pub targets: Vec<ObservationTarget>,
    pub next_cursor: Option<String>,
}

pub fn list_page(cursor: Option<&str>, limit: usize) -> Result<ObservationList, String> {
    let targets = list()?;
    let start = match cursor {
        Some(cursor) => targets
            .iter()
            .position(|target| target.id == cursor)
            .map(|index| index + 1)
            .ok_or_else(|| "list cursor が失効しました".to_string())?,
        None => 0,
    };
    let has_more = targets.len() > start.saturating_add(limit.clamp(1, 100));
    let page: Vec<_> = targets
        .into_iter()
        .skip(start)
        .take(limit.clamp(1, 100))
        .collect();
    let next_cursor = if has_more {
        page.last().map(|target| target.id.clone())
    } else {
        None
    };
    Ok(ObservationList {
        targets: page,
        next_cursor,
    })
}

pub fn list() -> Result<Vec<ObservationTarget>, String> {
    list_in(&crate::config::vp_state_dir(), &home_dir()?)
}

pub fn inspect(target_id: &str) -> Result<ObservationInspection, String> {
    inspect_query(Some(target_id), None, None)
}

pub fn inspect_query(
    target: Option<&str>,
    lane: Option<&str>,
    session: Option<&str>,
) -> Result<ObservationInspection, String> {
    inspect_query_in(
        &crate::config::vp_state_dir(),
        &home_dir()?,
        target,
        lane,
        session,
    )
}

pub fn read(snapshot: &str, limit: usize) -> Result<ObservationPage, String> {
    read_in(
        &crate::config::vp_state_dir(),
        &home_dir()?,
        snapshot,
        limit,
    )
}

fn home_dir() -> Result<std::path::PathBuf, String> {
    dirs::home_dir().ok_or_else(|| "HOME がありません".into())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct TargetKey {
    repo: String,
    lane: String,
    session: u32,
    engine: String,
    conversation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct SnapshotEnvelope {
    target: String,
    record: String,
}

fn encode_json<T: serde::Serialize>(value: &T) -> Result<String, String> {
    let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

fn decode_json<T: serde::de::DeserializeOwned>(value: &str) -> Result<T, String> {
    if value.len() > 4096 {
        return Err("cursor が長すぎます".into());
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| "cursor が不正".to_string())?;
    serde_json::from_slice(&bytes).map_err(|_| "cursor が不正".to_string())
}

fn valid_record_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn source_path(
    state: &std::path::Path,
    home: &std::path::Path,
    target: &ObservationTarget,
) -> Option<std::path::PathBuf> {
    if target.availability == "readable_source_only" {
        return target.source.as_ref().map(std::path::PathBuf::from);
    }
    if target.engine == "world" {
        let suffix = target
            .id
            .strip_prefix(&format!("service:{}:", target.engine))?;
        if !matches!(suffix, "current" | "1" | "2" | "3" | "4" | "5") {
            return None;
        }
        let primary_base = if state == crate::config::vp_state_dir() {
            vp_paths::kdl_log::chronista_log_file("vp-daemon")
        } else {
            state.join("log").join("vp-daemon.kdl.log")
        };
        let primary = if suffix == "current" {
            primary_base
        } else {
            std::path::PathBuf::from(format!("{}.{suffix}", primary_base.display()))
        };
        if primary.is_file() {
            return Some(primary);
        }
        let legacy = state.join("log").join(if suffix == "current" {
            "daemon.kdl.log".to_string()
        } else {
            format!("daemon.kdl.log.{suffix}")
        });
        return Some(if legacy.is_file() { legacy } else { primary });
    }
    if matches!(target.engine.as_str(), "bokka" | "vpcode")
        && target.id == format!("service:{}", target.engine)
    {
        return Some(state.join(format!("observation/{}.jsonl", target.engine)));
    }
    let id = target.conversation.as_deref()?;
    if !valid_record_id(id) {
        return None;
    }
    match target.engine.as_str() {
        "replay" => Some(
            state
                .join("conversation_replay")
                .join(format!("{id}.jsonl")),
        ),
        "vpcode_transcript" => Some(state.join("vpcode_transcript").join(format!("{id}.jsonl"))),
        "agy" => Some(
            home.join(".gemini/antigravity-cli/conversations")
                .join(format!("{id}.db")),
        ),
        "claude" => std::fs::read_dir(home.join(".claude/projects"))
            .ok()?
            .flatten()
            .map(|entry| entry.path().join(format!("{id}.jsonl")))
            .find(|path| path.is_file()),
        "codex" => {
            let base = home
                .join(".codex/sessions/*/*/*")
                .join(format!("rollout-*{id}.jsonl"));
            for pattern in [
                base.clone(),
                std::path::PathBuf::from(format!("{}.zst", base.display())),
            ] {
                if let Some(path) = glob::glob(pattern.to_str()?)
                    .ok()?
                    .flatten()
                    .find(|path| path.is_file())
                {
                    return Some(path);
                }
            }
            None
        }
        "grok" => {
            let pattern = home
                .join(".grok/sessions/**")
                .join(format!("{id}/chat_history.jsonl"));
            glob::glob(pattern.to_str()?)
                .ok()?
                .flatten()
                .find(|path| path.is_file())
        }
        "muse" => {
            let pattern = home
                .join(".local/share/muse/sessions/*/*/*")
                .join(format!("{id}/session.jsonl"));
            glob::glob(pattern.to_str()?)
                .ok()?
                .flatten()
                .find(|path| path.is_file())
        }
        "opencode" => Some(home.join(".local/share/opencode/opencode.db")),
        _ => None,
    }
}

fn list_in(
    state: &std::path::Path,
    home: &std::path::Path,
) -> Result<Vec<ObservationTarget>, String> {
    let dir = state.join("conversation_sessions");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => Some(entries),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("session registry を列挙できません: {e}")),
    };
    let mut targets = Vec::new();
    for entry in entries.into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str().and_then(|name| name.strip_suffix(".json")) else {
            continue;
        };
        let Some((repo, lane)) = name.split_once("__") else {
            continue;
        };
        if vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&lane)
            && dir
                .join(format!("{repo}__{}.json", vp_paths::ROOT_LANE_NAME))
                .is_file()
        {
            // 新名 `__lead.json` と移行衝突残骸の旧名が併存しているときは現役の新名だけを列挙する。
            continue;
        }
        let raw = match std::fs::read(entry.path()) {
            Ok(raw) => raw,
            Err(_) => continue,
        };
        let registry: crate::lane::session_registry::SessionRegistry =
            match serde_json::from_slice(&raw) {
                Ok(registry) => registry,
                Err(_) => continue,
            };
        for session in registry.sessions {
            let session_id = session
                .id
                .is_valid()
                .then(|| session.id.as_str().to_string());
            let address = session
                .id
                .is_valid()
                .then(|| session.id.address_for_agent(&session.agent));
            let key = TargetKey {
                repo: repo.to_string(),
                lane: lane.to_string(),
                session: session.key,
                engine: session.agent,
                conversation: session.conversation,
                source: None,
            };
            let id = encode_json(&key)?;
            let mut target = ObservationTarget {
                id,
                repo: key.repo,
                lane: key.lane,
                session: key.session,
                engine: key.engine,
                session_id,
                address,
                conversation: key.conversation,
                source: None,
                availability: "unsupported".into(),
            };
            if let Some(path) = source_path(state, home, &target) {
                target.source = Some(path.display().to_string());
                target.availability = if path.is_file() {
                    "readable"
                } else {
                    "missing"
                }
                .into();
            } else if target.conversation.is_none() {
                target.availability = "no_conversation_id".into();
            } else if matches!(target.engine.as_str(), "claude" | "codex" | "grok" | "muse") {
                target.availability = "missing".into();
            }
            targets.push(target);
        }
    }
    append_native_only(home, &mut targets)?;
    append_vp_records(state, &mut targets)?;
    let opencode_db = home.join(".local/share/opencode/opencode.db");
    for id in opencode::sessions(&opencode_db)? {
        if !valid_record_id(&id)
            || targets.iter().any(|target| {
                target.engine == "opencode" && target.conversation.as_deref() == Some(&id)
            })
        {
            continue;
        }
        let key = TargetKey {
            repo: "".into(),
            lane: "".into(),
            session: 0,
            engine: "opencode".into(),
            conversation: Some(id.clone()),
            source: Some(opencode_db.display().to_string()),
        };
        targets.push(ObservationTarget {
            id: encode_json(&key)?,
            repo: "unknown".into(),
            lane: "unknown".into(),
            session: 0,
            engine: "opencode".into(),
            session_id: None,
            address: None,
            conversation: Some(id),
            source: Some(opencode_db.display().to_string()),
            availability: "readable_source_only".into(),
        });
    }
    for engine in ["world"] {
        for suffix in ["current", "1", "2", "3", "4", "5"] {
            let target = ObservationTarget {
                id: format!("service:{engine}:{suffix}"),
                repo: "world".into(),
                lane: "service".into(),
                session: 0,
                engine: engine.into(),
                session_id: None,
                address: None,
                conversation: None,
                source: None,
                availability: String::new(),
            };
            let path = source_path(state, home, &target).expect("known service log suffix");
            if !path.is_file() && suffix != "current" {
                continue;
            }
            targets.push(ObservationTarget {
                source: Some(path.display().to_string()),
                availability: if path.is_file() {
                    "readable"
                } else {
                    "missing"
                }
                .into(),
                ..target
            });
        }
    }
    for engine in ["bokka", "vpcode"] {
        let log = state.join(format!("observation/{engine}.jsonl"));
        targets.push(ObservationTarget {
            id: format!("service:{engine}"),
            repo: "world".into(),
            lane: "service".into(),
            session: 0,
            engine: engine.into(),
            session_id: None,
            address: None,
            conversation: None,
            source: Some(log.display().to_string()),
            availability: if log.is_file() {
                "readable"
            } else {
                "no_record"
            }
            .into(),
        });
    }
    // availability は作業中に変わる。ページ cursor の順序は identity だけで固定する。
    targets.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(targets)
}

fn append_vp_records(
    state: &std::path::Path,
    targets: &mut Vec<ObservationTarget>,
) -> Result<(), String> {
    for (engine, dir) in [
        ("replay", "conversation_replay"),
        ("vpcode_transcript", "vpcode_transcript"),
    ] {
        let entries = match std::fs::read_dir(state.join(dir)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{dir} を列挙できません: {e}")),
        };
        for (index, entry) in entries.flatten().enumerate() {
            if index >= 2000 {
                return Err(format!("{dir} の記録が多すぎます (2000 件超)"));
            }
            let path = entry.path();
            let Some(id) = path.file_stem().and_then(|name| name.to_str()) else {
                continue;
            };
            if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl")
                || !valid_record_id(id)
                || !path.is_file()
            {
                continue;
            }
            let key = TargetKey {
                repo: "".into(),
                lane: "".into(),
                session: 0,
                engine: engine.into(),
                conversation: Some(id.into()),
                source: Some(path.display().to_string()),
            };
            targets.push(ObservationTarget {
                id: encode_json(&key)?,
                repo: "unknown".into(),
                lane: "unknown".into(),
                session: 0,
                engine: engine.into(),
                session_id: None,
                address: None,
                conversation: Some(id.into()),
                source: Some(path.display().to_string()),
                availability: "readable_source_only".into(),
            });
        }
    }
    Ok(())
}

fn append_native_only(
    home: &std::path::Path,
    targets: &mut Vec<ObservationTarget>,
) -> Result<(), String> {
    let patterns = [
        (
            "agy",
            home.join(".gemini/antigravity-cli/conversations/*.db"),
        ),
        ("claude", home.join(".claude/projects/*/*.jsonl")),
        ("codex", home.join(".codex/sessions/*/*/*/rollout-*.jsonl")),
        (
            "codex",
            home.join(".codex/sessions/*/*/*/rollout-*.jsonl.zst"),
        ),
        ("grok", home.join(".grok/sessions/**/chat_history.jsonl")),
        (
            "muse",
            home.join(".local/share/muse/sessions/*/*/*/*/session.jsonl"),
        ),
    ];
    for (engine, pattern) in patterns {
        let Some(pattern) = pattern.to_str() else {
            continue;
        };
        let Ok(paths) = glob::glob(pattern) else {
            continue;
        };
        for (index, path) in paths.flatten().enumerate() {
            if index >= 2000 {
                return Err(format!(
                    "{engine} native 記録が多すぎます (pattern あたり 2000 件超)"
                ));
            }
            let id = match engine {
                "grok" | "muse" => path.parent().and_then(|p| p.file_name()),
                _ => path.file_stem(),
            }
            .and_then(|name| name.to_str());
            let Some(id) = id else { continue };
            let id = if engine == "codex" {
                let id = id.strip_suffix(".jsonl").unwrap_or(id);
                id.rsplit('-')
                    .take(5)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("-")
            } else {
                id.to_string()
            };
            if !valid_record_id(&id)
                || targets.iter().any(|target| {
                    target.engine == engine
                        && target.conversation.as_deref() == Some(&id)
                        && target.availability != "readable_source_only"
                        && target.source.as_deref() == path.to_str()
                })
            {
                continue;
            }
            let key = TargetKey {
                repo: "".into(),
                lane: "".into(),
                session: 0,
                engine: engine.into(),
                conversation: Some(id.clone()),
                source: Some(path.display().to_string()),
            };
            targets.push(ObservationTarget {
                id: encode_json(&key)?,
                repo: "unknown".into(),
                lane: "unknown".into(),
                session: 0,
                engine: engine.into(),
                session_id: None,
                address: None,
                conversation: Some(id),
                source: Some(path.display().to_string()),
                availability: "readable_source_only".into(),
            });
        }
    }
    Ok(())
}

fn find_target_by_handle(
    targets: &[ObservationTarget],
    handle: &crate::lane::session_registry::SessionHandle,
) -> Result<ObservationTarget, String> {
    use crate::lane::session_registry::SessionId;
    let matched: Vec<&ObservationTarget> = targets
        .iter()
        .filter(|t| {
            t.session_id
                .as_deref()
                .is_some_and(|sid| handle.matches_id_and_agent(&SessionId::from(sid), &t.engine))
        })
        .collect();
    match matched.len() {
        0 => Err(format!(
            "target identity が現在の registry にありません: {handle}"
        )),
        1 => Ok(matched[0].clone()),
        _ => {
            let candidates: Vec<String> = matched
                .into_iter()
                .map(|t| {
                    format!(
                        "{}/{}#{} ({})",
                        t.repo,
                        t.lane,
                        t.session,
                        t.session_id.as_deref().unwrap_or("?")
                    )
                })
                .collect();
            Err(format!(
                "セッション指定が複数候補に一致しました（より長い末尾コード `<agent>@<4〜6文字>` またはフル EntId `ses_...` で指定してください）: {}",
                candidates.join(", ")
            ))
        }
    }
}

fn target_matches_lane_address(lane_raw: &str, target: &ObservationTarget) -> Result<bool, String> {
    let addr = crate::repo::lane::parse_address(lane_raw)
        .ok_or_else(|| format!("不正な lane 指定です: '{lane_raw}'"))?;
    let sanitized_repo = crate::lane::session_store::sanitize(&addr.repo);
    let sanitized_lane = crate::lane::session_store::sanitize(&addr.name);
    let lane_ok = target.lane == sanitized_lane
        || (addr.is_root() && vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&target.lane.as_str()));
    Ok(target.repo == sanitized_repo && lane_ok)
}

fn resolve_lane_root_key_in(state: &std::path::Path, addr: &crate::repo::lane::LaneAddress) -> u32 {
    if !addr.is_root() || crate::lane::session_registry::exists_in(state, &addr.repo, &addr.name) {
        return crate::lane::session_registry::root_in(state, &addr.repo, &addr.name);
    }
    for legacy in vp_paths::LEGACY_ROOT_LANE_NAMES.iter().rev() {
        if crate::lane::session_registry::exists_in(state, &addr.repo, legacy) {
            return crate::lane::session_registry::root_in(state, &addr.repo, legacy);
        }
    }
    1
}

fn find_target_by_lane_and_key(
    state: &std::path::Path,
    targets: &[ObservationTarget],
    lane_raw: &str,
    session_key: Option<u32>,
) -> Result<ObservationTarget, String> {
    let addr = crate::repo::lane::parse_address(lane_raw)
        .ok_or_else(|| format!("不正な lane 指定です: '{lane_raw}'"))?;
    let expected_key = match session_key {
        Some(k) => k,
        None => resolve_lane_root_key_in(state, &addr),
    };
    let mut matched = Vec::new();
    for t in targets {
        if t.session == expected_key && target_matches_lane_address(lane_raw, t)? {
            matched.push(t.clone());
        }
    }
    match matched.len() {
        0 => Err(format!(
            "target identity が現在の registry にありません: {lane_raw}#{expected_key}"
        )),
        1 => Ok(matched.into_iter().next().expect("len == 1")),
        _ => Err(format!(
            "target が複数候補に一致しました: {lane_raw}#{expected_key}"
        )),
    }
}

fn resolve_inspect_target(
    state: &std::path::Path,
    targets: &[ObservationTarget],
    target: Option<&str>,
    lane: Option<&str>,
    session: Option<&str>,
) -> Result<ObservationTarget, String> {
    use crate::lane::session_registry::SessionHandle;

    let target = target.map(str::trim).filter(|s| !s.is_empty());
    let lane = lane.map(str::trim).filter(|s| !s.is_empty());
    let session = session.map(str::trim).filter(|s| !s.is_empty());

    let validate_extra = |found: &ObservationTarget,
                          lane_opt: Option<&str>,
                          session_opt: Option<&str>|
     -> Result<(), String> {
        if let Some(l) = lane_opt {
            if let Some(lh) = SessionHandle::parse(l) {
                let by_lane = find_target_by_handle(targets, &lh)?;
                if by_lane.id != found.id {
                    return Err(format!(
                        "指定された lane ({l}) と対象セッションの解決先が一致しません"
                    ));
                }
            } else if !target_matches_lane_address(l, found)? {
                return Err(format!(
                    "指定された lane ({l}) と対象セッション ({}/{}) が一致しません",
                    found.repo, found.lane
                ));
            }
        }
        if let Some(s) = session_opt {
            if let Some(sh) = SessionHandle::parse(s) {
                let by_sess = find_target_by_handle(targets, &sh)?;
                if by_sess.id != found.id {
                    return Err(format!(
                        "指定された session ({s}) と対象の解決先が一致しません"
                    ));
                }
            } else {
                let key = s
                    .parse::<u32>()
                    .ok()
                    .filter(|k| *k >= 1)
                    .ok_or_else(|| format!("不正な session 指定です: '{s}'"))?;
                if found.session != key {
                    return Err(format!(
                        "指定された session ({key}) と対象の session (#{}) が一致しません",
                        found.session
                    ));
                }
            }
        }
        Ok(())
    };

    if let Some(tid) = target {
        if let Some(exact) = targets.iter().find(|t| t.id == tid) {
            validate_extra(exact, lane, session)?;
            return Ok(exact.clone());
        }
        if let Some(handle) = SessionHandle::parse(tid) {
            let found = find_target_by_handle(targets, &handle)?;
            validate_extra(&found, lane, session)?;
            return Ok(found);
        }
        if lane.is_none() && crate::repo::lane::parse_address(tid).is_some() {
            return resolve_inspect_target(state, targets, None, Some(tid), session);
        }
        return Err("target identity が現在の registry にありません".to_string());
    }

    if let Some(s) = session
        && let Some(sh) = SessionHandle::parse(s)
    {
        let found = find_target_by_handle(targets, &sh)?;
        validate_extra(&found, lane, None)?;
        return Ok(found);
    }

    if let Some(l) = lane {
        if let Some(lh) = SessionHandle::parse(l) {
            let found = find_target_by_handle(targets, &lh)?;
            validate_extra(&found, None, session)?;
            return Ok(found);
        }
        let key = match session {
            None => None,
            Some(s) => Some(
                s.parse::<u32>()
                    .ok()
                    .filter(|k| *k >= 1)
                    .ok_or_else(|| format!("不正な session 指定です: '{s}'"))?,
            ),
        };
        return find_target_by_lane_and_key(state, targets, l, key);
    }

    Err(
        "target、lane、または session（`<agent>@<3文字>` / `ses_...`）のいずれかを指定してください"
            .to_string(),
    )
}

#[cfg(test)]
fn inspect_in(
    state: &std::path::Path,
    home: &std::path::Path,
    target_id: &str,
) -> Result<ObservationInspection, String> {
    inspect_query_in(state, home, Some(target_id), None, None)
}

fn inspect_query_in(
    state: &std::path::Path,
    home: &std::path::Path,
    target: Option<&str>,
    lane: Option<&str>,
    session: Option<&str>,
) -> Result<ObservationInspection, String> {
    let targets = list_in(state, home)?;
    let resolved = resolve_inspect_target(state, &targets, target, lane, session)?;
    let canonical_target_id = resolved.id.clone();
    let path = source_path(state, home, &resolved)
        .ok_or_else(|| format!("{} の native reader は未対応", resolved.engine))?;
    let mut inspection = match resolved.engine.as_str() {
        "agy" => inspect_agy_in(&path, resolved.conversation.as_deref().unwrap_or_default())?,
        "opencode" => {
            opencode::inspect(&path, resolved.conversation.as_deref().unwrap_or_default())?
        }
        _ => file::inspect(&path, &resolved.engine)?,
    };
    inspection.snapshot = encode_json(&SnapshotEnvelope {
        target: canonical_target_id,
        record: inspection.snapshot,
    })?;
    Ok(inspection)
}

fn read_in(
    state: &std::path::Path,
    home: &std::path::Path,
    snapshot: &str,
    limit: usize,
) -> Result<ObservationPage, String> {
    let envelope: SnapshotEnvelope = decode_json(snapshot)?;
    let target = list_in(state, home)?
        .into_iter()
        .find(|target| target.id == envelope.target)
        .ok_or_else(|| "snapshot_invalid: target identity が変わりました".to_string())?;
    let path = source_path(state, home, &target)
        .ok_or_else(|| "snapshot_invalid: 出典がありません".to_string())?;
    let mut page = match target.engine.as_str() {
        "agy" => read_agy_in(&path, &envelope.record, limit)?,
        "opencode" => opencode::read(
            &path,
            target.conversation.as_deref().unwrap_or_default(),
            &envelope.record,
            limit,
        )?,
        _ => file::read(&path, &target.engine, &envelope.record, limit)?,
    };
    if let Some(next) = page.next_cursor.take() {
        page.next_cursor = Some(encode_json(&SnapshotEnvelope {
            target: envelope.target,
            record: next,
        })?);
    }
    Ok(page)
}

fn inspect_agy_in(
    path: &std::path::Path,
    conversation: &str,
) -> Result<ObservationInspection, String> {
    agy::inspect(path, conversation)
}

fn read_agy_in(
    path: &std::path::Path,
    cursor: &str,
    limit: usize,
) -> Result<ObservationPage, String> {
    agy::read(path, cursor, limit)
}

/// agy trajectory の wire field を位置で読む。既知の可視 field だけを許可し、
/// assistant field 20.3（内部推論）や要約 step 23 は通さない。
fn decode_agy_step(step_type: i64, payload: &[u8]) -> Vec<ConversationEvent> {
    match step_type {
        14 => text_field(payload, &[19, 2])
            .map(|text| ConversationEvent::UserMessage {
                text: mask_known_secrets(&text),
            })
            .into_iter()
            .collect(),
        15 => text_field(payload, &[20, 1])
            .map(|text| ConversationEvent::MessageChunk {
                text: mask_known_secrets(&text),
            })
            .into_iter()
            .collect(),
        132 => {
            let Some(tool) = bytes_field(payload, 140) else {
                return Vec::new();
            };
            let mut attrs = std::collections::HashMap::new();
            for entry in repeated_bytes_field(tool, 1) {
                if let (Some(key), Some(value)) = (text_field(entry, &[1]), text_field(entry, &[2]))
                {
                    attrs.insert(key, value);
                }
            }
            let Some(name) = attrs.get("ToolName") else {
                return Vec::new();
            };
            let name = match attrs.get("ServerName") {
                Some(server) => format!("{server}/{name}"),
                None => name.clone(),
            };
            let name = mask_known_secrets(&name);
            let input = attrs
                .get("Arguments")
                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                .unwrap_or_else(|| {
                    serde_json::Value::String(attrs.get("Arguments").cloned().unwrap_or_default())
                });
            let input = mask_json(input);
            let id = "agy-tool".to_string();
            let mut events = vec![ConversationEvent::ToolCall {
                id: id.clone(),
                name,
                input,
            }];
            if let Some(result) = bytes_field(tool, 2).and_then(|r| text_field(r, &[1])) {
                events.push(ConversationEvent::ToolCallUpdate {
                    tool_use_id: id,
                    content: mask_result(&result),
                    is_error: false,
                });
            }
            events
        }
        _ => Vec::new(),
    }
}

fn bounded_events(position: i64, events: Vec<ConversationEvent>) -> (Vec<ConversationEvent>, bool) {
    let mut clipped = false;
    let events = events
        .into_iter()
        .filter_map(|event| match event {
            ConversationEvent::UserMessage { text } => Some(ConversationEvent::UserMessage {
                text: clip(mask_known_secrets(&text), &mut clipped),
            }),
            ConversationEvent::MessageChunk { text } => Some(ConversationEvent::MessageChunk {
                text: clip(mask_known_secrets(&text), &mut clipped),
            }),
            ConversationEvent::Notice { message } => Some(ConversationEvent::Notice {
                message: clip(mask_known_secrets(&message), &mut clipped),
            }),
            ConversationEvent::ToolCall { id, name, input } => {
                let input = mask_json(input);
                let rendered = input.to_string();
                let input = if rendered.len() > 8192 {
                    serde_json::Value::String(clip(rendered, &mut clipped))
                } else {
                    input
                };
                Some(ConversationEvent::ToolCall {
                    id: if id == "agy-tool" {
                        format!("agy:{position}")
                    } else {
                        clip(mask_known_secrets(&id), &mut clipped)
                    },
                    name: clip(mask_known_secrets(&name), &mut clipped),
                    input,
                })
            }
            ConversationEvent::ToolCallUpdate {
                tool_use_id,
                content,
                is_error,
            } => Some(ConversationEvent::ToolCallUpdate {
                tool_use_id: if tool_use_id == "agy-tool" {
                    format!("agy:{position}")
                } else {
                    clip(mask_known_secrets(&tool_use_id), &mut clipped)
                },
                content: clip(mask_result(&content), &mut clipped),
                is_error,
            }),
            _ => None,
        })
        .collect();
    (events, clipped)
}

fn clip(text: String, truncated: &mut bool) -> String {
    if text.len() <= 8192 {
        return text;
    }
    let mut end = 8192;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    *truncated = true;
    format!(
        "{}\n[TRUNCATED: source item exceeds 8192 bytes]",
        &text[..end]
    )
}

pub(crate) fn mask_known_secrets(text: &str) -> String {
    static RULES: LazyLock<Vec<regex::Regex>> = LazyLock::new(|| {
        [
            r"(?i)Bearer\s+[A-Za-z0-9._~+/-]{8,}",
            r"\b(?:sk-|ghp_|github_pat_|xoxb-|xoxp-|AIza)[A-Za-z0-9_-]{12,}\b",
            r#"(?i)["'](?:api[_-]?key|private[_-]?key|access[_-]?token|token|secret|password|authorization|credential)["']\s*:\s*["']?[^"'\s,;}]+"#,
            r"(?i)(?:api[_-]?key|access[_-]?token|secret|password)\s*[:=]\s*[^\s,;}]{8,}",
        ]
        .into_iter()
        .map(|rule| regex::Regex::new(rule).expect("constant regex"))
        .collect()
    });
    RULES.iter().fold(text.to_string(), |masked, rule| {
        rule.replace_all(&masked, "[REDACTED]").into_owned()
    })
}

fn mask_result(text: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(value @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) => {
            mask_json(value).to_string()
        }
        _ => mask_known_secrets(text),
    }
}

fn mask_json(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::Value::String(mask_known_secrets(&s)),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(mask_json).collect())
        }
        serde_json::Value::Object(items) => serde_json::Value::Object(
            items
                .into_iter()
                .map(|(key, value)| {
                    let lower = key.to_ascii_lowercase();
                    let value = if [
                        "token",
                        "secret",
                        "password",
                        "api_key",
                        "apikey",
                        "authorization",
                        "private_key",
                        "credential",
                    ]
                    .iter()
                    .any(|name| lower.contains(name))
                    {
                        serde_json::Value::String("[REDACTED]".into())
                    } else {
                        mask_json(value)
                    };
                    (mask_known_secrets(&key), value)
                })
                .collect(),
        ),
        other => other,
    }
}

fn text_field(bytes: &[u8], path: &[u64]) -> Option<String> {
    let (&first, rest) = path.split_first()?;
    let value = bytes_field(bytes, first)?;
    if rest.is_empty() {
        std::str::from_utf8(value).ok().map(str::to_string)
    } else {
        text_field(value, rest)
    }
}

fn bytes_field(bytes: &[u8], number: u64) -> Option<&[u8]> {
    repeated_bytes_field(bytes, number).next()
}

fn repeated_bytes_field(bytes: &[u8], number: u64) -> impl Iterator<Item = &[u8]> {
    wire_fields(bytes)
        .into_iter()
        .filter(move |(field, _)| *field == number)
        .map(|(_, value)| value)
}

/// wire type 2 だけを返す。未知の field と壊れた末尾は無視する。
fn wire_fields(bytes: &[u8]) -> Vec<(u64, &[u8])> {
    let mut cursor = 0;
    let mut found = Vec::new();
    while cursor < bytes.len() {
        let Some(key) = read_varint(bytes, &mut cursor) else {
            break;
        };
        let (field, kind) = (key >> 3, key & 7);
        if field == 0 {
            break;
        }
        match kind {
            0 => {
                if read_varint(bytes, &mut cursor).is_none() {
                    break;
                }
            }
            1 => {
                if !skip(bytes, &mut cursor, 8) {
                    break;
                }
            }
            2 => {
                let Some(length) =
                    read_varint(bytes, &mut cursor).and_then(|v| usize::try_from(v).ok())
                else {
                    break;
                };
                let Some(end) = cursor.checked_add(length).filter(|end| *end <= bytes.len()) else {
                    break;
                };
                found.push((field, &bytes[cursor..end]));
                cursor = end;
            }
            5 => {
                if !skip(bytes, &mut cursor, 4) {
                    break;
                }
            }
            _ => break,
        }
    }
    found
}

fn skip(bytes: &[u8], cursor: &mut usize, count: usize) -> bool {
    match cursor.checked_add(count).filter(|end| *end <= bytes.len()) {
        Some(end) => {
            *cursor = end;
            true
        }
        None => false,
    }
}

fn read_varint(bytes: &[u8], cursor: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..=63).step_by(7) {
        let byte = *bytes.get(*cursor)?;
        *cursor += 1;
        value |= u64::from(byte & 127) << shift;
        if byte & 128 == 0 {
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(number: u64, value: &[u8]) -> Vec<u8> {
        let mut out = varint(number << 3 | 2);
        out.extend(varint(value.len() as u64));
        out.extend(value);
        out
    }

    fn varint(mut value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        while value >= 128 {
            out.push((value as u8 & 127) | 128);
            value >>= 7;
        }
        out.push(value as u8);
        out
    }

    // Memory: mem_1Ci37fbsHDP6MmFxyGiGg7
    #[test]
    fn native_record_survives_missing_registry_without_invented_lane() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let state = temp.path().join("state");
        let project = home.join(".claude/projects/project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            project.join("conversation-1.jsonl"),
            b"{\"type\":\"user\",\"message\":{\"content\":\"hello\"}}\n",
        )
        .unwrap();
        let targets = list_in(&state, &home).unwrap();
        let target = targets
            .iter()
            .find(|target| target.engine == "claude")
            .unwrap();
        assert_eq!(target.repo, "unknown");
        assert_eq!(target.lane, "unknown");
        assert_eq!(target.availability, "readable_source_only");
        let inspection = inspect_in(&state, &home, &target.id).unwrap();
        assert_eq!(inspection.items.len(), 1);
    }

    #[test]
    fn native_same_id_keeps_distinct_source_identity() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let state = temp.path().join("state");
        for project in ["one", "two"] {
            let dir = home.join(".claude/projects").join(project);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("same-id.jsonl"),
                b"{\"type\":\"user\",\"message\":{\"content\":\"hello\"}}\n",
            )
            .unwrap();
        }
        let targets: Vec<_> = list_in(&state, &home)
            .unwrap()
            .into_iter()
            .filter(|target| target.engine == "claude")
            .collect();
        assert_eq!(targets.len(), 2);
        assert_ne!(targets[0].id, targets[1].id);
        for target in targets {
            let inspection = inspect_in(&state, &home, &target.id).unwrap();
            assert_eq!(inspection.items[0].source, target.source.unwrap());
        }
    }

    #[test]
    fn agy_visible_fields_exclude_private_reasoning() {
        let user = field(19, &field(2, b"user instruction"));
        assert_eq!(
            decode_agy_step(14, &user),
            vec![ConversationEvent::UserMessage {
                text: "user instruction".into()
            }]
        );
        let mut assistant = field(1, b"visible answer");
        assistant.extend(field(3, b"private reasoning"));
        assert_eq!(
            decode_agy_step(15, &field(20, &assistant)),
            vec![ConversationEvent::MessageChunk {
                text: "visible answer".into()
            }]
        );
    }

    #[test]
    fn agy_tool_args_and_result_use_common_event_pair() {
        let mut tool = Vec::new();
        for (key, value) in [
            ("ServerName", "demo"),
            ("ToolName", "read"),
            ("Arguments", "{\"path\":\"a\"}"),
        ] {
            let mut entry = field(1, key.as_bytes());
            entry.extend(field(2, value.as_bytes()));
            tool.extend(field(1, &entry));
        }
        tool.extend(field(2, &field(1, b"log output")));
        let events = decode_agy_step(132, &field(140, &tool));
        assert!(
            matches!(events.first(), Some(ConversationEvent::ToolCall { name, .. }) if name == "demo/read")
        );
        assert!(
            matches!(events.get(1), Some(ConversationEvent::ToolCallUpdate { content, .. }) if content == "log output")
        );
    }

    #[test]
    fn known_secrets_are_masked_in_nested_text() {
        let text = "authorization: Bearer abcdef1234567890\napi_key=sk-abcdefghijklmnopqrstuvwxyz";
        let masked = mask_known_secrets(text);
        assert!(!masked.contains("abcdef1234567890"));
        assert!(!masked.contains("sk-abcdefghijklmnopqrstuvwxyz"));
        assert!(masked.contains("[REDACTED]"));
        let json =
            mask_known_secrets(r#"{"password":"hunterhunter","api_key":"abcdefgh12345678"}"#);
        assert!(!json.contains("hunterhunter"));
        assert!(!json.contains("abcdefgh12345678"));
        let result =
            mask_result(r#"{"token":"plainvalue123456789","private_key":"secretmaterial"}"#);
        assert!(!result.contains("plainvalue123456789"));
        assert!(!result.contains("secretmaterial"));
        let key = mask_result(r#"{"ghp_abcdefghijklmnop":1}"#);
        assert!(!key.contains("ghp_abcdefghijklmnop"));
    }

    #[test]
    fn agy_snapshot_stays_fixed_on_append_and_rejects_rewritten_history() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("record.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, step_payload BLOB NOT NULL); CREATE TABLE trajectory_meta (trajectory_id TEXT, cascade_id TEXT);").unwrap();
        db.execute(
            "INSERT INTO trajectory_meta VALUES ('run-1','conversation-1')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO steps VALUES (1,14,?1)",
            [field(19, &field(2, b"first"))],
        )
        .unwrap();
        db.execute(
            "INSERT INTO steps VALUES (2,15,?1)",
            [field(20, &field(1, b"answer"))],
        )
        .unwrap();

        let inspection = inspect_agy_in(&path, "conversation-1").unwrap();
        assert!(inspection.items.iter().any(|i| i.events
            == vec![ConversationEvent::MessageChunk {
                text: "answer".into()
            }]));
        db.execute(
            "INSERT INTO steps VALUES (3,14,?1)",
            [field(19, &field(2, b"newer"))],
        )
        .unwrap();
        let page = read_agy_in(&path, &inspection.snapshot, 10).unwrap();
        assert!(
            !page.items.iter().any(|i| i.position == 3),
            "追記は snapshot に入らない"
        );

        db.execute(
            "UPDATE steps SET step_payload=?1 WHERE idx=1",
            [field(19, &field(2, b"changed"))],
        )
        .unwrap();
        assert!(
            read_agy_in(&path, &inspection.snapshot, 10)
                .unwrap_err()
                .contains("snapshot_invalid")
        );
    }

    #[test]
    fn agy_snapshot_rejects_different_conversation() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("record.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, step_payload BLOB NOT NULL); CREATE TABLE trajectory_meta (trajectory_id TEXT, cascade_id TEXT);").unwrap();
        db.execute(
            "INSERT INTO trajectory_meta VALUES ('run-1','conversation-1')",
            [],
        )
        .unwrap();
        assert!(
            inspect_agy_in(&path, "conversation-2")
                .unwrap_err()
                .contains("identity")
        );
    }

    #[test]
    fn agy_inspect_reads_uncheckpointed_wal_steps() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("active.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, step_payload BLOB NOT NULL); CREATE TABLE trajectory_meta (cascade_id TEXT); INSERT INTO trajectory_meta VALUES ('conversation-1');").unwrap();
        db.execute(
            "INSERT INTO steps VALUES (1,14,?1)",
            [field(19, &field(2, b"in WAL"))],
        )
        .unwrap();
        let inspection = inspect_agy_in(&path, "conversation-1").unwrap();
        assert!(inspection.items.iter().any(|item| item.events
            == vec![ConversationEvent::UserMessage {
                text: "in WAL".into()
            }]));
    }

    #[test]
    fn agy_inspect_reads_stopped_wal_without_sidecars() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("stopped.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, step_payload BLOB NOT NULL); CREATE TABLE trajectory_meta (cascade_id TEXT); INSERT INTO trajectory_meta VALUES ('conversation-1');").unwrap();
        db.execute(
            "INSERT INTO steps VALUES (1,14,?1)",
            [field(19, &field(2, b"saved"))],
        )
        .unwrap();
        db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").unwrap();
        drop(db);
        for sidecar in [path.with_extension("db-wal"), path.with_extension("db-shm")] {
            if sidecar.exists() {
                std::fs::remove_file(sidecar).unwrap();
            }
        }
        assert!(!path.with_extension("db-wal").exists());
        let inspection = inspect_agy_in(&path, "conversation-1").unwrap();
        assert!(inspection.items.iter().any(|item| item.events
            == vec![ConversationEvent::UserMessage {
                text: "saved".into()
            }]));
        assert!(
            !path.with_extension("db-wal").exists(),
            "観測で sidecar を作らない"
        );
    }

    #[test]
    fn agy_rejects_oversized_step_before_reading_blob() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("large.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, step_payload BLOB NOT NULL); CREATE TABLE trajectory_meta (cascade_id TEXT); INSERT INTO trajectory_meta VALUES ('conversation-1');").unwrap();
        db.execute(
            "INSERT INTO steps VALUES (1,14,?1)",
            [vec![0u8; 1024 * 1024 + 1]],
        )
        .unwrap();
        assert!(
            inspect_agy_in(&path, "conversation-1")
                .unwrap_err()
                .contains("record_too_large")
        );
    }

    #[test]
    fn agy_uninterpreted_steps_remain_visible_as_coverage() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("unknown.db");
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, step_payload BLOB NOT NULL); CREATE TABLE trajectory_meta (cascade_id TEXT); INSERT INTO trajectory_meta VALUES ('conversation-1');").unwrap();
        db.execute(
            "INSERT INTO steps VALUES (1,23,?1)",
            [b"private".as_slice()],
        )
        .unwrap();
        let inspection = inspect_agy_in(&path, "conversation-1").unwrap();
        assert_eq!(inspection.items.len(), 1);
        assert!(inspection.items[0].content_unavailable);
        assert!(inspection.items[0].events.is_empty());
        assert!(inspection.coverage[0].contains("1 step"));
    }

    #[test]
    fn target_registry_is_read_without_spawning_and_cursor_rejects_reassignment() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let home = tmp.path().join("home");
        let registry = state.join("conversation_sessions");
        std::fs::create_dir_all(&registry).unwrap();
        let path = registry.join("creo-ui__lead.json");
        let write_registry = |conversation: &str| {
            std::fs::write(&path, format!(
            r#"{{"root":1,"focused":1,"next":2,"sessions":[{{"key":1,"agent":"agy","mode":"gui","conversation":"{conversation}"}}]}}"#
        )).unwrap()
        };
        write_registry("conversation-1");
        let source = home.join(".gemini/antigravity-cli/conversations/conversation-1.db");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        let db = rusqlite::Connection::open(&source).unwrap();
        db.execute_batch("CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, step_payload BLOB NOT NULL); CREATE TABLE trajectory_meta (trajectory_id TEXT, cascade_id TEXT);").unwrap();
        db.execute(
            "INSERT INTO trajectory_meta VALUES ('run-1','conversation-1')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO steps VALUES (1,14,?1)",
            [field(19, &field(2, b"instruction"))],
        )
        .unwrap();

        let targets = list_in(&state, &home).unwrap();
        let target = targets
            .iter()
            .find(|target| target.repo == "creo-ui")
            .unwrap();
        assert_eq!(target.availability, "readable");
        let inspection = inspect_in(&state, &home, &target.id).unwrap();
        assert!(inspection.items.iter().any(|i| i.position == 1));
        write_registry("conversation-2");
        assert!(
            read_in(&state, &home, &inspection.snapshot, 10)
                .unwrap_err()
                .contains("snapshot_invalid")
        );
    }

    #[test]
    fn large_tool_log_is_bounded_and_marked() {
        let (events, truncated) = bounded_events(
            7,
            vec![ConversationEvent::ToolCallUpdate {
                tool_use_id: "agy-tool".into(),
                content: "あ".repeat(10_000),
                is_error: false,
            }],
        );
        assert!(truncated);
        assert!(
            matches!(&events[0], ConversationEvent::ToolCallUpdate { tool_use_id, content, .. }
            if tool_use_id == "agy:7" && content.len() < 8300 && content.contains("[TRUNCATED"))
        );
    }

    #[test]
    fn large_tool_input_masks_sensitive_key_before_clipping() {
        let input =
            serde_json::json!({"my_token":"plainvalue123456789", "padding":"x".repeat(9000)});
        let (events, truncated) = bounded_events(
            1,
            vec![ConversationEvent::ToolCall {
                id: "call".into(),
                name: "demo".into(),
                input,
            }],
        );
        assert!(truncated);
        let rendered = serde_json::to_string(&events).unwrap();
        assert!(!rendered.contains("plainvalue123456789"));
        assert!(rendered.contains("[REDACTED]"));
    }

    #[test]
    fn observation_projects_session_id_and_address_and_inspects_by_handle_in_lane_or_session() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let home = tmp.path().join("home");
        let registry = state.join("conversation_sessions");
        std::fs::create_dir_all(&registry).unwrap();
        std::fs::write(
            registry.join("vantage-point__sub-x.json"),
            r#"{"root":1,"focused":2,"next":3,"sessions":[
                {"id":"ses_1Ci5sYuD1iE3dmBy88Mmia","key":1,"agent":"claude","mode":"gui","conversation":"conv-root"},
                {"id":"ses_1CXK2Q8WPAUUueD7jdRJCt","key":2,"agent":"agy","mode":"gui","conversation":"conv-agy-2"}
            ]}"#,
        )
        .unwrap();

        let source = home.join(".gemini/antigravity-cli/conversations/conv-agy-2.db");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        let db = rusqlite::Connection::open(&source).unwrap();
        db.execute_batch(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER NOT NULL, step_payload BLOB NOT NULL); \
             CREATE TABLE trajectory_meta (trajectory_id TEXT, cascade_id TEXT);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO trajectory_meta VALUES ('run-2','conv-agy-2')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO steps VALUES (1,14,?1)",
            [field(19, &field(2, b"hello from non-root agy"))],
        )
        .unwrap();

        let targets = list_in(&state, &home).unwrap();
        let agy_target = targets
            .iter()
            .find(|t| t.repo == "vantage-point" && t.session == 2)
            .unwrap();
        assert_eq!(
            agy_target.session_id.as_deref(),
            Some("ses_1CXK2Q8WPAUUueD7jdRJCt")
        );
        assert_eq!(agy_target.address.as_deref(), Some("agy@JCt"));

        // target / lane / session いずれに `agy@JCt`（3文字）、`agy@jdRJCt`（6文字）、または `ses_...` を渡しても inspect & read できる
        for (t, l, s) in [
            (Some("agy@JCt"), None, None),
            (None, Some("agy@JCt"), None),
            (None, Some("agy@jdRJCt"), None),
            (None, None, Some("ses_1CXK2Q8WPAUUueD7jdRJCt")),
            (None, Some("vantage-point/lane/sub-x"), Some("agy@JCt")),
        ] {
            let inspection = inspect_query_in(&state, &home, t, l, s).unwrap();
            assert_eq!(inspection.items.len(), 1);
            let page = read_in(&state, &home, &inspection.snapshot, 10).unwrap();
            assert_eq!(page.items.len(), 1);
        }

        // lane と session ハンドルの不一致はエラー
        assert!(
            inspect_query_in(
                &state,
                &home,
                None,
                Some("other-repo/lead"),
                Some("agy@JCt")
            )
            .is_err()
        );

        // `__lead.json` と移行前の `__root.json` 残骸が併存していても `__lead.json` だけが選ばれ衝突しない
        std::fs::write(
            registry.join("vantage-point__lead.json"),
            r#"{"root":1,"focused":1,"next":2,"sessions":[
                {"id":"ses_1CXK2Q8WPAUUueD7jdRJCt","key":1,"agent":"agy","mode":"gui","conversation":"conv-agy-2"}
            ]}"#,
        )
        .unwrap();
        std::fs::write(
            registry.join("vantage-point__root.json"),
            r#"{"root":1,"focused":1,"next":2,"sessions":[
                {"id":"ses_1CXK2Q8WPAUUueD7jdRJCt","key":1,"agent":"agy","mode":"gui","conversation":"conv-stale"}
            ]}"#,
        )
        .unwrap();
        let lead_insp =
            inspect_query_in(&state, &home, None, Some("vantage-point/lead"), None).unwrap();
        assert_eq!(lead_insp.items.len(), 1);

        // 未移行で `legacy__root.json` のみが存在し `root: 2` の repo でも `legacy/lead` で root(#2) を引く
        std::fs::write(
            registry.join("legacy-repo__root.json"),
            r#"{"root":2,"focused":1,"next":3,"sessions":[
                {"id":"ses_1Ci5sYuD1iE3dmBy88Mmia","key":1,"agent":"claude","mode":"gui","conversation":"missing"},
                {"id":"ses_1Ci5sb4aPCk94yGqiK5os9","key":2,"agent":"agy","mode":"gui","conversation":"conv-agy-2"}
            ]}"#,
        )
        .unwrap();
        let legacy_insp =
            inspect_query_in(&state, &home, None, Some("legacy-repo/lead"), None).unwrap();
        assert_eq!(legacy_insp.items.len(), 1);
    }
}
