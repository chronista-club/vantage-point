//! Composer の添付の判定（形式・大きさ・合計）とチップの補助。
//!
//! 画像は中身（base64）を、ほかのファイル（PDF・音声・動画）は path を持つ。ファイルの中身は送信の時に daemon が
//! 読む。daemon との 1 message は 8 MiB までで、上限いっぱいのファイルを運べないため。
//! 何を受け付けるかは session roster の広告（[`AttachmentSupportWire`]）だけで決め、engine の名前では分けない。

use std::path::{Path, PathBuf};

use creo_ui_gpui::CreoIconName;
use serde_json::Value;

use super::model::{AttachedImage, media_type_for_path, read_attached_image};
use crate::daemon_wire::{AttachmentSupportWire, LaneSessionEntryWire};

/// 拡張子と MIME の対応。受け付けるかどうかは広告が決める。
const FILE_TYPES: &[(&str, &str)] = &[
    ("pdf", "application/pdf"),
    ("aac", "audio/aac"),
    ("aif", "audio/aiff"),
    ("aiff", "audio/aiff"),
    ("flac", "audio/flac"),
    ("m4a", "audio/mp4"),
    ("mp3", "audio/mpeg"),
    ("oga", "audio/ogg"),
    ("ogg", "audio/ogg"),
    ("opus", "audio/ogg"),
    ("wav", "audio/wav"),
    ("m4v", "video/mp4"),
    ("mp4", "video/mp4"),
    ("mpeg", "video/mpeg"),
    ("mpg", "video/mpeg"),
    ("mov", "video/quicktime"),
    ("webm", "video/webm"),
    ("mkv", "video/x-matroska"),
    ("avi", "video/x-msvideo"),
];

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "gif"];

/// session が受け付ける添付。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttachCaps {
    pub images: bool,
    pub files: Option<AttachmentSupportWire>,
}

impl AttachCaps {
    /// roster がまだ届いていない session は、画像だけを受け付ける扱い。
    #[must_use]
    pub fn of(entry: Option<&LaneSessionEntryWire>) -> Self {
        entry.map_or_else(Self::images_only, |entry| Self {
            images: entry.image_capable,
            files: entry.attachment_support.clone(),
        })
    }

    #[must_use]
    pub fn images_only() -> Self {
        Self {
            images: true,
            files: None,
        }
    }

    #[must_use]
    pub fn any(&self) -> bool {
        self.images || self.files.is_some()
    }

