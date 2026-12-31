//! Chronista 共通 1 行 KDL v2 ログ規約（`docs/spec/04-chronista-common-log.md`）の共有定義・整形・パス解決。
//!
//! `vp-app` と `vantage-point` が同じ KDL v2 エスケープ・型表記・保存先解決・ローテ既定値を参照する。

use std::path::PathBuf;

/// 各 `.kdl.log` の既定ローテーション上限（10 MB × 5 世代）。
pub const LOG_MAX_BYTES: usize = 10 * 1024 * 1024;
pub const LOG_KEEP_FILES: usize = 5;

/// `trace_id` の最大バイト長（Spec 04 REQ-CLOG-002 / REQ-CLOG-006）。
pub const MAX_TRACE_ID_LEN: usize = 64;

/// 派生 SQLite 索引の既定ファイル名（Spec 05 REQ-MON-006）。
pub const LOG_INDEX_FILENAME: &str = "log-index.sqlite";

/// Chronista 派生キャッシュ（`log-index.sqlite` 等）の既定ディレクトリ。
///
/// 解決順: `CHRONISTA_CACHE_DIR`（絶対パス） → `${XDG_CACHE_HOME:-~/.cache}/chronista/`
/// （Windows で `XDG_CACHE_HOME` が無ければ `%LOCALAPPDATA%\chronista\cache\`）。
#[must_use]
pub fn chronista_cache_dir() -> PathBuf {
    chronista_cache_dir_with(
        |k| std::env::var(k).ok(),
        dirs::home_dir(),
        dirs::cache_dir(),
    )
}

#[must_use]
pub fn chronista_cache_dir_with<F>(
    env_get: F,
    home: Option<PathBuf>,
    local_cache: Option<PathBuf>,
) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(raw) = env_get("CHRONISTA_CACHE_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.is_absolute() {
                return path;
            }
        }
    }
    if let Some(raw) = env_get("XDG_CACHE_HOME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.is_absolute() {
                return path.join("chronista");
            }
        }
    }
    #[cfg(windows)]
    {
        if let Some(raw) = env_get("LOCALAPPDATA") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let path = PathBuf::from(trimmed);
                if path.is_absolute() {
                    return path.join("chronista").join("cache");
                }
            }
        }
        if let Some(base) = local_cache {
            return base.join("chronista");
        }
    }
    let _ = local_cache;
    home.unwrap_or_else(|| PathBuf::from("."))
        .join(".cache")
        .join("chronista")
}

/// 派生 SQLite 索引（`log-index.sqlite`）の既定パス。
#[must_use]
pub fn chronista_log_index_file() -> PathBuf {
    chronista_cache_dir().join(LOG_INDEX_FILENAME)
}

/// Chronista 共通ログの既定ディレクトリ。
///
/// 解決順: `CHRONISTA_LOG_DIR`（絶対パス） → `${XDG_STATE_HOME:-~/.local/state}/chronista/log/`
/// （Windows で `XDG_STATE_HOME` が無ければ `%LOCALAPPDATA%\chronista\log\`）。
#[must_use]
pub fn chronista_log_dir() -> PathBuf {
    chronista_log_dir_with(
        |k| std::env::var(k).ok(),
        dirs::home_dir(),
        dirs::data_local_dir(),
    )
}

#[must_use]
pub fn chronista_log_dir_with<F>(
    env_get: F,
    home: Option<PathBuf>,
    local_data: Option<PathBuf>,
) -> PathBuf
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(raw) = env_get("CHRONISTA_LOG_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.is_absolute() {
                return path;
            }
        }
    }
    if let Some(raw) = env_get("XDG_STATE_HOME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.is_absolute() {
                return path.join("chronista").join("log");
            }
        }
    }
    #[cfg(windows)]
    {
        if let Some(raw) = env_get("LOCALAPPDATA") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let path = PathBuf::from(trimmed);
                if path.is_absolute() {
                    return path.join("chronista").join("log");
                }
            }
        }
        if let Some(base) = local_data {
            return base.join("chronista").join("log");
        }
    }
    let _ = local_data;
    home.unwrap_or_else(|| PathBuf::from("."))
        .join(".local")
        .join("state")
        .join("chronista")
        .join("log")
}

/// サービスごとの `.kdl.log` パス（`VP_PROFILE` が非空なら `<service>-<profile>.kdl.log` で分離）。
#[must_use]
pub fn chronista_log_file(service: &str) -> PathBuf {
    chronista_log_file_in(chronista_log_dir(), service, crate::vp_profile())
}

#[must_use]
pub fn chronista_log_file_in(dir: PathBuf, service: &str, profile: Option<&str>) -> PathBuf {
    let filename = match profile.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => format!("{service}-{p}.kdl.log"),
        None => format!("{service}.kdl.log"),
    };
    dir.join(filename)
}

/// 受信境界の `trace_id` 検証（ASCII 印字可能・空白/制御文字なし・1..=64 バイト）。
#[must_use]
pub fn is_valid_trace_id(raw: &str) -> bool {
    !raw.is_empty() && raw.len() <= MAX_TRACE_ID_LEN && raw.bytes().all(|b| b.is_ascii_graphic())
}

