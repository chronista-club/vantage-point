use std::path::PathBuf;

use super::{Capture, CaptureFilter, CaptureResult, Rect, WindowInfo};

pub struct LinuxBackend;

impl Capture for LinuxBackend {
    fn list_windows(&self, _filter: &CaptureFilter) -> Result<Vec<WindowInfo>, String> {
        Err("screenshot: Linux backend not yet implemented".into())
    }

    fn capture(
        &self,
        _filter: &CaptureFilter,
        _output: Option<PathBuf>,
    ) -> Result<CaptureResult, String> {
        Err("screenshot: Linux backend not yet implemented".into())
    }

    fn capture_rect(&self, _rect: Rect, _output: Option<PathBuf>) -> Result<CaptureResult, String> {
        Err("screenshot: Linux backend not yet implemented".into())
    }
}
