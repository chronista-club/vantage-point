use std::path::PathBuf;

pub mod compose;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
mod linux;

#[derive(Debug, Clone)]
pub struct WindowInfo {
    pub id: u64,
    pub owner: String,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub layer: i32,
}

#[derive(Debug, Clone, Copy)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub fn parse(s: &str) -> Result<Self, String> {
        let parts: Vec<&str> = s.split(',').collect();
        if parts.len() != 4 {
            return Err(format!("rect must be 'x,y,w,h' (got {:?})", s));
        }
        let x: i32 = parts[0]
            .trim()
            .parse()
            .map_err(|e| format!("rect.x: {}", e))?;
        let y: i32 = parts[1]
            .trim()
            .parse()
            .map_err(|e| format!("rect.y: {}", e))?;
        let w: u32 = parts[2]
            .trim()
            .parse()
            .map_err(|e| format!("rect.w: {}", e))?;
        let h: u32 = parts[3]
            .trim()
            .parse()
            .map_err(|e| format!("rect.h: {}", e))?;
        if w == 0 || h == 0 {
            return Err(format!("rect width/height must be > 0 (got {}x{})", w, h));
        }
        Ok(Rect { x, y, w, h })
    }
}

#[derive(Debug, Clone)]
pub struct CaptureFilter {
    pub owner: String,
    pub index: Option<usize>,
    pub title_match: Option<String>,
}

impl Default for CaptureFilter {
    fn default() -> Self {
        Self {
            owner: "vp-app".into(),
            index: None,
            title_match: None,
        }
    }
}

pub(crate) fn owner_candidates(owner: &str) -> Vec<String> {
    let mut v = vec![owner.to_string()];
    if owner == "vp-app" {
        v.push("Vantage Point".to_string());
    }
    v
}

#[derive(Debug, Clone)]
pub struct CaptureResult {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub elapsed_ms: u64,
    pub window: WindowInfo,
}

pub trait Capture: Send + Sync {
    fn list_windows(&self, filter: &CaptureFilter) -> Result<Vec<WindowInfo>, String>;

    fn capture(
        &self,
        filter: &CaptureFilter,
        output: Option<PathBuf>,
    ) -> Result<CaptureResult, String>;

    fn capture_rect(&self, rect: Rect, output: Option<PathBuf>) -> Result<CaptureResult, String>;
}

pub fn region_for_name(name: &str, window: &WindowInfo) -> Option<Rect> {
    const SIDEBAR_WIDTH: u32 = 280;
    match name {
        "sidebar" => Some(Rect {
            x: window.x,
            y: window.y,
            w: SIDEBAR_WIDTH.min(window.width),
            h: window.height,
        }),
        "main" | "main-area" => Some(Rect {
            x: window.x + SIDEBAR_WIDTH as i32,
            y: window.y,
            w: window.width.saturating_sub(SIDEBAR_WIDTH),
            h: window.height,
        }),
        "full" => Some(Rect {
            x: window.x,
            y: window.y,
            w: window.width,
            h: window.height,
        }),
        _ => None,
    }
}

pub fn default_backend() -> Box<dyn Capture> {
    #[cfg(target_os = "macos")]
    return Box::new(macos::MacOsBackend);
    #[cfg(target_os = "windows")]
    return Box::new(windows::WindowsBackend);
    #[cfg(target_os = "linux")]
    return Box::new(linux::LinuxBackend);
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        struct NoBackend;
        impl Capture for NoBackend {
            fn list_windows(&self, _: &CaptureFilter) -> Result<Vec<WindowInfo>, String> {
                Err("screenshot: this OS is not supported".into())
            }
            fn capture(
                &self,
                _: &CaptureFilter,
                _: Option<PathBuf>,
            ) -> Result<CaptureResult, String> {
                Err("screenshot: this OS is not supported".into())
            }
            fn capture_rect(&self, _: Rect, _: Option<PathBuf>) -> Result<CaptureResult, String> {
                Err("screenshot: this OS is not supported".into())
            }
        }
        Box::new(NoBackend)
    }
}

// 揮発物は scratch に寄せ、TTL GC に任せる（/tmp や repo の中に置かない）。
fn shots_dir() -> PathBuf {
    vp_paths::vp_scratch_dir().join("shots")
}

pub fn default_output_path() -> PathBuf {
    shots_dir().join("shot-latest.png")
}

pub fn default_series_dir(unix_ts: u64) -> PathBuf {
    shots_dir().join(format!("series-{unix_ts}"))
}

pub fn default_window_capture_path(stamp: &str) -> PathBuf {
    shots_dir().join(format!("vp-canvas-{stamp}.png"))
}

