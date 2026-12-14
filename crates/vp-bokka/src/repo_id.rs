//! 純粋計算層: `repo_id` / `revision` / 相対パス検証 / 荷揚げ対象ファイル判定 / URL エンコード / バイト表示。
//!
//! ファイルシステムやネットワークには一切触らない。

use std::fmt;
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

use crate::error::{BokkaError, Result};

/// 既定の revision。
pub const DEFAULT_REVISION: &str = "main";

/// `org` / `model` 各セグメントの最大長。
const MAX_SEGMENT_LEN: usize = 128;

/// 検証済みの Hugging Face モデル識別子（`<org>/<model>`）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RepoId {
    org: String,
    model: String,
}

impl RepoId {
    /// `<org>/<model>` 形式を厳格に検証して構築する。
    ///
    /// path traversal (`..`), 複数 `/`, `\`, 制御文字, 先頭 `.`, 不正文字をすべて拒否する。
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let err = |reason: &str| BokkaError::InvalidRepoId {
            raw: raw.to_string(),
            reason: reason.to_string(),
        };

        if trimmed.is_empty() {
            return Err(err("空文字列は指定できません"));
        }
        if trimmed != raw {
            return Err(err("前後に空白を含めることはできません"));
        }
        if raw.contains('\\') {
            return Err(err("バックスラッシュは使用できません"));
        }
        if raw.contains('\0') {
            return Err(err("NUL 文字は使用できません"));
        }

        let mut parts = raw.split('/');
        let org = parts.next().unwrap_or("");
        let model = parts.next().ok_or_else(|| err("'/' が含まれていません"))?;
        if parts.next().is_some() {
            return Err(err("'/' は 1 つだけにしてください"));
        }

        validate_repo_segment(org, "org").map_err(|r| err(&r))?;
        validate_repo_segment(model, "model").map_err(|r| err(&r))?;

        Ok(Self {
            org: org.to_string(),
            model: model.to_string(),
        })
    }

    #[must_use]
    pub fn org(&self) -> &str {
        &self.org
    }

    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    #[must_use]
    pub fn as_str(&self) -> String {
        format!("{}/{}", self.org, self.model)
    }

    /// 山小屋ディレクトリ名 (`<org>__<model>`) を返す。
    #[must_use]
    pub fn dir_name(&self) -> String {
        format!("{}__{}", self.org, self.model)
    }
}

fn validate_repo_segment(seg: &str, label: &str) -> std::result::Result<(), String> {
    if seg.is_empty() {
        return Err(format!("{label} が空です"));
    }
    if seg.len() > MAX_SEGMENT_LEN {
        return Err(format!(
            "{label} が長すぎます (上限 {MAX_SEGMENT_LEN} 文字)"
        ));
    }
    if seg == "." || seg == ".." || seg.contains("..") {
        return Err(format!("{label} に '..' や '.' は使えません"));
    }
    if seg.starts_with('.') {
        return Err(format!("{label} は '.' で始められません"));
    }
    if !seg
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "{label} に許可されていない文字が含まれています（英数字・'.'・'_'・'-' のみ）"
        ));
    }
    Ok(())
}

impl fmt::Display for RepoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.org, self.model)
    }
}

impl From<RepoId> for String {
    fn from(id: RepoId) -> Self {
        id.as_str()
    }
}

impl TryFrom<String> for RepoId {
    type Error = BokkaError;

    fn try_from(value: String) -> Result<Self> {
        Self::parse(&value)
    }
}

/// 検証済みの Git revision（ブランチ / タグ / コミット SHA）。
pub fn validate_revision(raw: &str) -> Result<String> {
    let err = |reason: &str| BokkaError::InvalidRevision {
        raw: raw.to_string(),
        reason: reason.to_string(),
    };
    if raw.is_empty() {
        return Err(err("空文字列は指定できません"));
    }
    if raw.trim() != raw {
        return Err(err("前後に空白を含めることはできません"));
    }
    if raw.len() > 128 {
        return Err(err("長すぎます (上限 128 文字)"));
    }
    if raw.starts_with('/') || raw.ends_with('/') || raw.contains("//") {
        return Err(err("先頭・末尾の '/' や連続する '//' は使えません"));
    }
    if raw.contains("..") || raw.contains('\\') || raw.contains('\0') {
        return Err(err("'..' や '\\' や制御文字は使えません"));
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
    {
        return Err(err(
            "許可されていない文字が含まれています（英数字・'.'・'_'・'-'・'/' のみ）",
        ));
    }
    Ok(raw.to_string())
}

/// `rm --force` 用の単一ディレクトリ名（非管理ディレクトリ）検証。
/// `/`・`\`・`..`・`.` を拒否し、`models_dir` 直下の子名のみを許す。
pub fn validate_child_dir_name(raw: &str) -> Result<String> {
    let err = |reason: &str| BokkaError::InvalidTargetName {
        raw: raw.to_string(),
        reason: reason.to_string(),
    };
    if raw.is_empty() || raw.trim() != raw {
        return Err(err("空または前後空白のある名前は指定できません"));
    }
    if raw == "." || raw == ".." || raw.contains("..") {
        return Err(err("'.' や '..' は指定できません"));
    }
    if raw.contains('/') || raw.contains('\\') || raw.contains('\0') {
        return Err(err("パス区切り文字は含められません"));
    }
    if raw.starts_with('.') {
        return Err(err("'.' で始まる隠しディレクトリ名は指定できません"));
    }
    if raw.len() > 255 {
        return Err(err("名前が長すぎます"));
    }
    Ok(raw.to_string())
}

/// HF リポジトリ内ファイル（`rfilename`）の分類結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SiblingDisposition {
    /// 荷揚げ対象（安全な相対パスかつモデル必要ファイル）。
    Include,
    /// 安全だが荷揚げ不要（`README.md`、`.gitattributes`、`.huggingface/`、画像等）。
    Skip,
    /// 危険な相対パス（`..`、絶対パス、`\`、Windows ドライブレター、NUL 等）— 即拒否。
    Unsafe(String),
}