    fn file_media_type(&self, path: &Path) -> Option<&'static str> {
        let support = self.files.as_ref()?;
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        FILE_TYPES
            .iter()
            .find(|(known, _)| *known == ext)
            .map(|(_, media_type)| *media_type)
            .filter(|media_type| support.media_types.iter().any(|m| m == media_type))
    }

    /// 貼り付けた path を添付として扱うか。扱わない path は、今までどおり文字として貼る。
    /// 画像は、受け付けない session でも添付として扱う（断った理由を見せるため）。
    #[must_use]
    pub fn claims_path(&self, path: &Path) -> bool {
        media_type_for_path(path).is_some() || self.file_media_type(path).is_some()
    }

    /// ファイル選択の拡張子。
    #[must_use]
    pub fn picker_extensions(&self) -> Vec<&'static str> {
        let files = FILE_TYPES.iter().filter(|(_, media_type)| {
            self.files
                .as_ref()
                .is_some_and(|s| s.media_types.iter().any(|m| m == media_type))
        });
        let images = IMAGE_EXTENSIONS.iter().filter(|_| self.images).copied();
        images.chain(files.map(|(ext, _)| *ext)).collect()
    }

    #[must_use]
    pub fn picker_title(&self) -> String {
        match &self.files {
            None => "添付する画像を選択（PNG / JPEG / WebP / GIF、各 5MB まで）".to_string(),
            Some(support) => format!(
                "添付するファイルを選択（画像は各 5MB、PDF・音声・動画は各 {}MB、合計 {}MB まで）",
                mb(support.max_bytes),
                mb(support.max_total_bytes)
            ),
        }
    }

    /// 添付ボタンの文字と読み上げ名。
    #[must_use]
    pub fn button_label(&self) -> (&'static str, &'static str) {
        if self.files.is_some() {
            ("添付", "ファイルを添付")
        } else {
            ("画像", "画像を添付")
        }
    }

    /// path を添付にする。画像は中身を読み、ほかは大きさだけを見る（I/O）。
    pub fn read(&self, id: u64, path: &Path) -> Result<AttachedImage, String> {
        if media_type_for_path(path).is_some() {
            if !self.images {
                return Err("このエンジンは画像添付に対応していません".to_string());
            }
            return read_attached_image(id, path);
        }
        let name = file_name(path);
        let (Some(support), Some(media_type)) = (&self.files, self.file_media_type(path)) else {
            return Err(format!("このエンジンが受け付けない形式です（{name}）"));
        };
        // path は JSON の文字列で daemon へ渡す。
        if path.to_str().is_none() {
            return Err(format!(
                "ファイル名を UTF-8 で表せないため添付できません（{name}）"
            ));
        }
        let meta = std::fs::metadata(path)
            .map_err(|e| format!("ファイルを確認できません（{name}）: {e}"))?;
        if !meta.is_file() {
            return Err(format!("通常ファイルではありません（{name}）"));
        }
        if meta.len() == 0 {
            return Err(format!("ファイルが空です（{name}）"));
        }
        if meta.len() > support.max_bytes {
            return Err(format!(
                "サイズが上限（{} MB）を超えています（{name}、{:.1} MB）",
                mb(support.max_bytes),
                meta.len() as f64 / (1024.0 * 1024.0)
            ));
        }
        Ok(file_attachment(
            id,
            path,
            media_type.to_string(),
            meta.len() as usize,
        ))
    }

    /// 選んだ順に読む。添付できるものが `limit` 件を 1 件超えた所で打ち切り、超えたことは足す側が知らせる。
    /// 読めなかったものは枠に数えない。
    #[must_use]
    pub fn read_all(&self, paths: &[PathBuf], limit: usize) -> Vec<Result<AttachedImage, String>> {
        let mut readable = 0;
        let mut results = Vec::new();
        for path in paths {
            if readable > limit {
                break;
            }
            let result = self.read(0, path);
            readable += usize::from(result.is_ok());
            results.push(result);
        }
        results
    }

    /// `next` を足しても 1 発話の合計の上限に収まるか。
    pub fn check_total(
        &self,
        current: &[AttachedImage],
        next: &AttachedImage,
    ) -> Result<(), String> {
        let Some(support) = &self.files else {
            return Ok(());
        };
        let total: usize = current.iter().map(|a| a.bytes).sum::<usize>() + next.bytes;
        if total as u64 > support.max_total_bytes {
            return Err(format!(
                "添付の合計が上限（{} MB）を超えるため、{} を追加できません",
                mb(support.max_total_bytes),
                next.filename
            ));
        }
        Ok(())
    }
}