fn needs_kdl_escape(c: char) -> bool {
    matches!(
        c,
        '"' | '\\'
            | '\n'
            | '\r'
            | '\t'
            | '\x7f'
            | '\u{0085}'
            | '\u{200E}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    ) || (c as u32) < 0x20
}

/// KDL v2 の二重引用符文字列をバッファへ直接書く（エスケープ不要区間は `write_str` 一括コピー）。
pub fn write_kdl_string<W: std::fmt::Write>(w: &mut W, s: &str) -> std::fmt::Result {
    w.write_char('"')?;
    let mut chunk_start = 0;
    for (idx, c) in s.char_indices() {
        if needs_kdl_escape(c) {
            if chunk_start < idx {
                w.write_str(&s[chunk_start..idx])?;
            }
            match c {
                '"' => w.write_str(r#"\""#)?,
                '\\' => w.write_str(r"\\")?,
                '\n' => w.write_str(r"\n")?,
                '\r' => w.write_str(r"\r")?,
                '\t' => w.write_str(r"\t")?,
                c => write!(w, r"\u{{{:x}}}", c as u32)?,
            }
            chunk_start = idx + c.len_utf8();
        }
    }
    if chunk_start < s.len() {
        w.write_str(&s[chunk_start..])?;
    }
    w.write_char('"')
}

/// KDL v2 の二重引用符文字列へエスケープする（Unicode 改行・禁止文字を含む 1 行安全保証）。
#[must_use]
pub fn kdl_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    let _ = write_kdl_string(&mut out, s);
    out
}

/// 文字列値をゼロアロケで KDL v2 property として書き出す。
pub fn write_kdl_str_prop<W: std::fmt::Write>(
    w: &mut W,
    key: &str,
    value: &str,
) -> std::fmt::Result {
    write_kdl_key(w, key)?;
    w.write_char('=')?;
    write_kdl_string(w, value)
}

fn write_kdl_key<W: std::fmt::Write>(w: &mut W, key: &str) -> std::fmt::Result {
    let mut chars = key.chars();
    let is_safe_ident = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    w.write_char(' ')?;
    if is_safe_ident && !matches!(key, "true" | "false" | "null" | "inf" | "-inf" | "nan") {
        w.write_str(key)
    } else {
        write_kdl_string(w, key)
    }
}

/// Formatter が先頭ヘッダとして固定出力する予約キー（上書き・重複を防止）。
#[must_use]
pub fn is_reserved_header_key(key: &str) -> bool {
    matches!(key, "ts" | "service" | "target")
}

/// KDL v2 の property 名（安全な ASCII 識別子は裸、`.` 等を含む場合は引用符で囲む）。
#[must_use]
pub fn kdl_key(key: &str) -> String {
    let mut chars = key.chars();
    let is_safe_ident = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if is_safe_ident && !matches!(key, "true" | "false" | "null" | "inf" | "-inf" | "nan") {
        key.to_string()
    } else {
        kdl_string(key)
    }
}

/// KDL v2 の真偽値（`#true` / `#false`）。
#[must_use]
pub const fn format_kdl_bool(value: bool) -> &'static str {
    if value { "#true" } else { "#false" }
}

/// KDL v2 の浮動小数点（非有限値は `#nan` / `#inf` / `#-inf`）。
#[must_use]
pub fn format_kdl_f64(value: f64) -> String {
    if value.is_nan() {
        "#nan".to_string()
    } else if value.is_infinite() {
        if value.is_sign_negative() {
            "#-inf".to_string()
        } else {
            "#inf".to_string()
        }
    } else {
        let s = value.to_string();
        if s.contains(['.', 'e', 'E']) {
            s
        } else {
            format!("{s}.0")
        }
    }
}

