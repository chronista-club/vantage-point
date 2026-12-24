//! chat に添える画像以外のファイル（PDF・音声・動画）。
//!
//! 画像（[`ImageInput`]）と違い、GUI は中身でなく path を送り、daemon が送信の時に読む。GUI と daemon の間の
//! 1 message は 8 MiB までで（unison の `MAX_MESSAGE_SIZE`）、上限いっぱいのファイルを base64 では運べない。
//! 読んだ中身は engine に渡すだけで、VP には保存しない。

use std::io::Read as _;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use serde::{Deserialize, Serialize};

use super::host::ImageInput;

const MIB: u64 = 1024 * 1024;

/// engine が受け付けるファイル添付。session roster に載せて GUI へ広告する。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentSupport {
    pub media_types: Vec<String>,
    /// 1 件の上限（復号後の byte 数）。
    pub max_bytes: u64,
    /// 1 発話の合計の上限。画像も数える。
    pub max_total_bytes: u64,
}

impl AttachmentSupport {
    /// agy 1.6.4 の実測（doc 88 §13）。agy は知らない MIME をエラーにせず黙って落とすので、
    /// 読めることを確かめたものだけを並べる。
    pub(super) fn agy() -> Self {
        const MEDIA_TYPES: &[&str] = &[
            "application/pdf",
            "audio/aac",
            "audio/aiff",
            "audio/flac",
            "audio/mp4",
            "audio/mpeg",
            "audio/ogg",
            "audio/wav",
            "video/mp4",
            "video/mpeg",
            "video/quicktime",
            "video/webm",
            "video/x-matroska",
            "video/x-msvideo",
        ];
        Self {
            media_types: MEDIA_TYPES.iter().map(ToString::to_string).collect(),
            max_bytes: 20 * MIB,
            max_total_bytes: 30 * MIB,
        }
    }

    /// 指定のファイルを確かめて読む。1 つでも送れなければ全体を断る。
    pub fn load(
        &self,
        images: &[ImageInput],
        files: &[FileInput],
    ) -> Result<Vec<LoadedFile>, String> {
        let mut total: u64 = images.iter().map(|i| decoded_len(&i.data_base64)).sum();
        files
            .iter()
            .map(|file| {
                let name = file.name();
                if !self.media_types.contains(&file.media_type) {
                    return Err(format!(
                        "このエンジンは {} の添付に対応していません（{name}）",
                        file.media_type
                    ));
                }
                let bytes = read_up_to(&file.path, self.max_bytes)
                    .map_err(|e| format!("添付を読めません（{name}）: {e}"))?;
                total += bytes.len() as u64;
                if total > self.max_total_bytes {
                    return Err(format!(
                        "添付の合計が上限（{} MB）を超えています",
                        self.max_total_bytes / MIB
                    ));
                }
                Ok(LoadedFile {
                    uri: url::Url::from_file_path(&file.path)
                        .map_err(|()| {
                            format!("添付の path は絶対 path で指定してください（{name}）")
                        })?
                        .into(),
                    media_type: file.media_type.clone(),
                    data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
                })
            })
            .collect()
    }
}

/// GUI が指定したファイル。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct FileInput {
    pub path: PathBuf,
    pub media_type: String,
}

impl FileInput {
    fn name(&self) -> String {
        self.path.file_name().map_or_else(
            || self.path.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        )
    }
}

/// 読み終えたファイル。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedFile {
    pub uri: String,
    pub media_type: String,
    pub data_base64: String,
}

/// 1 発話に添えるもの。
#[derive(Debug, Clone, Copy, Default)]
pub struct SubmitMedia<'a> {
    pub images: &'a [ImageInput],
    pub files: &'a [LoadedFile],
}

impl<'a> SubmitMedia<'a> {
    pub fn images(images: &'a [ImageInput]) -> Self {
        Self { images, files: &[] }
    }
}

fn decoded_len(base64: &str) -> u64 {
    let padding = base64.bytes().rev().take_while(|b| *b == b'=').count();
    (base64.len() / 4 * 3).saturating_sub(padding) as u64
}

/// 通常ファイルだけを、上限を超えたら読み切らずに断って読む。
fn read_up_to(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    // 開く前にも種類を見る（FIFO は open で止まる）。大きさは、GUI が選んだ後に育っていることがあるので
    // 読んだ量で決める。
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("通常ファイルではありません".to_string());
    }
    let too_big = || format!("1 件の上限（{} MB）を超えています", max_bytes / MIB);
    if meta.len() > max_bytes {
        return Err(too_big());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(max_bytes + 1).read_to_end(&mut bytes))
        .map_err(|e| e.to_string())?;
    match bytes.len() as u64 {
        0 => Err("ファイルが空です".to_string()),
        n if n > max_bytes => Err(too_big()),
        _ => Ok(bytes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn support(max_bytes: u64, max_total_bytes: u64) -> AttachmentSupport {
        AttachmentSupport {
            max_bytes,
            max_total_bytes,
            ..AttachmentSupport::agy()
        }
    }

    fn file(dir: &Path, name: &str, len: usize) -> FileInput {
        let path = dir.join(name);
        std::fs::write(&path, vec![7u8; len]).unwrap();
        FileInput {
            path,
            media_type: "application/pdf".into(),
        }
    }

    #[test]
    fn loads_files_at_the_limits_and_refuses_one_byte_more() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (
            file(dir.path(), "資料 1.pdf", 10),
            file(dir.path(), "b.pdf", 5),
        );
        let loaded = support(10, 15).load(&[], &[a.clone(), b.clone()]).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].data_base64, "BwcHBwcHBwcHBw==");
        assert!(loaded[0].uri.starts_with("file:///"), "{}", loaded[0].uri);
        assert!(loaded[0].uri.ends_with("%201.pdf"), "{}", loaded[0].uri);

        let error = support(9, 15)
            .load(&[], std::slice::from_ref(&a))
            .unwrap_err();
        assert!(
            error.contains("資料 1.pdf") && error.contains("上限"),
            "{error}"
        );
        let error = support(10, 14).load(&[], &[a, b]).unwrap_err();
        assert!(error.contains("合計"), "{error}");
    }

    #[test]
    fn images_count_toward_the_total() {
        let dir = tempfile::tempdir().unwrap();
        let files = [file(dir.path(), "a.pdf", 5)];
        // "AAAAAAA=" は復号後 5 byte。
        let images = [ImageInput {
            media_type: "image/png".into(),
            data_base64: "AAAAAAA=".into(),
        }];
        assert!(support(5, 10).load(&images, &files).is_ok());
        assert!(support(5, 9).load(&images, &files).is_err());
    }

    #[test]
    fn refuses_unlisted_types_missing_empty_and_non_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let support = support(10, 10);
        let ok = file(dir.path(), "a.pdf", 1);
        let zip = FileInput {
            media_type: "application/zip".into(),
            ..ok.clone()
        };
        assert!(support.load(&[], &[ok, zip]).unwrap_err().contains("zip"));
        assert!(support.load(&[], &[file(dir.path(), "e.pdf", 0)]).is_err());
        for path in [dir.path().to_path_buf(), dir.path().join("none.pdf")] {
            let input = FileInput {
                path,
                media_type: "application/pdf".into(),
            };
            assert!(support.load(&[], &[input]).is_err());
        }
    }
}
