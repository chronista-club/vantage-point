use std::path::Path;

use anyhow::{Result, bail};

use crate::commands::process_client::{
    daemon_repo_request_blocking, resolve_repo_path_from_target,
};
use crate::config::Config;
use crate::lane::session_registry::{
    SessionHandle, SessionKey, known_repos_from_config, resolve_handle_in,
};

pub(crate) fn repo_path_for_lane(lane: &str, config: &Config) -> Result<String> {
    let repo = lane
        .split('/')
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "lane address が不正: '{}' — '<repo>/lead' か '<repo>/<name>' を指定",
                lane
            )
        })?;
    resolve_repo_path_from_target(Some(repo), config)
}

enum ParsedSessionArg<'a> {
    None,
    Key(u32),
    Handle(SessionHandle, &'a str),
}

fn parse_session_arg(raw: Option<&str>) -> Result<ParsedSessionArg<'_>> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(ParsedSessionArg::None);
    };
    if let Some(handle) = SessionHandle::parse(trimmed) {
        return Ok(ParsedSessionArg::Handle(handle, trimmed));
    }
    if let Ok(key) = trimmed.parse::<u32>()
        && key >= 1
    {
        return Ok(ParsedSessionArg::Key(key));
    }
    bail!(
        "不正な --session 指定です: '{}' — 数値 key（1 以上）、`<agent>@<3文字>`、または `ses_...` を指定してください",
        trimmed
    )
}

pub(crate) fn resolve_lane_and_session_in(
    base: &Path,
    known_repos: &[String],
    lane_arg: Option<&str>,
    session_arg: Option<&str>,
    require_session: bool,
) -> Result<(String, Option<u32>)> {
    let lane_trimmed = lane_arg.map(str::trim).filter(|s| !s.is_empty());
    let parsed_session = parse_session_arg(session_arg)?;

    if let Some(l) = lane_trimmed {
        if let Some(lane_handle) = SessionHandle::parse(l) {
            let resolved = resolve_handle_in(base, known_repos, &lane_handle)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            match parsed_session {
                ParsedSessionArg::None => {
                    return Ok((resolved.lane.canonical(), Some(resolved.session_key)));
                }
                ParsedSessionArg::Key(k) => {
                    if k != resolved.session_key {
                        bail!(
                            "指定されたセッション '{}' (#{}) と --session {} が一致しません",
                            l,
                            resolved.session_key,
                            k
                        );
                    }
                    return Ok((resolved.lane.canonical(), Some(k)));
                }
                ParsedSessionArg::Handle(sh, s_raw) => {
                    let resolved_s = resolve_handle_in(base, known_repos, &sh)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    if resolved_s.lane != resolved.lane
                        || resolved_s.session_key != resolved.session_key
                    {
                        bail!(
                            "指定されたセッション '{}' ({}#{}) と --session '{}' ({}#{}) が一致しません",
                            l,
                            resolved.lane.canonical(),
                            resolved.session_key,
                            s_raw,
                            resolved_s.lane.canonical(),
                            resolved_s.session_key
                        );
                    }
                    return Ok((resolved.lane.canonical(), Some(resolved.session_key)));
                }
            }
        }

        match parsed_session {
            ParsedSessionArg::None => {
                if require_session {
                    bail!(
                        "--session が必要です（数値 key、`<agent>@<3文字>`、または `ses_...` を指定してください）"
                    );
                }
                Ok((l.to_string(), None))
            }
            ParsedSessionArg::Key(k) => Ok((l.to_string(), Some(k))),
            ParsedSessionArg::Handle(sh, s_raw) => {
                let resolved = resolve_handle_in(base, known_repos, &sh)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                let explicit_lane = crate::repo::lane::parse_address(l).ok_or_else(|| {
                    anyhow::anyhow!(
                        "lane address が不正: '{}' — '<repo>/lead' か '<repo>/<name>' を指定",
                        l
                    )
                })?;
                if explicit_lane != resolved.lane {
                    bail!(
                        "指定された lane ({}) と --session '{}' の解決先 ({}) が一致しません",
                        explicit_lane.canonical(),
                        s_raw,
                        resolved.lane.canonical()
                    );
                }
                Ok((resolved.lane.canonical(), Some(resolved.session_key)))
            }
        }
    } else {
        match parsed_session {
            ParsedSessionArg::Handle(sh, _) => {
                let resolved = resolve_handle_in(base, known_repos, &sh)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                Ok((resolved.lane.canonical(), Some(resolved.session_key)))
            }
            ParsedSessionArg::Key(k) => bail!(
                "数値の --session {k} には lane の指定が必要です（lane 省略時は `<agent>@<3文字>` または `ses_...` を使ってください）"
            ),
            ParsedSessionArg::None => bail!(
                "対象 lane（`<repo>/<lane>`）または個体セッション（`--session <agent>@<3文字>` / `ses_...`）を指定してください"
            ),
        }
    }
}