/// `tracing::field::Visit` 実装で共通に使う 1 行 KDL property 追記ヘルパ。
pub fn write_kdl_prop<W: std::fmt::Write>(
    w: &mut W,
    key: &str,
    value_repr: &str,
) -> std::fmt::Result {
    write!(w, " {}={}", kdl_key(key), value_repr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    #[test]
    fn chronista_log_dir_respects_override_xdg_and_default() {
        let home = Some(PathBuf::from("/home/u"));
        let local = Some(PathBuf::from("/local"));
        assert_eq!(
            chronista_log_dir_with(
                |k| (k == "CHRONISTA_LOG_DIR").then(|| "/tmp/custom-logs".into()),
                home.clone(),
                local.clone()
            ),
            PathBuf::from("/tmp/custom-logs")
        );
        assert_eq!(
            chronista_log_dir_with(
                |k| (k == "XDG_STATE_HOME").then(|| "/tmp/state".into()),
                home.clone(),
                local.clone()
            ),
            PathBuf::from("/tmp/state/chronista/log")
        );
        // 相対パスは無視して既定へ倒す。
        assert_eq!(
            chronista_log_dir_with(
                |k| (k == "CHRONISTA_LOG_DIR").then(|| "relative/log".into()),
                home,
                local
            ),
            PathBuf::from("/home/u/.local/state/chronista/log")
        );
    }

    #[test]
    fn chronista_cache_dir_and_log_index_file_respect_precedence() {
        let home = Some(PathBuf::from("/home/u"));
        let local_cache = Some(PathBuf::from("/cache"));
        assert_eq!(
            chronista_cache_dir_with(
                |k| (k == "CHRONISTA_CACHE_DIR").then(|| "/tmp/custom-cache".into()),
                home.clone(),
                local_cache.clone()
            ),
            PathBuf::from("/tmp/custom-cache")
        );
        assert_eq!(
            chronista_cache_dir_with(
                |k| (k == "XDG_CACHE_HOME").then(|| "/tmp/xdg-cache".into()),
                home.clone(),
                local_cache.clone()
            ),
            PathBuf::from("/tmp/xdg-cache/chronista")
        );
        // 相対パスは無視して既定へ倒す。
        assert_eq!(
            chronista_cache_dir_with(
                |k| (k == "CHRONISTA_CACHE_DIR").then(|| "relative/cache".into()),
                home.clone(),
                local_cache.clone()
            ),
            PathBuf::from("/home/u/.cache/chronista")
        );
        assert_eq!(
            chronista_cache_dir_with(|_| None, home, local_cache).join(LOG_INDEX_FILENAME),
            PathBuf::from("/home/u/.cache/chronista/log-index.sqlite")
        );
    }

    #[test]
    fn chronista_log_file_separates_non_empty_profile() {
        let dir = PathBuf::from("/logs");
        assert_eq!(
            chronista_log_file_in(dir.clone(), "vp-daemon", None),
            PathBuf::from("/logs/vp-daemon.kdl.log")
        );
        assert_eq!(
            chronista_log_file_in(dir, "vp-daemon", Some("dev")),
            PathBuf::from("/logs/vp-daemon-dev.kdl.log")
        );
    }

    #[test]
    fn trace_id_validation_enforces_ascii_graphic_and_length_bound() {
        assert!(is_valid_trace_id("tr_01JXYZAC"));
        assert!(is_valid_trace_id(&"a".repeat(MAX_TRACE_ID_LEN)));
        assert!(!is_valid_trace_id(""));
        assert!(!is_valid_trace_id(&"a".repeat(MAX_TRACE_ID_LEN + 1)));
        assert!(!is_valid_trace_id("tr bad"));
        assert!(!is_valid_trace_id("tr\nbad"));
        assert!(!is_valid_trace_id("日本語"));
    }

    #[test]
    fn formatted_kdl_v2_line_parses_with_club_kdl() {
        let mut line = format!(
            "info ts={} service={} target={}",
            kdl_string("2026-12-29T04:18:10.123Z"),
            kdl_string("vp-daemon"),
            kdl_string("vantage_point::rpc")
        );
        write_kdl_prop(&mut line, "trace_id", &kdl_string("tr_01JXYZAC")).unwrap();
        write_kdl_prop(&mut line, "ok", format_kdl_bool(true)).unwrap();
        write_kdl_prop(&mut line, "retried", format_kdl_bool(false)).unwrap();
        write_kdl_prop(&mut line, "ratio", &format_kdl_f64(1.0)).unwrap();
        write_kdl_prop(&mut line, "bad_f", &format_kdl_f64(f64::NAN)).unwrap();
        write_kdl_prop(&mut line, "pos_inf", &format_kdl_f64(f64::INFINITY)).unwrap();
        write_kdl_prop(&mut line, "neg_inf", &format_kdl_f64(f64::NEG_INFINITY)).unwrap();
        write_kdl_prop(&mut line, "http.method", &kdl_string("POST")).unwrap();
        write_kdl_prop(&mut line, "bytes", "1420").unwrap();
        let tricky_err = "he said \"hi\"\nline2\\end\t\x01\x7f\u{0085}\u{2028}\u{2029}\u{200E}\u{202E}\u{2066}\u{2069}\u{FEFF}";
        write_kdl_str_prop(&mut line, "err", tricky_err).unwrap();
        let _ = write!(
            line,
            " {}",
            kdl_string("rpc process.board_update ok 日本語")
        );
        assert!(!line.contains(['\n', '\r', '\u{0085}', '\u{2028}', '\u{2029}']));

        let doc = club_kdl::Document::parse(&line)
            .unwrap_or_else(|e| panic!("invalid KDL v2: {line}\nerr={e}"));
        let node = doc.nodes().first().expect("1 node");
        assert_eq!(node.name(), "info");
        assert_eq!(
            node.prop("err").and_then(|v| v.as_string()),
            Some(tricky_err)
        );
        assert_eq!(
            node.prop("service").and_then(|v| v.as_string()),
            Some("vp-daemon")
        );
        assert_eq!(node.prop("ok").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(node.prop("retried").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(node.prop("bytes").and_then(|v| v.as_integer()), Some(1420));
        assert_eq!(
            node.prop("http.method").and_then(|v| v.as_string()),
            Some("POST")
        );
        assert_eq!(
            node.arg(0).and_then(|v| v.as_string()),
            Some("rpc process.board_update ok 日本語")
        );
    }
}