/// HF API が返す `rfilename` を安全性と必要性の両面で分類する。
#[must_use]
pub fn classify_sibling_path(rfilename: &str) -> SiblingDisposition {
    if rfilename.is_empty() {
        return SiblingDisposition::Unsafe("空のパス".into());
    }
    if rfilename.contains('\0') {
        return SiblingDisposition::Unsafe("NUL 文字を含むパス".into());
    }
    if rfilename.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return SiblingDisposition::Unsafe("制御文字を含むパス".into());
    }
    if rfilename.starts_with('/') || rfilename.starts_with('\\') {
        return SiblingDisposition::Unsafe("絶対パス".into());
    }
    if rfilename.contains('\\') {
        return SiblingDisposition::Unsafe("バックスラッシュを含むパス".into());
    }
    let bytes = rfilename.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return SiblingDisposition::Unsafe("Windows ドライブ指定を含むパス".into());
    }
    if rfilename.ends_with('/') {
        return SiblingDisposition::Unsafe("ディレクトリ終端 '/' を含むパス".into());
    }

    let segments: Vec<&str> = rfilename.split('/').collect();
    for seg in &segments {
        if seg.is_empty() {
            return SiblingDisposition::Unsafe("空のパスセグメント '//'".into());
        }
        if *seg == ".." {
            return SiblingDisposition::Unsafe("'..' によるディレクトリトラバーサル".into());
        }
        if *seg == "." {
            return SiblingDisposition::Unsafe("'.' セグメント".into());
        }
    }

    // Rust std::path::Path による二重チェック（OS 差異の抜け道を防ぐ）
    for comp in Path::new(rfilename).components() {
        match comp {
            Component::Normal(_) => {}
            Component::ParentDir => {
                return SiblingDisposition::Unsafe("ParentDir コンポーネント".into());
            }
            Component::RootDir | Component::Prefix(_) => {
                return SiblingDisposition::Unsafe("ルート/プレフィックスコンポーネント".into());
            }
            Component::CurDir => {
                return SiblingDisposition::Unsafe("CurDir コンポーネント".into());
            }
        }
    }

    // ここから先は安全な相対パス。不要ファイル・予約ファイル名をスキップする。
    // 隠しファイル / 隠しディレクトリ（.gitattributes, .gitignore, .git/, .huggingface/, .bokka.json, .DS_Store）
    if segments.iter().any(|seg| seg.starts_with('.')) {
        return SiblingDisposition::Skip;
    }

    let file_name = *segments.last().unwrap_or(&"");
    let lower_name = file_name.to_ascii_lowercase();

    // 途中書き込み予約拡張子
    if lower_name.ends_with(".part") {
        return SiblingDisposition::Skip;
    }

    // ドキュメント・ライセンス・メディアなど推論に不要なリポジトリ付属物
    if is_non_model_doc_or_asset(&lower_name) {
        return SiblingDisposition::Skip;
    }

    SiblingDisposition::Include
}

