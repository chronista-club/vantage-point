use anyhow::{Result, bail};

use crate::commands::process_client::{
    daemon_repo_request_blocking, resolve_repo_path_from_target,
};
use crate::config::Config;

pub(crate) fn repo_path_for_lane(lane: &str, config: &Config) -> Result<String> {
    let repo = lane
        .split('/')
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "lane address が不正: '{}' — '<repo>/main' か '<repo>/<name>' を指定",
                lane
            )
        })?;
    resolve_repo_path_from_target(Some(repo), config)
}

pub fn capture(lane: &str, session: Option<u32>, config: &Config) -> Result<()> {
    let path = repo_path_for_lane(lane, config)?;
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

pub fn slot_close(lane: &str, session: u32, config: &Config) -> Result<()> {
    let path = repo_path_for_lane(lane, config)?;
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

pub fn nudge(lane: &str, session: Option<u32>, text: &str, config: &Config) -> Result<()> {
    let path = repo_path_for_lane(lane, config)?;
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

pub fn rename(
    title: Option<&str>,
    clear: bool,
    lane_override: Option<&str>,
    session_override: Option<u32>,
    config: &Config,
) -> Result<()> {
    let title = rename_title(title, clear)?;
    let (lane, from_env) = match lane_override {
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
    // 自分の lane を対象にしたときだけ自分の session（`VP_SESSION_KEY`）を使う。`--lane` で別の lane を
    // 指したときに自分の番号を持ち込まない。どちらも無ければ daemon が focused に倒す。
    let session = session_override.or_else(|| {
        from_env
            .then(|| std::env::var("VP_SESSION_KEY").ok())
            .flatten()
            .and_then(|s| s.parse().ok())
    });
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

#[cfg(test)]
mod tests {
    use super::rename_title;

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
}