pub(crate) fn resolve_lane_and_session(
    lane_arg: Option<&str>,
    session_arg: Option<&str>,
    require_session: bool,
    config: &Config,
) -> Result<(String, Option<u32>)> {
    let known = known_repos_from_config(config);
    resolve_lane_and_session_in(
        &crate::config::vp_state_dir(),
        &known,
        lane_arg,
        session_arg,
        require_session,
    )
}

pub fn capture(lane: Option<&str>, session: Option<&str>, config: &Config) -> Result<()> {
    let (lane, session) = resolve_lane_and_session(lane, session, false, config)?;
    let path = repo_path_for_lane(&lane, config)?;
    let resp = daemon_repo_request_blocking(
        crate::cli::daemon_port(),
        &path,
        "lane_capture",
        serde_json::json!({ "lane": lane, "session": session }),
    )?;
    // slot が 2 枚以上ある lane では「今どれを読んだか」が判らないと誤読するので、
    // 明示指定時 / 複数枚時だけ 1 行の見出しを stderr に出す（stdout は grid のみ = pipe 安全）。
    let slots: Vec<u64> = resp
        .get("slots")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(serde_json::Value::as_u64).collect())
        .unwrap_or_default();
    if session.is_some() || slots.len() > 1 {
        eprintln!(
            "[vp lane capture] {lane} session={} (slots: {slots:?})",
            session
                .map(|s| s.to_string())
                .unwrap_or_else(|| "root".into())
        );
    }
    match resp.get("content").and_then(|v| v.as_str()) {
        Some(content) => {
            println!("{}", content);
            Ok(())
        }
        None => bail!("lane_capture 応答に content がありません: {}", resp),
    }
}

pub fn slots(lane: &str, config: &Config) -> Result<()> {
    let path = repo_path_for_lane(lane, config)?;
    let resp = daemon_repo_request_blocking(
        crate::cli::daemon_port(),
        &path,
        "lane_slots",
        serde_json::json!({ "lane": lane }),
    )?;
    let slots = resp
        .get("slots")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    println!("{lane}: {} slot", slots.len());
    if slots.is_empty() {
        println!("  (console 未配線 — chat mode の lane / spawn 失敗した lane は 0 枚が正常)");
        return Ok(());
    }
    println!(
        "  {:>7}  {:>7}  {:<6}  {:<5}  ATTACHED",
        "SESSION", "PID", "STATE", "ROOT"
    );
    for s in &slots {
        let get_u64 = |k: &str| s.get(k).and_then(serde_json::Value::as_u64).unwrap_or(0);
        let get_bool = |k: &str| s.get(k).and_then(serde_json::Value::as_bool) == Some(true);
        println!(
            "  {:>7}  {:>7}  {:<6}  {:<5}  {}",
            get_u64("session"),
            get_u64("pid"),
            if get_bool("alive") { "alive" } else { "dead" },
            if get_bool("root") { "root" } else { "-" },
            if get_bool("attached") { "yes" } else { "no" },
        );
    }
    Ok(())
}

pub fn slot_new(lane: &str, agent: Option<&str>, config: &Config) -> Result<()> {
    let path = repo_path_for_lane(lane, config)?;
    let resp = daemon_repo_request_blocking(
        crate::cli::daemon_port(),
        &path,
        "lane_slot_new",
        serde_json::json!({ "lane": lane, "agent": agent }),
    )?;
    let get_u64 = |k: &str| resp.get(k).and_then(serde_json::Value::as_u64);
    let Some(session) = get_u64("session") else {
        bail!("lane_slot_new 応答が不正です: {}", resp);
    };
    // spawn が失敗しても session の意図は残るため、PID 不在だけでは作成失敗にしない。
    let pid = match get_u64("pid") {
        Some(pid) => format!("pid={pid}"),
        None => "pid=未起動（次の契機で再試行）".to_string(),
    };
    println!(
        "[vp lane slot-new] {lane}: session={session} {pid}（この lane の console {} 枚）",
        get_u64("count").unwrap_or(0)
    );
    println!("  読む: vp lane capture {lane} --session {session}");
    Ok(())
}

