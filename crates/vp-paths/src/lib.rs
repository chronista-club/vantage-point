use std::path::PathBuf;
use std::sync::OnceLock;

pub mod atlas_list;
pub mod kdl_log;
pub mod manifest;
pub mod scratch;
pub mod shell;
pub mod spawn_env;

pub use scratch::{vp_repo_scratch_dir, vp_scratch_dir};

// dev と release が state・port を共有すると衝突するため、profile で namespace を分ける。
pub fn vp_profile() -> Option<&'static str> {
    static PROFILE: OnceLock<Option<String>> = OnceLock::new();
    PROFILE
        .get_or_init(|| match std::env::var("VP_PROFILE") {
            Ok(v) if !v.trim().is_empty() => Some(v.trim().to_string()),
            _ => None,
        })
        .as_deref()
}

pub fn app_dir_name() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| match vp_profile() {
        Some(p) => format!("vp-{p}"),
        None => "vp".to_string(),
    })
}

// process と shortcut の AUMID が違うと、同じ app でも taskbar の pin と grouping が分かれる。
pub fn app_user_model_id() -> &'static str {
    static AUMID: OnceLock<String> = OnceLock::new();
    AUMID.get_or_init(|| match vp_profile() {
        Some(p) => format!("Chronista.VantagePoint.{p}"),
        None => "Chronista.VantagePoint".to_string(),
    })
}

pub const ROOT_LANE_NAME: &str = "lead";

pub const SESSION_ID_PREFIX: &str = "ses_";

/// 個体アドレス `<agent>@<code>` の既定短縮コード文字数（`58^3 = 195,112` 通り）。
pub const SESSION_SHORT_CODE_LEN: usize = 3;

pub const CREO_BASE58_ALPHABET: &[u8; 58] =
    b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// Creo Base58 文字（`0`, `O`, `I`, `l` を除いた 58 文字）か判定する。
#[must_use]
pub const fn is_creo_base58_char(c: char) -> bool {
    matches!(
        c,
        '1'..='9' | 'A'..='H' | 'J'..='N' | 'P'..='Z' | 'a'..='k' | 'm'..='z'
    )
}

/// Creo EntId 互換の 128-bit Base58 エンコード。
/// byte 単位でなく hex 表現の先頭 `0` nibble ごとに `'1'` を前置する。
#[must_use]
pub fn encode_creo_base58_u128(mut value: u128) -> String {
    if value == 0 {
        return (CREO_BASE58_ALPHABET[0] as char).to_string();
    }
    let original = value;
    let mut body: Vec<u8> = Vec::with_capacity(22);
    while value > 0 {
        body.push(CREO_BASE58_ALPHABET[(value % 58) as usize]);
        value /= 58;
    }
    body.reverse();

    let hex = format!("{original:032x}");
    let leading = hex.bytes().take_while(|&c| c == b'0').count();
    let mut out = vec![CREO_BASE58_ALPHABET[0]; leading];
    out.extend_from_slice(&body);
    String::from_utf8(out).expect("base58 output is ASCII")
}

/// Creo Atlas の EntId 接頭辞。
const ATLAS_ID_PREFIX: &str = "atl_";

/// UUID 文字列（ハイフンなし 32 hex、または 8-4-4-4-12。大小文字無視）を `u128` に読む。
fn parse_uuid_u128(s: &str) -> Option<u128> {
    let hex: String = if s.len() == 36 {
        let bytes = s.as_bytes();
        if [8, 13, 18, 23].iter().any(|&i| bytes[i] != b'-') {
            return None;
        }
        s.chars().filter(|c| *c != '-').collect()
    } else {
        s.to_string()
    };
    if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u128::from_str_radix(&hex, 16).ok()
}