pub fn pick_window(
    candidates: &[WindowInfo],
    filter: &CaptureFilter,
) -> Result<WindowInfo, String> {
    let mut filtered: Vec<WindowInfo> = candidates
        .iter()
        .filter(|w| match &filter.title_match {
            Some(t) => w.title.contains(t),
            None => true,
        })
        .cloned()
        .collect();

    if filter.index.is_none() {
        filtered.sort_by(|a, b| {
            let a_titled = !a.title.is_empty();
            let b_titled = !b.title.is_empty();
            b_titled
                .cmp(&a_titled)
                .then((b.width as u64 * b.height as u64).cmp(&(a.width as u64 * a.height as u64)))
        });
    }
    let idx = filter.index.unwrap_or(0);
    filtered.get(idx).cloned().ok_or_else(|| {
        format!(
            "no matching window: owner={}, title_match={:?}, index={}, candidates={}",
            filter.owner,
            filter.title_match,
            idx,
            filtered.len()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_candidates_aliases_only_default() {
        assert_eq!(owner_candidates("vp-app"), vec!["vp-app", "Vantage Point"]);
        assert_eq!(owner_candidates("Finder"), vec!["Finder"]);
    }

    fn sample_window(id: u64, owner: &str, title: &str) -> WindowInfo {
        WindowInfo {
            id,
            owner: owner.into(),
            title: title.into(),
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            layer: 0,
        }
    }

    #[test]
    fn pick_window_default_picks_titled_largest() {
        let mut small_titled = sample_window(2, "vp-app", "main");
        small_titled.width = 800;
        small_titled.height = 600;
        let mut large_untitled = sample_window(1, "vp-app", "");
        large_untitled.width = 1920;
        large_untitled.height = 1080;
        let windows = vec![large_untitled, small_titled];
        let f = CaptureFilter {
            owner: "vp-app".into(),
            index: None,
            title_match: None,
        };
        let r = pick_window(&windows, &f).unwrap();
        assert_eq!(
            r.id, 2,
            "expected titled window to win over untitled larger"
        );
    }

    #[test]
    fn pick_window_default_picks_largest_among_titled() {
        let mut small = sample_window(1, "vp-app", "alpha");
        small.width = 800;
        small.height = 600;
        let mut large = sample_window(2, "vp-app", "beta");
        large.width = 1920;
        large.height = 1080;
        let windows = vec![small, large];
        let f = CaptureFilter {
            owner: "vp-app".into(),
            index: None,
            title_match: None,
        };
        let r = pick_window(&windows, &f).unwrap();
        assert_eq!(r.id, 2, "expected larger titled window");
    }

    #[test]
    fn pick_window_index_picks_nth() {
        let windows = vec![
            sample_window(1, "vp-app", "alpha"),
            sample_window(2, "vp-app", "beta"),
            sample_window(3, "vp-app", "gamma"),
        ];
        let f = CaptureFilter {
            owner: "vp-app".into(),
            index: Some(2),
            title_match: None,
        };
        let r = pick_window(&windows, &f).unwrap();
        assert_eq!(r.id, 3);
    }

    #[test]
    fn pick_window_title_match() {
        let mut small_vp = sample_window(1, "vp-app", "vp-alpha");
        small_vp.width = 800;
        small_vp.height = 600;
        let mut large_vp = sample_window(2, "vp-app", "vp-beta-main");
        large_vp.width = 1920;
        large_vp.height = 1080;
        let mut not_vp = sample_window(3, "vp-app", "creo-memories");
        not_vp.width = 1500;
        not_vp.height = 900;
        let windows = vec![small_vp, not_vp, large_vp];
        let f = CaptureFilter {
            owner: "vp-app".into(),
            index: None,
            title_match: Some("vp".into()),
        };
        let r = pick_window(&windows, &f).unwrap();
        assert_eq!(r.id, 2, "expected larger 'vp'-titled window after filter");
    }

    #[test]
    fn pick_window_no_match_returns_error() {
        let windows = vec![sample_window(1, "vp-app", "alpha")];
        let f = CaptureFilter {
            owner: "vp-app".into(),
            index: None,
            title_match: Some("nomatch".into()),
        };
        assert!(pick_window(&windows, &f).is_err());
    }

    #[test]
    fn default_outputs_live_under_scratch_shots() {
        let shots = vp_paths::vp_scratch_dir().join("shots");
        assert_eq!(default_output_path(), shots.join("shot-latest.png"));
        assert_eq!(default_series_dir(42), shots.join("series-42"));
        assert_eq!(
            default_window_capture_path("20261213-010203"),
            shots.join("vp-canvas-20261213-010203.png")
        );
    }
}