pub fn slot_close(lane: Option<&str>, session: Option<&str>, config: &Config) -> Result<()> {
    let (lane, session_opt) = resolve_lane_and_session(lane, session, true, config)?;
    let session = session_opt.expect("require_session guarantees Some");
    let path = repo_path_for_lane(&lane, config)?;
    let resp = daemon_repo_request_blocking(
        crate::cli::daemon_port(),
        &path,
        "conversation_session_remove",
        serde_json::json!({ "lane": lane, "session": session }),
    )?;
    if resp.get("status").and_then(serde_json::Value::as_str) == Some("absent") {
        println!("[vp lane slot-close] {lane}: session={session} は既に無い（変化なし）");
        return Ok(());
    }
    let focused = resp
        .get("focused")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    println!("[vp lane slot-close] {lane}: session={session} を閉じた（focused={focused}）");
    Ok(())
}

pub fn nudge(lane: Option<&str>, session: Option<&str>, text: &str, config: &Config) -> Result<()> {
    let (lane, session) = resolve_lane_and_session(lane, session, false, config)?;
    let path = repo_path_for_lane(&lane, config)?;
    daemon_repo_request_blocking(
        crate::cli::daemon_port(),
        &path,
        "lane_nudge",
        serde_json::json!({ "lane": lane, "text": text, "session": session }),
    )?;
    match session {
        Some(s) => println!("[vp lane nudge] sent → {lane} (session={s})"),
        None => println!("[vp lane nudge] sent → {lane}"),
    }
    Ok(())
}

/// `vp lane rename` の引数から送る title を決める（data → data）。
/// `Ok(None)` は解除（`--clear` または空文字）。どちらも無い誤呼び出しは Err。
fn rename_title(title: Option<&str>, clear: bool) -> Result<Option<&str>> {
    match (title, clear) {
        (Some(_), true) => bail!("vp lane rename: TITLE と --clear は同時に指定できません"),
        (None, true) => Ok(None),
        (Some(t), false) if t.trim().is_empty() => Ok(None),
        (Some(t), false) => Ok(Some(t)),
        (None, false) => bail!(
            "vp lane rename: 新しい名前を指定してください（例: `vp lane rename \"設計の相談\"`）。既定名に戻すなら `--clear`"
        ),
    }
}

/// rename の対象（lane, session）を決める。自分の lane なら自分の session（`VP_SESSION_KEY`）、
/// `--lane` で別の lane を指した時は自分の番号を持ち込まない（daemon が focused に倒す）。
fn resolve_rename_target(
    lane_override: Option<&str>,
    session_override: Option<&str>,
    config: &Config,
) -> Result<(String, Option<SessionKey>)> {
    let has_handle = lane_override.is_some_and(|l| SessionHandle::parse(l).is_some())
        || session_override.is_some_and(|s| SessionHandle::parse(s).is_some());
    if has_handle {
        return resolve_lane_and_session(lane_override, session_override, false, config);
    }
    let explicit_session = match parse_session_arg(session_override)? {
        ParsedSessionArg::None => None,
        ParsedSessionArg::Key(k) => Some(k),
        ParsedSessionArg::Handle(_, _) => unreachable!("handled above"),
    };
    let (lane, from_env) = match lane_override.map(str::trim).filter(|s| !s.is_empty()) {
        Some(l) => (l.to_string(), false),
        None => (
            crate::commands::now::lane_addr_from_env().ok_or_else(|| {
                anyhow::anyhow!(
                    "VP_REPO / VP_LANE が未設定です — lane の外からは `vp lane rename --lane <repo>/lead \"...\"` で明示してください"
                )
            })?,
            true,
        ),
    };
    let session = explicit_session.or_else(|| {
        from_env
            .then(|| std::env::var("VP_SESSION_KEY").ok())
            .flatten()
            .and_then(|s| s.parse().ok())
    });
    Ok((lane, session))
}

