/// macOS のみ、main thread から呼ぶこと（AppKit 制約）。
pub fn set_app_icon() {
    #[cfg(target_os = "macos")]
    {
        use objc2::{AnyThread, MainThreadMarker};
        use objc2_app_kit::{NSApplication, NSImage};
        use objc2_foundation::NSData;

        let Some(mtm) = MainThreadMarker::new() else {
            tracing::warn!(target: "vp_app::icon", "main thread でないため dock icon 設定を skip");
            return;
        };
        let png: &[u8] = include_bytes!("../assets/icon-macos.png");
        let data = NSData::with_bytes(png);
        let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
            tracing::warn!(target: "vp_app::icon", "icon-macos.png から NSImage 生成に失敗");
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        // SAFETY: main thread (mtm で保証) から、 有効な NSImage を渡して dock icon を設定する。
        unsafe { app.setApplicationIconImage(Some(&image)) };
        tracing::debug!(target: "vp_app::icon", "dock app icon = macOS ブランドアイコンを適用");
    }
}

pub fn icon_rgba(size: u32) -> Option<(Vec<u8>, u32, u32)> {
    let png: &[u8] = include_bytes!("../assets/icon.png");
    let img = match image::load_from_memory_with_format(png, image::ImageFormat::Png) {
        Ok(img) => img,
        Err(e) => {
            tracing::warn!(target: "vp_app::icon", error = %e, "icon.png の decode に失敗");
            return None;
        }
    };
    let resized = image::imageops::resize(
        &img.to_rgba8(),
        size,
        size,
        image::imageops::FilterType::Lanczos3,
    );
    Some((resized.into_raw(), size, size))
}

/// 未設定だと taskbar が exe path から暗黙の ID を作り、shortcut 起動と直接起動が別アプリ扱いになる。
/// window 生成より前に呼ぶこと — 作成済み window の identity は後から変えられない。
pub fn set_app_user_model_id() {
    #[cfg(windows)]
    {
        use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
        use windows::core::HSTRING;

        let id = vp_paths::app_user_model_id();
        // SAFETY: 有効な null 終端 wide string を渡すだけ。 失敗しても致命ではない（pin 留めが
        // 効かなくなるだけ）ので log に留める。
        match unsafe { SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(id)) } {
            Ok(()) => tracing::debug!(target: "vp_app::icon", id, "AppUserModelID を設定"),
            Err(e) => {
                tracing::warn!(target: "vp_app::icon", error = %e, "AppUserModelID の設定に失敗")
            }
        }
    }
}

/// winget の portable 配布は shortcut を作らないので、起動ごとに `vp app install --if-changed` を裏で呼ぶ。
pub fn ensure_start_menu_shortcut() {
    #[cfg(windows)]
    {
        if vp_paths::vp_profile().is_some() {
            return;
        }
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        if is_build_output(&exe) {
            tracing::debug!(target: "vp_app::icon", exe = %exe.display(), "build 出力からの起動のため Start Menu shortcut は触らない");
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("start-menu-shortcut".into())
            .spawn(move || {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                let vp = crate::daemon::launcher::locate_vp_binary();
                let result = std::process::Command::new(&vp)
                    .args(["app", "install", "--if-changed", "--target"])
                    .arg(&exe)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::piped())
                    .creation_flags(CREATE_NO_WINDOW)
                    .output();
                match result {
                    Ok(o) if o.status.success() => {
                        tracing::debug!(target: "vp_app::icon", "Start Menu shortcut を確認")
                    }
                    Ok(o) => tracing::warn!(
                        target: "vp_app::icon",
                        exit = ?o.status.code(),
                        stderr = %String::from_utf8_lossy(&o.stderr).trim(),
                        "Start Menu shortcut の用意に失敗"
                    ),
                    Err(e) => tracing::warn!(
                        target: "vp_app::icon",
                        vp = %vp.display(),
                        error = %e,
                        "Start Menu shortcut 用に vp を起動できない"
                    ),
                }
            });
        if let Err(e) = spawned {
            tracing::warn!(target: "vp_app::icon", error = %e, "shortcut thread の起動に失敗");
        }
    }
}

#[cfg(any(windows, test))]
fn is_build_output(exe: &std::path::Path) -> bool {
    let Some(profile_dir) = exe.parent() else {
        return false;
    };
    let is_profile = profile_dir
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("release") || n.eq_ignore_ascii_case("debug"));
    let under_target = profile_dir
        .parent()
        .and_then(|d| d.file_name())
        .is_some_and(|n| n.to_string_lossy().to_ascii_lowercase().contains("target"));
    is_profile && under_target
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[cfg(windows)]
    #[test]
    fn build_output_is_detected() {
        assert!(is_build_output(Path::new(
            r"C:\repo\target\release\vp-app.exe"
        )));
        assert!(is_build_output(Path::new(
            r"D:\cargo-target-nightly\debug\vp-app.exe"
        )));
    }

    #[cfg(unix)]
    #[test]
    fn build_output_is_detected() {
        assert!(is_build_output(Path::new(
            "/Users/x/repo/target/release/vp-app"
        )));
        assert!(!is_build_output(Path::new(
            "/Applications/VantagePoint.app/Contents/MacOS/vp-app"
        )));
    }

    #[cfg(windows)]
    #[test]
    fn installed_locations_are_not_build_output() {
        assert!(!is_build_output(Path::new(
            r"C:\Users\x\AppData\Local\Microsoft\WinGet\Packages\Chronista.VantagePoint__DefaultSource\vp-app.exe"
        )));
        assert!(!is_build_output(Path::new(
            r"C:\Users\x\.cargo\bin\vp-app.exe"
        )));
        assert!(!is_build_output(Path::new(r"C:\tools\release\vp-app.exe")));
    }
}
