//! board pane を WKWebView.takeSnapshot で PNG 化する（screencapture と違い Screen Recording 権限が要らず、
//! 隣 pane を実体化しない）。completion handler は main thread で発火するので、event loop から呼んで `done` で戻す。

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, Copy)]
pub struct InkRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

pub fn snapshot_path(lane_key: &str) -> std::io::Result<PathBuf> {
    let dir = ink_root().join(sanitize(lane_key));
    std::fs::create_dir_all(&dir)?;
    let millis = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    Ok(dir.join(format!("{millis}.png")))
}

fn ink_root() -> PathBuf {
    vp_paths::vp_state_dir().join("ink")
}

/// lane address → 保存 dir 用の flat key。⚠️ どの世代の形でも最後の分節が lane 名（中間分節を探すと canonical で全 sub が衝突する）。
pub fn lane_key_from_address(addr: &str) -> String {
    match addr.rsplit('/').next() {
        Some("") | None => vp_paths::ROOT_LANE_NAME.to_string(),
        Some(name) if vp_paths::LEGACY_ROOT_LANE_NAMES.contains(&name) => {
            vp_paths::ROOT_LANE_NAME.to_string()
        }
        Some(name) => name.to_string(),
    }
}

fn sanitize(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        vp_paths::ROOT_LANE_NAME.to_string()
    } else {
        cleaned
    }
}

pub fn prune_old(max_age: Duration) {
    let root = ink_root();
    let Ok(now) = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH) else {
        return;
    };
    let Ok(lane_dirs) = std::fs::read_dir(&root) else {
        return;
    };
    let mut removed = 0u32;
    for lane_dir in lane_dirs.flatten() {
        let dir = lane_dir.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(files) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut remaining = 0u32;
        for f in files.flatten() {
            let p = f.path();
            let too_old = f
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|mt| mt.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map(|age| now.saturating_sub(age) > max_age)
                .unwrap_or(false);
            if too_old {
                if std::fs::remove_file(&p).is_ok() {
                    removed += 1;
                }
            } else {
                remaining += 1;
            }
        }
        if remaining == 0 {
            let _ = std::fs::remove_dir(&dir);
        }
    }
    if removed > 0 {
        tracing::info!(target: "vp_app::ink", removed, "起動時 prune: 古い ink snapshot を削除");
    }
}

pub fn take_snapshot<F>(webview: &wry::WebView, rect: InkRect, out_path: PathBuf, done: F)
where
    F: Fn(Option<String>, Option<String>) + 'static,
{
    #[cfg(target_os = "macos")]
    {
        use block2::RcBlock;
        use objc2::AnyThread;
        use objc2::MainThreadMarker;
        use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSImage};
        use objc2_core_foundation::{CGPoint, CGRect, CGSize};
        use objc2_foundation::{NSData, NSDictionary, NSError, NSString};
        use objc2_web_kit::WKSnapshotConfiguration;
        use wry::WebViewExtMacOS;

        let Some(mtm) = MainThreadMarker::new() else {
            done(None, Some("main thread でないため snapshot 不可".into()));
            return;
        };

        let out_for_block = out_path.clone();
        let write_png = move |img: *mut NSImage, err: *mut NSError| -> Result<(), String> {
            if img.is_null() {
                let has_err = !err.is_null();
                return Err(format!(
                    "takeSnapshot が null image を返した (err={has_err})"
                ));
            }
            // SAFETY: img は非 null を上で確認済み。completion が渡す有効な NSImage。
            let img: &NSImage = unsafe { &*img };
            let tiff = img
                .TIFFRepresentation()
                .ok_or_else(|| "TIFFRepresentation 失敗".to_string())?;
            let rep = NSBitmapImageRep::initWithData(NSBitmapImageRep::alloc(), &tiff)
                .ok_or_else(|| "NSBitmapImageRep 生成失敗".to_string())?;
            let props: objc2::rc::Retained<NSDictionary<NSString>> = NSDictionary::new();
            // SAFETY: 有効な rep に PNG 表現を要求する。properties は空 dict。
            let png: objc2::rc::Retained<NSData> = unsafe {
                rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &props)
            }
            .ok_or_else(|| "PNG 変換失敗".to_string())?;
            let bytes = png.to_vec();
            std::fs::write(&out_for_block, &bytes)
                .map_err(|e| format!("PNG 書き込み失敗 {}: {e}", out_for_block.display()))?;
            Ok(())
        };

        let out_for_done = out_path.clone();
        let completion = RcBlock::new(move |img: *mut NSImage, err: *mut NSError| match write_png(
            img, err,
        ) {
            Ok(()) => done(Some(out_for_done.display().to_string()), None),
            Err(msg) => done(None, Some(msg)),
        });

        // rect は getBoundingClientRect（CSS px = points）のまま渡す（WKWebView が device scale を吸収する）。
        let cg = CGRect::new(CGPoint::new(rect.x, rect.y), CGSize::new(rect.w, rect.h));
        // SAFETY: main thread（mtm で保証）で config を生成し、rect / afterScreenUpdates を
        // 設定する（値渡しのみ）。
        let config = unsafe {
            let config = WKSnapshotConfiguration::new(mtm);
            config.setRect(cg);
            config.setAfterScreenUpdates(true); // 直前の palette 隠しを反映してから撮る
            config
        };

        let wk = webview.webview();
        // SAFETY: 有効な WKWebView に snapshot を要求する。completion は main thread で 1 回発火し、
        // block が保持する done / write_png もそこで消費される（RcBlock が完了まで生存を保証）。
        unsafe {
            wk.takeSnapshotWithConfiguration_completionHandler(Some(&config), &completion);
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (webview, rect, out_path);
        done(None, Some("ink snapshot は macOS のみ対応".into()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lane_key_takes_last_segment_in_every_form() {
        assert_eq!(lane_key_from_address("vp/lane/lead"), "lead");
        assert_eq!(lane_key_from_address("vp/lane/root"), "lead");
        assert_eq!(lane_key_from_address("vp/lane/foo"), "foo");
        assert_eq!(lane_key_from_address("vp/sub/foo"), "foo");
        assert_eq!(lane_key_from_address("vp/wing/foo"), "foo");
        assert_eq!(lane_key_from_address("vp/root"), "lead");
        assert_eq!(lane_key_from_address("vp/lead"), "lead");
        assert_eq!(lane_key_from_address("vp/foo"), "foo");
    }

    #[test]
    fn lane_key_falls_back_to_main() {
        assert_eq!(lane_key_from_address(""), "lead");
        assert_eq!(lane_key_from_address("vp/"), "lead");
    }
}