/// `u128` を小文字ハイフン区切り（8-4-4-4-12）の UUID 文字列にする。
fn format_uuid_u128(value: u128) -> String {
    let h = format!("{value:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// Creo Atlas ID の標準形（小文字ハイフン区切りの UUID）に正規化する。
/// `atlas:` 接頭辞・`` ` ``・`⟨⟩` を外し、`atl_<Creo Base58>` は復号して UUID にする。
/// どれにも当たらない文字列（名前・slug など）はそのまま返す。
#[must_use]
pub fn canonical_creo_atlas_id(id: &str) -> String {
    let raw = id
        .trim()
        .strip_prefix("atlas:")
        .unwrap_or(id.trim())
        .trim_matches(['`', '⟨', '⟩']);
    if let Some(value) = parse_uuid_u128(raw) {
        return format_uuid_u128(value);
    }
    if let Some(short) = raw.strip_prefix(ATLAS_ID_PREFIX).filter(|s| !s.is_empty()) {
        let decoded = short.bytes().try_fold(0u128, |n, c| {
            let digit = CREO_BASE58_ALPHABET.iter().position(|b| *b == c)? as u128;
            n.checked_mul(58)?.checked_add(digit)
        });
        if let Some(value) = decoded {
            return format_uuid_u128(value);
        }
    }
    raw.to_string()
}

/// 2 つの Atlas ID が同じ Atlas を指すか判定する（表記ゆれは [`canonical_creo_atlas_id`] で吸収）。
#[must_use]
pub fn creo_atlas_id_matches(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    !a.is_empty() && !b.is_empty() && canonical_creo_atlas_id(a) == canonical_creo_atlas_id(b)
}

/// `ses_<21..=22文字のCreo Base58>` 形式として有効か検証する。
#[must_use]
pub fn is_valid_session_entid(s: &str) -> bool {
    s.strip_prefix(SESSION_ID_PREFIX).is_some_and(|body| {
        (21..=22).contains(&body.len()) && body.chars().all(is_creo_base58_char)
    })
}

/// 有効な `ses_...` から末尾 3 文字（[`SESSION_SHORT_CODE_LEN`]）の短縮コードを取り出す（無効な場合は `None`）。
#[must_use]
pub fn session_entid_short_code(s: &str) -> Option<&str> {
    if !is_valid_session_entid(s) {
        return None;
    }
    let body = s.strip_prefix(SESSION_ID_PREFIX)?;
    Some(&body[body.len() - SESSION_SHORT_CODE_LEN..])
}

// 複数世代の予約名が disk に同時に残りうるため、すべて移行対象として保持する。
pub const LEGACY_ROOT_LANE_NAMES: &[&str] = &["conductor", "root", "main"];

pub fn canonical_lane_name(name: &str) -> &str {
    if name.is_empty() || LEGACY_ROOT_LANE_NAMES.contains(&name) {
        ROOT_LANE_NAME
    } else {
        name
    }
}

// 新名が既存なら上書きしない。新しい世代から移さないと、残骸が現役の会話より先に新名を取ってしまう。
pub fn migrate_root_lane_state_files(base: &std::path::Path) -> usize {
    LEGACY_ROOT_LANE_NAMES
        .iter()
        .rev()
        .map(|legacy| migrate_one_legacy_lane_name(base, legacy))
        .sum()
}

fn migrate_one_legacy_lane_name(base: &std::path::Path, legacy: &str) -> usize {
    let legacy_suffix = format!("__{legacy}");
    let mut renamed = 0usize;
    let Ok(zones) = std::fs::read_dir(base) else {
        return 0;
    };
    for zone in zones.flatten() {
        let dir = zone.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&dir) else {
            continue;
        };
        for f in files.flatten() {
            let name = f.file_name();
            let Some(name) = name.to_str() else { continue };
            let (stem, ext) = match name.split_once('.') {
                Some((s, e)) => (s, Some(e)),
                None => (name, None),
            };
            // repo 名自体にも __ が入りうるため、右から分割して lane の session label を取り出す。
            let Some((prefix, rest)) = stem.rsplit_once(&legacy_suffix) else {
                continue;
            };
            let digits_after = |mark: &str| {
                rest.len() > mark.len()
                    && rest.starts_with(mark)
                    && rest[mark.len()..].bytes().all(|b| b.is_ascii_digit())
            };
            if !(rest.is_empty() || digits_after("#") || digits_after("__")) {
                continue;
            }
            let new_name = match ext {
                Some(e) => format!("{prefix}__{ROOT_LANE_NAME}{rest}.{e}"),
                None => format!("{prefix}__{ROOT_LANE_NAME}{rest}"),
            };
            let to = dir.join(&new_name);
            if to.exists() {
                continue;
            }
            if std::fs::rename(f.path(), &to).is_ok() {
                renamed += 1;
            }
        }
    }
    renamed
}

pub const DAEMON_PORT_BASE: u16 = 32000;

// port の分離は profile 有無だけであり、異なる非空 profile 間では同じ port を共有する。
pub fn default_daemon_port() -> u16 {
    match vp_profile() {
        Some(_) => DAEMON_PORT_BASE + 100,
        None => DAEMON_PORT_BASE,
    }
}

pub fn term_trace(hop: &str, lane: &str, data: &[u8]) {
    static ON: OnceLock<bool> = OnceLock::new();
    if !ON.get_or_init(|| std::env::var("VP_TERM_TRACE").is_ok()) {
        return;
    }
    let preview: String = data.iter().take(16).map(|b| format!("{b:02x}")).collect();
    tracing::info!(
        target: "termtrace",
        "[termtrace] hop={hop} lane={lane} len={} bytes={preview}",
        data.len()
    );
}

pub fn vp_config_dir() -> PathBuf {
    xdg_base("XDG_CONFIG_HOME", ".config")
}

pub fn vp_data_dir() -> PathBuf {
    xdg_base("XDG_DATA_HOME", ".local/share")
}

pub fn vp_state_dir() -> PathBuf {
    xdg_base("XDG_STATE_HOME", ".local/state")
}

pub fn vp_log_dir() -> PathBuf {
    vp_state_dir().join("log")
}

fn vp_sessions_dir() -> PathBuf {
    vp_state_dir().join("sessions")
}

fn xdg_base(env_name: &str, home_relative: &str) -> PathBuf {
    let name = app_dir_name();
    if let Some(v) = std::env::var_os(env_name) {
        let p = PathBuf::from(v);
        if p.is_absolute() {
            return p.join(name);
        }
    }
    dirs::home_dir()
        .map(|h| h.join(home_relative))
        .unwrap_or_else(|| PathBuf::from("."))
        .join(name)
}

pub fn migrate_legacy_paths() {
    if vp_profile().is_some() {
        return;
    }

    let new_config = vp_config_dir();
    let new_data = vp_data_dir();
    let new_state = vp_state_dir();
    let new_log = vp_log_dir();

    if let Some(home) = dirs::home_dir() {
        let mac_app_support = home.join("Library/Application Support/vp");
        if mac_app_support.is_dir() {
            move_file_if_exists(
                &mac_app_support.join("config.kdl"),
                &new_config.join("config.kdl"),
            );
            move_file_if_exists(
                &mac_app_support.join("repos.kdl"),
                &new_config.join("repos.kdl"),
            );
            move_file_if_exists(
                &mac_app_support.join("addresses.toml"),
                &new_config.join("addresses.toml"),
            );
            move_dir_if_exists(&mac_app_support.join("db"), &new_data.join("db"));
            move_dir_if_exists(&mac_app_support.join("discs"), &new_data.join("discs"));
            move_file_if_exists(
                &mac_app_support.join("session-state.json"),
                &new_state.join("session.json"),
            );
            migrate_state_subdir(&mac_app_support.join("state"), &vp_sessions_dir());
            move_file_if_exists(
                &mac_app_support.join("logs/debug.log"),
                &new_log.join("debug.log"),
            );

            for legacy in ["config.toml", "running.json", "vantage.db"] {
                delete_file_if_exists(&mac_app_support.join(legacy));
            }
            for legacy_dir in ["lanes", "scripts", "logs"] {
                delete_dir_if_exists(&mac_app_support.join(legacy_dir));
            }
            delete_dir_if_empty(&mac_app_support);
        }

        let mac_log_dir = home.join("Library/Logs/Vantage");
        if mac_log_dir.is_dir() {
            move_file_if_exists(
                &mac_log_dir.join("app.kdl.log"),
                &new_log.join("app.kdl.log"),
            );
            move_file_if_exists(
                &mac_log_dir.join("app.stdout.log"),
                &new_log.join("app.stdout.log"),
            );
            move_file_if_exists(
                &mac_log_dir.join("daemon.kdl.log"),
                &new_log.join("daemon.kdl.log"),
            );
            move_file_if_exists(
                &mac_log_dir.join("daemon.stdout.log"),
                &new_log.join("daemon.stdout.log"),
            );
            for legacy in ["vp-app.kdl.log", "vp-app.stdout.log", "vp-daemon.kdl.log"] {
                delete_file_if_exists(&mac_log_dir.join(legacy));
            }
            delete_dir_if_empty(&mac_log_dir);
        }
    }

    if let Some(cfg) = dirs::config_dir() {
        let legacy_data = cfg.join("vantage");
        if legacy_data.is_dir() && legacy_data != new_data {
            move_dir_contents(&legacy_data, &new_data, "vantage→data");
            delete_dir_if_empty(&legacy_data);
        }
    }
}

fn migrate_state_subdir(legacy_state: &std::path::Path, new_sessions: &std::path::Path) {
    if !legacy_state.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(legacy_state) else {
        return;
    };
    for entry in entries.flatten() {
        let from = entry.path();
        let Some(name) = from.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.ends_with("-panes.json") || name.ends_with("-canvas-layout.json") {
            delete_file_if_exists(&from);
        } else if name.ends_with(".json") {
            move_file_if_exists(&from, &new_sessions.join(name));
        }
    }
    delete_dir_if_empty(legacy_state);
}

fn move_file_if_exists(from: &std::path::Path, to: &std::path::Path) {
    if !from.is_file() {
        return;
    }
    if to.exists() {
        delete_file_if_exists(from);
        return;
    }
    if let Some(parent) = to.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        tracing::warn!(
            "path migration: parent create 失敗 ({}): {e}",
            parent.display()
        );
        return;
    }
    if let Err(e) = std::fs::rename(from, to) {
        if std::fs::copy(from, to).is_ok() {
            let _ = std::fs::remove_file(from);
            tracing::info!(
                "path migration (file copy+remove): {} → {}",
                from.display(),
                to.display()
            );
        } else {
            tracing::warn!(
                "path migration 失敗 ({} → {}): {e}",
                from.display(),
                to.display()
            );
        }
    } else {
        tracing::info!(
            "path migration (file move): {} → {}",
            from.display(),
            to.display()
        );
    }
}