fn is_non_model_doc_or_asset(lower_name: &str) -> bool {
    if matches!(
        lower_name,
        "readme"
            | "license"
            | "notice"
            | "copying"
            | "contributing"
            | "security"
            | "code_of_conduct"
            | "thumbs.db"
    ) {
        return true;
    }
    if lower_name.starts_with("readme.")
        || lower_name.starts_with("license.")
        || lower_name.starts_with("notice.")
        || lower_name.starts_with("contributing.")
        || lower_name.starts_with("security.")
    {
        return true;
    }
    matches!(
        Path::new(lower_name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or(""),
        "md" | "markdown"
            | "rst"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "svg"
            | "webp"
            | "ico"
            | "pdf"
            | "mp4"
            | "mov"
            | "webm"
    )
}

/// URL パスの各セグメントを RFC 3986 unreserved 文字以外パーセントエンコードする（`/` は区切りとして維持）。
#[must_use]
pub fn encode_url_path(rel_path: &str) -> String {
    rel_path
        .split('/')
        .map(encode_url_segment)
        .collect::<Vec<_>>()
        .join("/")
}

#[must_use]
pub fn encode_url_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// バイト数を人間向け文字列（B / KiB / MiB / GiB）に整形する。
#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_id_accepts_valid_pfnet_and_qwen_names() {
        for valid in [
            "pfnet/plamo-embedding-1b",
            "pfnet/plamo-3-0.8b-fin-instruct",
            "pfnet/plamo-3-translate-2b",
            "pfnet/Qwen3-1.7B-pfn-qfin",
            "org_1/model.v2_rc-1",
        ] {
            let id = RepoId::parse(valid).unwrap_or_else(|e| panic!("{valid}: {e}"));
            assert_eq!(id.as_str(), valid);
        }
        let id = RepoId::parse("pfnet/plamo-embedding-1b").unwrap();
        assert_eq!(id.org(), "pfnet");
        assert_eq!(id.model(), "plamo-embedding-1b");
        assert_eq!(id.dir_name(), "pfnet__plamo-embedding-1b");
    }

    #[test]
    fn repo_id_rejects_traversal_and_malformed_inputs() {
        for bad in [
            "",
            "pfnet",
            "pfnet/",
            "/plamo",
            "pfnet/a/b",
            "../etc/passwd",
            "pfnet/..",
            "../model",
            "pfnet/a..b",
            "pfnet/.hidden",
            ".hidden/model",
            "pfnet\\model",
            "pfnet/model?foo=1",
            "pfnet/model#frag",
            "pfnet/model name",
            " pfnet/model",
            "pfnet/model ",
            "pfnet/model\0x",
        ] {
            assert!(RepoId::parse(bad).is_err(), "{bad:?} は拒否すべき");
        }
    }

    #[test]
    fn revision_validation_allows_refs_and_rejects_traversal() {
        for ok in ["main", "v1.0.0", "refs/pr/42", "0123456789abcdef"] {
            assert_eq!(validate_revision(ok).unwrap(), ok);
        }
        for bad in [
            "",
            " main",
            "/main",
            "main/",
            "refs//pr",
            "../secret",
            "a..b",
            "a\\b",
            "main?blobs=true",
        ] {
            assert!(validate_revision(bad).is_err(), "{bad:?} は拒否すべき");
        }
    }

    #[test]
    fn classify_sibling_path_filters_junk_and_rejects_traversal() {
        for inc in [
            "config.json",
            "tokenizer.json",
            "tokenizer_config.json",
            "model.safetensors",
            "model-00001-of-00002.safetensors",
            "model.safetensors.index.json",
            "1_Pooling/config.json",
            "modeling_plamo.py",
            "tokenizer.model",
            "vocab.txt",
        ] {
            assert_eq!(
                classify_sibling_path(inc),
                SiblingDisposition::Include,
                "{inc} は荷揚げ対象"
            );
        }

        for skip in [
            ".gitattributes",
            ".gitignore",
            ".DS_Store",
            ".bokka.json",
            ".huggingface/download/x",
            "README.md",
            "readme.MD",
            "LICENSE",
            "LICENSE.txt",
            "NOTICE",
            "docs/guide.md",
            "assets/banner.png",
            "model.safetensors.part",
        ] {
            assert_eq!(
                classify_sibling_path(skip),
                SiblingDisposition::Skip,
                "{skip} はスキップ対象"
            );
        }

        for bad in [
            "",
            "/etc/passwd",
            "../outside.bin",
            "sub/../../escape.safetensors",
            "C:\\Windows\\win.ini",
            "sub\\model.safetensors",
            "a//b.json",
            "./config.json",
            "dir/",
            "bad\0file.json",
            "bad\nfile.json",
        ] {
            assert!(
                matches!(classify_sibling_path(bad), SiblingDisposition::Unsafe(_)),
                "{bad:?} は Unsafe として拒否すべき"
            );
        }
    }

    #[test]
    fn encode_url_path_preserves_slashes_and_encodes_spaces() {
        assert_eq!(
            encode_url_path("1_Pooling/config.json"),
            "1_Pooling/config.json"
        );
        assert_eq!(
            encode_url_path("sub dir/file #1.bin"),
            "sub%20dir/file%20%231.bin"
        );
    }

    #[test]
    fn format_bytes_human_readable() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KiB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.00 GiB");
    }
}