fn mb(bytes: u64) -> u64 {
    bytes / (1024 * 1024)
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// path で送る添付を作る。
#[must_use]
pub fn file_attachment(id: u64, path: &Path, media_type: String, bytes: usize) -> AttachedImage {
    let mut attached =
        AttachedImage::new(id, file_name(path), media_type, String::new(), bytes, None);
    attached.path = Some(PathBuf::from(path));
    attached
}

/// サムネイルの無いチップの絵。
#[must_use]
pub fn chip_icon(media_type: &str) -> CreoIconName {
    match media_type.split_once('/') {
        Some(("audio", _)) => CreoIconName::Microphone,
        _ => CreoIconName::File,
    }
}

/// 送った発話の添付の数。サムネイルが揃わない時は、画像以外が混ざっているとみなす。
#[must_use]
pub fn sent_label(count: usize, thumbnails: usize) -> String {
    if thumbnails < count {
        format!("添付 {count} 件")
    } else {
        format!("画像 {count} 枚")
    }
}

/// 送信を待つ発話の添付の数。
#[must_use]
pub fn pending_label(attachments: &[AttachedImage]) -> String {
    let count = attachments.len();
    if attachments.iter().any(|a| a.path.is_some()) {
        format!("添付 {count} 件")
    } else {
        format!("画像 {count} 枚")
    }
}

/// 読めなかった理由と、上限で外した理由の両方を 1 つの表示にする。
#[must_use]
pub fn join_errors(read: Option<String>, refused: Option<String>) -> Option<String> {
    match (read, refused) {
        (Some(read), Some(refused)) => Some(format!("{read}\n{refused}")),
        (read, refused) => read.or(refused),
    }
}

/// daemon の `conversation_submit` の payload。中身を持つ画像は `images`、path だけのファイルは `files` に分ける。
#[must_use]
pub fn submit_payload(
    lane: &str,
    session: Option<u32>,
    prompt: &str,
    client_user_message_id: &str,
    attachments: Vec<Value>,
) -> Value {
    let (images, files): (Vec<_>, Vec<_>) = attachments
        .into_iter()
        .partition(|attachment| attachment.get("path").is_none());
    serde_json::json!({
        "lane": lane, "prompt": prompt, "session": session,
        "images": images, "files": files,
        "client_user_message_id": client_user_message_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::model::WireImage;

    fn caps() -> AttachCaps {
        AttachCaps {
            images: true,
            files: Some(AttachmentSupportWire {
                media_types: ["application/pdf", "audio/mpeg", "video/mp4"]
                    .map(String::from)
                    .to_vec(),
                max_bytes: 2 * 1024 * 1024,
                max_total_bytes: 3 * 1024 * 1024,
            }),
        }
    }

    fn write(dir: &Path, name: &str, len: usize) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, vec![1u8; len]).unwrap();
        path
    }

    #[test]
    fn a_file_becomes_a_path_attachment_without_its_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "資料.PDF", 2 * 1024 * 1024);
        let attached = caps().read(7, &path).unwrap();
        assert_eq!(attached.filename, "資料.PDF");
        assert_eq!(attached.media_type, "application/pdf");
        assert_eq!(attached.bytes, 2 * 1024 * 1024);
        assert!(attached.data_base64.is_empty());

        // 送信の payload と、失敗した時に入力欄へ戻す写しの両方が path を運ぶ。
        let json = attached.to_wire_json();
        assert_eq!(
            json,
            serde_json::json!({"media_type": "application/pdf", "path": path})
        );
        let wire: WireImage = serde_json::from_value(json).unwrap();
        assert_eq!(wire, attached.to_wire());
        let restored = AttachedImage::from_wire_image(7, "image-7".into(), wire);
        assert_eq!(restored, attached);
    }

    #[test]
    fn refuses_what_the_session_does_not_advertise() {
        let dir = tempfile::tempdir().unwrap();
        let caps = caps();
        for (name, len) in [
            ("a.zip", 1),
            ("a.wav", 1), // 対応表にはあるが、広告に無い
            ("empty.pdf", 0),
            ("big.pdf", 2 * 1024 * 1024 + 1),
        ] {
            let error = caps.read(1, &write(dir.path(), name, len)).unwrap_err();
            assert!(error.contains(name), "{error}");
        }
        let sub = dir.path().join("dir.pdf");
        std::fs::create_dir(&sub).unwrap();
        assert!(caps.read(1, &sub).is_err());

        // 画像だけの engine は今までどおり。
        let images = AttachCaps::images_only();
        let pdf = write(dir.path(), "a.pdf", 1);
        assert!(images.read(1, &pdf).is_err());
        assert!(!images.claims_path(&pdf) && caps.claims_path(&pdf));
        assert!(images.claims_path(Path::new("a.png")));
        assert_eq!(images.picker_extensions(), IMAGE_EXTENSIONS);
        assert_eq!(images.button_label().0, "画像");
        assert!(!AttachCaps::default().any());
    }

    /// daemon の `LaneSessionView` が出す名前で読む（daemon 側の対は `agy_view_advertises_file_attachments`）。
    #[test]
    fn capabilities_come_from_the_roster_entry() {
        let entry = |extra: Value| -> LaneSessionEntryWire {
            let mut json = serde_json::json!({"key": 1, "agent": "x"});
            json.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value(json).unwrap()
        };
        let agy = entry(serde_json::json!({
            "image_capable": true,
            "attachment_support": {
                "media_types": ["application/pdf"], "max_bytes": 20, "max_total_bytes": 30,
            },
        }));
        let caps = AttachCaps::of(Some(&agy));
        assert!(caps.images);
        assert_eq!(caps.files.unwrap().max_total_bytes, 30);
        let none = AttachCaps::of(Some(&entry(serde_json::json!({}))));
        assert!(!none.any());
        assert_eq!(AttachCaps::of(None), AttachCaps::images_only());
    }

    #[test]
    fn picker_lists_only_advertised_extensions() {
        assert_eq!(
            caps().picker_extensions(),
            [
                "png", "jpg", "jpeg", "webp", "gif", "pdf", "mp3", "m4v", "mp4"
            ]
        );
        assert!(caps().picker_title().contains("各 2MB、合計 3MB"));
    }

    #[test]
    fn total_counts_images_and_files_up_to_the_limit() {
        let file = |bytes| file_attachment(1, Path::new("/a.pdf"), "application/pdf".into(), bytes);
        let mib = 1024 * 1024;
        assert!(caps().check_total(&[file(mib)], &file(2 * mib)).is_ok());
        assert!(
            caps()
                .check_total(&[file(mib)], &file(2 * mib + 1))
                .is_err()
        );
        assert!(
            AttachCaps::images_only()
                .check_total(&[file(9 * mib)], &file(9 * mib))
                .is_ok()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_name_that_json_cannot_carry_is_refused() {
        use std::os::unix::ffi::OsStrExt as _;
        let path = Path::new(std::ffi::OsStr::from_bytes(b"/\xff.pdf"));
        assert!(caps().read(1, path).unwrap_err().contains("UTF-8"));
    }

    /// key の名前は daemon の `handle_conversation_submit` が読むもの。
    #[test]
    fn payload_splits_into_inline_images_and_paths() {
        let image = serde_json::json!({"media_type": "image/png", "data": "AAAA"});
        let file = serde_json::json!({"media_type": "video/mp4", "path": "/v.mp4"});
        assert_eq!(
            submit_payload(
                "vp/lead",
                Some(2),
                "読んで",
                "r1",
                vec![file.clone(), image.clone()]
            ),
            serde_json::json!({
                "lane": "vp/lead", "session": 2, "prompt": "読んで",
                "client_user_message_id": "r1", "images": [image], "files": [file],
            })
        );
    }

    #[test]
    fn unreadable_files_do_not_use_up_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let names = ["x.zip", "y.zip", "1.pdf", "2.pdf", "3.pdf", "4.pdf"];
        let paths = names.map(|name| write(dir.path(), name, 1));
        let ok = |limit| {
            let results = caps().read_all(&paths, limit);
            (results.len(), results.iter().filter(|r| r.is_ok()).count())
        };
        // 上限の 2 件に、超えたことを知らせる 1 件を足した所で止まる。
        assert_eq!(ok(2), (5, 3));
        assert_eq!(ok(10), (6, 4));
    }

    #[test]
    fn both_reasons_are_shown() {
        let some = |s: &str| Some(s.to_string());
        assert_eq!(join_errors(some("zip"), some("合計")), some("zip\n合計"));
        assert_eq!(join_errors(None, some("合計")), some("合計"));
        assert_eq!(join_errors(None, None), None);
    }

    #[test]
    fn pending_label_tells_files_from_images() {
        let image = AttachedImage::new(
            1,
            "a.png".into(),
            "image/png".into(),
            "AAAA".into(),
            3,
            None,
        );
        let file = file_attachment(2, Path::new("/a.pdf"), "application/pdf".into(), 1);
        assert_eq!(pending_label(std::slice::from_ref(&image)), "画像 1 枚");
        assert_eq!(pending_label(&[image, file]), "添付 2 件");
    }

    #[test]
    fn sent_label_names_files_only_when_a_thumbnail_is_missing() {
        assert_eq!(sent_label(2, 2), "画像 2 枚");
        assert_eq!(sent_label(2, 1), "添付 2 件");
    }
}