fn move_dir_if_exists(from: &std::path::Path, to: &std::path::Path) {
    if !from.is_dir() {
        return;
    }
    if to.exists() && dir_has_entries(to) {
        let _ = std::fs::remove_dir_all(from);
        return;
    }
    if let Some(parent) = to.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(e) = std::fs::rename(from, to) {
        if copy_dir_recursive(from, to).is_ok() {
            let _ = std::fs::remove_dir_all(from);
            tracing::info!(
                "path migration (dir copy+remove): {} → {}",
                from.display(),
                to.display()
            );
        } else {
            tracing::warn!(
                "path migration 失敗 ({} → {}): {e}",
                from.display(),
                to.display()
            );
        }
    } else {
        tracing::info!(
            "path migration (dir move): {} → {}",
            from.display(),
            to.display()
        );
    }
}

fn move_dir_contents(from: &std::path::Path, to: &std::path::Path, label: &str) {
    if !from.is_dir() {
        return;
    }
    if let Err(e) = std::fs::create_dir_all(to) {
        tracing::warn!("path migration ({label}) parent create 失敗: {e}");
        return;
    }
    let Ok(entries) = std::fs::read_dir(from) else {
        return;
    };
    for entry in entries.flatten() {
        let child_from = entry.path();
        let Some(name) = child_from.file_name() else {
            continue;
        };
        let child_to = to.join(name);
        if child_from.is_dir() {
            move_dir_if_exists(&child_from, &child_to);
        } else if child_from.is_file() {
            move_file_if_exists(&child_from, &child_to);
        }
    }
}