pub fn rename(
    title: Option<&str>,
    clear: bool,
    lane_override: Option<&str>,
    session_override: Option<&str>,
    config: &Config,
) -> Result<()> {
    let title = rename_title(title, clear)?;
    let (lane, session) = resolve_rename_target(lane_override, session_override, config)?;
    let path = repo_path_for_lane(&lane, config)?;
    let resp = daemon_repo_request_blocking(
        crate::cli::daemon_port(),
        &path,
        "session_set_title",
        serde_json::json!({ "lane": lane, "session": session, "title": title }),
    )?;
    let session = resp
        .get("session")
        .and_then(serde_json::Value::as_u64)
        .map(|s| format!("#{s}"))
        .unwrap_or_default();
    match resp.get("title").and_then(serde_json::Value::as_str) {
        Some(t) => println!("[vp lane rename] {lane}{session} → {t}"),
        None => println!("[vp lane rename] {lane}{session} → 既定名に戻した"),
    }
    Ok(())
}

/// `vp lane rename --auto` の指定。
#[derive(Debug, Clone, Default)]
pub struct AutoRenameOptions<'a> {
    pub force: bool,
    pub dry_run: bool,
    /// `session:title` Chain の phase から呼ぶ時の stage（collect / infer / apply）。
    pub stage: Option<&'a str>,
    /// `session:title` Chain の Phase 3 が前段で得た候補をそのまま適用する時の文字列。
    pub proposed: Option<&'a str>,
}

fn normalize_lane_path(path: &Path) -> String {
    let raw = Config::normalize_path(path).replace('\\', "/");
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// `VP_REPO` / `VP_LANE` が無い環境（R-Peek `Chains` の隔離 worker や通常の端末）で、
/// カレントディレクトリから `<repo>/lead` または `<repo>/lane/<slug>` を解決する（calculation）。
fn infer_lane_from_cwd(cwd: &Path, config: &Config) -> Option<String> {
    let normalized = normalize_lane_path(cwd);
    let world_norm = normalize_lane_path(Path::new(&crate::resolve::world_dir()));
    if normalized == world_norm || normalized.starts_with(&format!("{world_norm}/")) {
        return Some(format!(
            "{}/{}",
            crate::resolve::WORLD_REPO_NAME,
            vp_paths::ROOT_LANE_NAME
        ));
    }
    if let Some((repo_root_str, rest)) = normalized.split_once("/.vp/lanes/") {
        let slug = rest.split('/').next().filter(|s| !s.is_empty())?;
        let repo_root_norm = normalize_lane_path(Path::new(repo_root_str));
        let repo_name = config
            .repos
            .iter()
            .find(|r| normalize_lane_path(Path::new(&r.path)) == repo_root_norm)
            .map(|r| r.name.clone())
            .or_else(|| {
                Path::new(&repo_root_norm)
                    .file_name()?
                    .to_str()
                    .map(str::to_string)
            })?;
        return Some(format!("{repo_name}/lane/{slug}"));
    }
    let matched = config
        .repos
        .iter()
        .filter_map(|r| {
            let repo_norm = normalize_lane_path(Path::new(&r.path));
            let matches =
                normalized == repo_norm || normalized.starts_with(&format!("{repo_norm}/"));
            matches.then_some((repo_norm.len(), &r.name))
        })
        .max_by_key(|(len, _)| *len)?;
    Some(format!("{}/{}", matched.1, vp_paths::ROOT_LANE_NAME))
}

/// `session_auto_title` へ送る payload（calculation）。
fn auto_rename_payload(
    lane: &str,
    session: Option<SessionKey>,
    opts: &AutoRenameOptions<'_>,
) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "lane": lane,
        "session": session,
        "force": opts.force,
        "dry_run": opts.dry_run,
    });
    if let Some(stage) = opts.stage.map(str::trim).filter(|s| !s.is_empty()) {
        payload["stage"] = serde_json::json!(stage);
    }
    if let Some(proposed) = opts.proposed.map(str::trim).filter(|s| !s.is_empty()) {
        payload["proposed"] = serde_json::json!(proposed);
    }
    payload
}

/// 応答を 1 行にする（calculation）。
fn format_auto_rename(lane: &str, resp: &serde_json::Value) -> String {
    let session = resp
        .get("session")
        .and_then(serde_json::Value::as_u64)
        .map(|s| format!("#{s}"))
        .unwrap_or_default();
    if resp.get("stage").and_then(serde_json::Value::as_str) == Some("collect") {
        let chars = resp
            .get("context_chars")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let source = resp
            .get("source")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("?");
        return format!("[vp lane rename --auto] {lane}{session}: 文脈 {chars} 文字（{source}）");
    }
    let title = resp
        .get("title")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("?");
    let line = if resp.get("applied").and_then(serde_json::Value::as_bool) == Some(true) {
        format!("[vp lane rename --auto] {lane}{session} → {title}")
    } else {
        format!("[vp lane rename --auto] {lane}{session} 候補: {title}（保存していません）")
    };
    // 送信先は別の行に出す（1 行目は Chain が候補の抽出に使う）。
    match resp
        .get("brain")
        .and_then(serde_json::Value::as_str)
        .and_then(vp_bokka::SessionNamingBrain::parse)
    {
        Some(brain) if brain.is_cloud() => format!(
            "{line}\n外部送信あり: 頭脳 {} に会話の断片を送りました",
            brain.id()
        ),
        _ => line,
    }
}