fn delete_file_if_exists(path: &std::path::Path) {
    if path.is_file()
        && let Err(e) = std::fs::remove_file(path)
    {
        tracing::warn!("path cleanup 失敗 ({}): {e}", path.display());
    }
}

fn delete_dir_if_exists(path: &std::path::Path) {
    if path.is_dir()
        && let Err(e) = std::fs::remove_dir_all(path)
    {
        tracing::warn!("path cleanup 失敗 ({}): {e}", path.display());
    }
}

fn delete_dir_if_empty(path: &std::path::Path) {
    if path.is_dir() && !dir_has_entries(path) {
        let _ = std::fs::remove_dir(path);
    }
}

fn dir_has_entries(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir)
        .map(|mut it| it.next().is_some())
        .unwrap_or(false)
}

fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_vp_config_dir_ends_with_vp() {
        assert!(vp_config_dir().ends_with("vp"));
    }

    #[test]
    fn lead_lane_name_value_is_frozen() {
        assert_eq!(ROOT_LANE_NAME, "lead");
        assert_eq!(LEGACY_ROOT_LANE_NAMES, &["conductor", "root", "main"]);
    }

    #[test]
    fn canonical_lane_name_folds_legacy_and_empty_only() {
        for legacy in ["", "main", "root", "conductor"] {
            assert_eq!(canonical_lane_name(legacy), ROOT_LANE_NAME, "{legacy:?}");
        }
        assert_eq!(canonical_lane_name("lead"), "lead");
        assert_eq!(canonical_lane_name("feat-api"), "feat-api");
        assert_eq!(
            canonical_lane_name("leader"),
            "leader",
            "部分一致は畳まない"
        );
    }

    #[test]
    fn migrate_prefers_the_newest_generation_on_collision() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cc = tmp.path().join("cc_sessions");
        std::fs::create_dir_all(&cc).unwrap();
        std::fs::write(cc.join("x__root"), "stale-aug").unwrap();
        std::fs::write(cc.join("x__main"), "current-sep").unwrap();
        std::fs::write(cc.join("y__conductor"), "oldest").unwrap();
        std::fs::write(cc.join("y__root"), "newer").unwrap();
        migrate_root_lane_state_files(tmp.path());
        assert_eq!(
            std::fs::read_to_string(cc.join("x__lead")).unwrap(),
            "current-sep",
            "現役（main 世代）が lead を取る"
        );
        assert!(cc.join("x__root").exists(), "古い残骸は衝突で触らず残る");
        assert_eq!(
            std::fs::read_to_string(cc.join("y__lead")).unwrap(),
            "newer",
            "root 世代と conductor 世代なら root が勝つ"
        );
        assert!(cc.join("y__conductor").exists());
    }

    #[test]
    fn migrate_covers_every_legacy_generation() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let cc = base.join("cc_sessions");
        std::fs::create_dir_all(&cc).unwrap();
        for f in [
            "a__conductor",
            "b__root",
            "c__root#2",
            "d__root-old",
            "g__main",
            "h__main#3",
        ] {
            std::fs::write(cc.join(f), "x").unwrap();
        }
        let tr = base.join("terminal_replay");
        std::fs::create_dir_all(&tr).unwrap();
        for f in ["e__root", "e__root__13", "f__root__x"] {
            std::fs::write(tr.join(f), "x").unwrap();
        }

        let n = migrate_root_lane_state_files(base);
        assert_eq!(
            n, 7,
            "cc 5 件 + terminal_replay 2 件（`__x` は数字でないので対象外）"
        );
        assert!(cc.join("a__lead").exists(), "conductor 世代も lead へ");
        assert!(cc.join("b__lead").exists(), "root 世代も lead へ");
        assert!(cc.join("g__lead").exists(), "main 世代も lead へ");
        assert!(cc.join("h__lead#3").exists(), "main 世代の #n 付きも移る");
        assert!(cc.join("c__lead#2").exists(), "#n 付きも移る");
        assert!(cc.join("d__root-old").exists(), "別 lane は無傷");
        assert!(
            tr.join("e__lead").exists(),
            "terminal_replay の root session も移る"
        );
        assert!(
            tr.join("e__lead__13").exists(),
            "terminal_replay の `__<n>` session も移る"
        );
        assert!(
            tr.join("f__root__x").exists(),
            "`__x`（非数字）は session ではない = 別 lane 扱いで無傷"
        );
    }

    #[test]
    fn migrate_root_lane_state_files_renames_both_forms_and_is_idempotent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let sessions = base.join("conversation_sessions");
        let cc = base.join("cc_sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&cc).unwrap();
        std::fs::write(sessions.join("vp__conductor.json"), "{}").unwrap();
        std::fs::write(cc.join("vp__conductor"), "sess").unwrap();
        std::fs::write(cc.join("vp__feat"), "keep").unwrap();
        std::fs::write(cc.join("other__conductor"), "legacy").unwrap();
        std::fs::write(cc.join("other__lead"), "already-new").unwrap();

        assert_eq!(migrate_root_lane_state_files(base), 2);

        assert!(sessions.join("vp__lead.json").exists(), "拡張子ありも改名");
        assert!(cc.join("vp__lead").exists(), "拡張子なしも改名");
        assert!(!cc.join("vp__conductor").exists(), "旧名は残らない");
        assert_eq!(
            std::fs::read_to_string(cc.join("vp__feat")).unwrap(),
            "keep",
            "他 lane は巻き添えにしない"
        );
        assert_eq!(
            std::fs::read_to_string(cc.join("other__lead")).unwrap(),
            "already-new",
            "衝突時は新側を上書きしない"
        );

        assert_eq!(migrate_root_lane_state_files(base), 0, "冪等");
    }

    #[test]
    fn migrate_covers_session_label_form_without_catching_other_lanes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path();
        let cc = base.join("cc_sessions");
        let replay = base.join("conversation_replay");
        std::fs::create_dir_all(&cc).unwrap();
        std::fs::create_dir_all(&replay).unwrap();

        std::fs::write(cc.join("fleetstage__conductor"), "root").unwrap();
        std::fs::write(cc.join("fleetstage__conductor#2"), "sess2").unwrap();
        std::fs::write(replay.join("vp__conductor#10.jsonl"), "log").unwrap();
        std::fs::write(cc.join("vp__conductor-old"), "別 lane").unwrap();
        std::fs::write(cc.join("vp__conductor#x"), "不正 key").unwrap();
        std::fs::write(cc.join("x__conductor__conductor#3"), "nested").unwrap();

        assert_eq!(migrate_root_lane_state_files(base), 4);

        assert!(cc.join("fleetstage__lead").exists(), "素の形も改名");
        assert!(cc.join("fleetstage__lead#2").exists(), "#n 付きも改名");
        assert!(replay.join("vp__lead#10.jsonl").exists(), "#n + 拡張子");
        assert!(
            cc.join("x__conductor__lead#3").exists(),
            "repo 名が予約名で終わっても lane 部だけを切る"
        );

        assert!(cc.join("vp__conductor-old").exists(), "別 lane は無傷");
        assert!(
            cc.join("vp__conductor#x").exists(),
            "数字でない suffix は対象外"
        );
        assert!(
            !cc.join("fleetstage__conductor#2").exists(),
            "旧名は残らない"
        );

        assert_eq!(migrate_root_lane_state_files(base), 0, "冪等");
    }

    // profile は OnceLock で固定されるため、同一 process 内で env を替えて両分岐を検証できない。
    #[test]
    fn test_app_dir_name_default_is_vp() {
        assert_eq!(app_dir_name(), "vp");
    }

    #[test]
    fn test_default_daemon_port_default_is_base() {
        assert_eq!(default_daemon_port(), DAEMON_PORT_BASE);
        assert_eq!(default_daemon_port(), 32000);
    }

    #[test]
    fn test_vp_data_dir_ends_with_vp() {
        assert!(vp_data_dir().ends_with("vp"));
    }

    #[test]
    fn test_vp_state_dir_ends_with_vp() {
        assert!(vp_state_dir().ends_with("vp"));
    }

    #[test]
    fn test_vp_log_dir_ends_with_log() {
        assert!(vp_log_dir().ends_with("log"));
    }

    #[test]
    fn test_vp_sessions_dir_ends_with_sessions() {
        assert!(vp_sessions_dir().ends_with("sessions"));
    }

    #[test]
    fn test_copy_dir_recursive_copies_nested() {
        let tmp = std::env::temp_dir().join(format!("vp192_copy_{}", std::process::id()));
        let src = tmp.join("src");
        let dst = tmp.join("dst");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a.txt"), "hello").unwrap();
        std::fs::write(src.join("sub").join("b.txt"), "world").unwrap();

        copy_dir_recursive(&src, &dst).unwrap();

        assert_eq!(std::fs::read_to_string(dst.join("a.txt")).unwrap(), "hello");
        assert_eq!(
            std::fs::read_to_string(dst.join("sub").join("b.txt")).unwrap(),
            "world"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn atlas_ent_id_matches_uuid_in_both_directions() {
        // Field Club: atl_1ChxrBym7q9VjxrjgEgibR ⇔ 01a26cfe-2493-7394-93e7-a2c6b976a7d8
        let ent = "atl_1ChxrBym7q9VjxrjgEgibR";
        let uuid = "01a26cfe-2493-7394-93e7-a2c6b976a7d8";
        assert_eq!(canonical_creo_atlas_id(ent), uuid);
        assert_eq!(
            canonical_creo_atlas_id("01A26CFE2493739493E7A2C6B976A7D8"),
            uuid
        );
        assert_eq!(canonical_creo_atlas_id(&format!("atlas:⟨{uuid}⟩")), uuid);
        // EntId を encode し直すと元の EntId に戻る（既存エンコーダとの整合）
        let value = u128::from_str_radix(&uuid.replace('-', ""), 16).unwrap();
        assert_eq!(format!("atl_{}", encode_creo_base58_u128(value)), ent);
        assert!(creo_atlas_id_matches(uuid, ent));
        assert!(creo_atlas_id_matches(ent, uuid));
        assert!(creo_atlas_id_matches(ent, ent));
        // 別 Atlas / 空 / UUID でない文字列は不一致
        assert!(!creo_atlas_id_matches(
            "019cf83d-0302-7c32-8308-dfefa7394341",
            ent
        ));
        assert!(!creo_atlas_id_matches("", ""));
        assert!(!creo_atlas_id_matches("Field Club", ent));
        assert_eq!(canonical_creo_atlas_id("not-a-uuid"), "not-a-uuid");
        assert_eq!(canonical_creo_atlas_id("atl_0OIl"), "atl_0OIl");
    }

    #[test]
    fn creo_base58_helpers_match_alphabet_and_session_entid_shape() {
        for b in 0u8..=127u8 {
            let c = b as char;
            assert_eq!(
                is_creo_base58_char(c),
                CREO_BASE58_ALPHABET.contains(&b),
                "mismatch at char {c:?}"
            );
        }
        assert_eq!(
            encode_creo_base58_u128(0x019bdc73_aace_766c_8064_f43e2a8cfcd5),
            "1CXK2Q8WPAUUueD7jdRJCt"
        );
        assert!(is_valid_session_entid("ses_1CXK2Q8WPAUUueD7jdRJCt"));
        assert_eq!(
            session_entid_short_code("ses_1CXK2Q8WPAUUueD7jdRJCt"),
            Some("JCt")
        );
        assert!(!is_valid_session_entid("nd_1CXK2Q8WPAUUueD7jdRJCt"));
        assert!(!is_valid_session_entid("ses_0OIl12"));
        assert_eq!(session_entid_short_code("ses_abc"), None);
    }
}