/// 歩荷くんの頭脳（既定はローカル SLM）に今の会話から日本語タイトルを付けさせる。
/// 既定は Manual を守る。`--force` の時だけ手動の名前も上書きする。
pub fn rename_auto(
    lane_override: Option<&str>,
    session_override: Option<&str>,
    opts: &AutoRenameOptions<'_>,
    config: &Config,
) -> Result<()> {
    let inferred =
        if lane_override.is_none() && crate::commands::now::lane_addr_from_env().is_none() {
            std::env::current_dir()
                .ok()
                .and_then(|cwd| infer_lane_from_cwd(&cwd, config))
        } else {
            None
        };
    let effective_lane = lane_override.or(inferred.as_deref());
    let (lane, session) = resolve_rename_target(effective_lane, session_override, config)?;
    let path = repo_path_for_lane(&lane, config)?;
    let resp = daemon_repo_request_blocking(
        crate::cli::daemon_port(),
        &path,
        "session_auto_title",
        auto_rename_payload(&lane, session, opts),
    )?;
    println!("{}", format_auto_rename(&lane, &resp));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::config::{Config, RepoConfig};

    use super::{
        AutoRenameOptions, auto_rename_payload, format_auto_rename, infer_lane_from_cwd,
        rename_title, resolve_lane_and_session_in,
    };

    #[test]
    fn infer_lane_from_cwd_resolves_worktree_and_repo_root() {
        let mut cfg = Config::default();
        cfg.repos.push(RepoConfig {
            name: "vantage-point".into(),
            path: "/repos/vantage-point".into(),
            enabled: true,
            atlas: Default::default(),
        });
        assert_eq!(
            infer_lane_from_cwd(Path::new("/repos/vantage-point"), &cfg).as_deref(),
            Some("vantage-point/lead")
        );
        assert_eq!(
            infer_lane_from_cwd(
                Path::new("/repos/vantage-point/.vp/lanes/bokka-resident-title/crates"),
                &cfg
            )
            .as_deref(),
            Some("vantage-point/lane/bokka-resident-title")
        );
        // vp repos rename でディレクトリ名と異なる登録名 + 末尾スラッシュ付きパスでも解決できること
        let mut renamed_cfg = Config::default();
        renamed_cfg.repos.push(RepoConfig {
            name: "vp-custom".into(),
            path: "/repos/vantage-point/".into(),
            enabled: true,
            atlas: Default::default(),
        });
        assert_eq!(
            infer_lane_from_cwd(Path::new("/repos/vantage-point/crates"), &renamed_cfg).as_deref(),
            Some("vp-custom/lead")
        );
        assert_eq!(
            infer_lane_from_cwd(
                Path::new("/repos/vantage-point/.vp/lanes/sub-a"),
                &renamed_cfg
            )
            .as_deref(),
            Some("vp-custom/lane/sub-a")
        );
        let world_path = crate::resolve::world_dir();
        assert_eq!(
            infer_lane_from_cwd(Path::new(&world_path), &renamed_cfg).as_deref(),
            Some("world/lead")
        );
        assert_eq!(infer_lane_from_cwd(Path::new("/unrelated/dir"), &cfg), None);
    }

    #[test]
    fn auto_rename_payload_and_output() {
        let p = auto_rename_payload(
            "vp/lane/x",
            Some(2),
            &AutoRenameOptions {
                force: true,
                dry_run: false,
                stage: Some("apply"),
                proposed: Some("常駐推論の設計"),
            },
        );
        assert_eq!(
            p,
            serde_json::json!({
                "lane": "vp/lane/x",
                "session": 2,
                "force": true,
                "dry_run": false,
                "stage": "apply",
                "proposed": "常駐推論の設計"
            })
        );
        let p = auto_rename_payload("vp/lead", None, &AutoRenameOptions::default());
        assert!(p.get("stage").is_none());
        assert_eq!(p["force"], false);

        assert_eq!(
            format_auto_rename(
                "vp/lead",
                &serde_json::json!({"session": 1, "title": "常駐推論", "applied": true})
            ),
            "[vp lane rename --auto] vp/lead#1 → 常駐推論"
        );
        assert!(
            format_auto_rename(
                "vp/lead",
                &serde_json::json!({"session": 1, "title": "候補名", "applied": false})
            )
            .contains("保存していません")
        );
        assert!(
            format_auto_rename(
                "vp/lead",
                &serde_json::json!({"session": 1, "stage": "collect", "context_chars": 120, "source": "transcript:a"})
            )
            .contains("文脈 120 文字")
        );
        let cloud = format_auto_rename(
            "vp/lead",
            &serde_json::json!({"session": 1, "title": "候補名", "applied": false, "brain": "haiku"}),
        );
        assert_eq!(
            cloud,
            "[vp lane rename --auto] vp/lead#1 候補: 候補名（保存していません）\n外部送信あり: 頭脳 haiku に会話の断片を送りました"
        );
        let local = format_auto_rename(
            "vp/lead",
            &serde_json::json!({"session": 1, "title": "候補名", "applied": true, "brain": "local"}),
        );
        assert!(!local.contains("外部送信"), "{local}");
    }
    use crate::lane::session_registry::{
        SessionEntry, SessionId, SessionMode, SessionRegistry, save_in,
    };

    #[test]
    fn rename_title_resolves_set_clear_and_misuse() {
        assert_eq!(rename_title(Some("設計"), false).unwrap(), Some("設計"));
        assert_eq!(rename_title(Some("  "), false).unwrap(), None);
        assert_eq!(rename_title(Some(""), false).unwrap(), None);
        assert_eq!(rename_title(None, true).unwrap(), None);
        let err = rename_title(None, false).unwrap_err().to_string();
        assert!(err.contains("--clear"), "誤呼び出しの案内: {err}");
        assert!(rename_title(Some("x"), true).is_err());
    }

    #[test]
    fn resolve_lane_and_session_supports_handle_without_lane_and_validates_lane_mismatch() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let known = vec!["anycreative.tech".to_string(), "vantage-point".to_string()];
        save_in(
            base,
            "vantage-point",
            "sub-x",
            &SessionRegistry {
                focused: 2,
                root: 1,
                next: 3,
                sessions: vec![
                    SessionEntry {
                        id: SessionId::from("ses_1Ci5sYuD1iE3dmBy88Mmia"),
                        key: 1,
                        agent: "claude".into(),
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
                        id: SessionId::from("ses_1Ci5sb4aPCk94yGqiK5os9"),
                        key: 2,
                        agent: "agy".into(),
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
            },
        )
        .unwrap();

        // --lane 省略 + --session <agent>@<3文字>
        assert_eq!(
            resolve_lane_and_session_in(base, &known, None, Some("agy@os9"), false).unwrap(),
            ("vantage-point/lane/sub-x".to_string(), Some(2))
        );
        // 位置引数にそのまま <agent>@<3文字> / ses_...
        assert_eq!(
            resolve_lane_and_session_in(
                base,
                &known,
                Some("ses_1Ci5sb4aPCk94yGqiK5os9"),
                None,
                true
            )
            .unwrap(),
            ("vantage-point/lane/sub-x".to_string(), Some(2))
        );
        // --lane と --session が同じ lane を指していれば OK（短縮 `<repo>/<lane>` 表記も正規化比較）
        assert_eq!(
            resolve_lane_and_session_in(
                base,
                &known,
                Some("vantage-point/sub-x"),
                Some("agy@os9"),
                false
            )
            .unwrap(),
            ("vantage-point/lane/sub-x".to_string(), Some(2))
        );
        // --lane と --session の解決先 lane が食い違えばエラー
        let mismatch = resolve_lane_and_session_in(
            base,
            &known,
            Some("anycreative.tech/lead"),
            Some("agy@os9"),
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(mismatch.contains("一致しません"), "mismatch={mismatch}");

        // 従来の数値 --session も維持、lane 省略の数値だけは拒否
        assert_eq!(
            resolve_lane_and_session_in(base, &known, Some("vantage-point/sub-x"), Some("2"), true)
                .unwrap(),
            ("vantage-point/sub-x".to_string(), Some(2))
        );
        assert!(resolve_lane_and_session_in(base, &known, None, Some("2"), false).is_err());
    }
}
