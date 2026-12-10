use crate::capability::core::{Capability, CapabilityContext, CapabilityError, CapabilityResult};
use crate::capability::{CapabilityEvent, CapabilityInfo, CapabilityState};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::any::Any;
use std::path::PathBuf;
use tokio::io::AsyncWriteExt;

const GITHUB_OWNER: &str = "chronista-club";
const GITHUB_REPO: &str = "vantage-point";

const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag_name: String,
    pub name: Option<String>,
    pub body: Option<String>,
    pub published_at: Option<String>,
    pub html_url: String,
    pub assets: Vec<AssetInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AssetInfo {
    pub name: String,
    pub api_url: String,
    pub browser_download_url: String,
    pub size: u64,
    pub content_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release: Option<ReleaseInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateApplyResult {
    pub success: bool,
    pub previous_version: String,
    pub new_version: String,
    pub binary_path: String,
    pub backup_path: Option<String>,
    pub message: String,
    pub restart_required: bool,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    name: Option<String>,
    body: Option<String>,
    published_at: Option<String>,
    html_url: String,
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    url: String,
    browser_download_url: String,
    size: u64,
    content_type: String,
}

pub struct UpdateCapability {
    state: CapabilityState,
    client: reqwest::Client,
    cached_release: Option<ReleaseInfo>,
    last_check: Option<std::time::Instant>,
    github_token: Option<String>,
}

impl UpdateCapability {
    /// `new()` は `GITHUB_TOKEN` 未設定だと `gh auth token` を blocking 実行するので、test はこちらを使う。
    #[cfg(test)]
    pub(crate) fn new_for_test() -> Self {
        Self {
            state: CapabilityState::Uninitialized,
            client: reqwest::Client::builder().build().unwrap_or_default(),
            cached_release: None,
            last_check: None,
            github_token: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn seed_cached_release_for_test(&mut self, version: &str) {
        self.cached_release = Some(ReleaseInfo {
            version: version.to_string(),
            tag_name: format!("v{version}"),
            name: None,
            body: None,
            published_at: None,
            html_url: String::new(),
            assets: vec![],
        });
    }

    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .user_agent(format!("vantage-point/{}", CURRENT_VERSION))
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap_or_default();

        let github_token = Self::get_github_token();

        Self {
            state: CapabilityState::Uninitialized,
            client,
            cached_release: None,
            last_check: None,
            github_token,
        }
    }

    fn get_github_token() -> Option<String> {
        if let Ok(token) = std::env::var("GITHUB_TOKEN")
            && !token.is_empty()
        {
            return Some(token);
        }

        if let Ok(output) = std::process::Command::new("gh")
            .args(["auth", "token"])
            .output()
            && output.status.success()
        {
            let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !token.is_empty() {
                return Some(token);
            }
        }

        None
    }

    pub fn current_version(&self) -> &str {
        CURRENT_VERSION
    }

    pub fn cached_update_status(&self) -> (bool, Option<String>) {
        match &self.cached_release {
            Some(release) => (
                is_newer_version(&release.version, CURRENT_VERSION),
                Some(release.version.clone()),
            ),
            None => (false, None),
        }
    }

    pub async fn check_update(&mut self) -> CapabilityResult<UpdateCheckResult> {
        if let (Some(release), Some(last_check)) = (&self.cached_release, &self.last_check)
            && last_check.elapsed() < std::time::Duration::from_secs(300)
        {
            let update_available = is_newer_version(&release.version, CURRENT_VERSION);
            return Ok(UpdateCheckResult {
                current_version: CURRENT_VERSION.to_string(),
                latest_version: release.version.clone(),
                update_available,
                release: if update_available {
                    Some(release.clone())
                } else {
                    None
                },
            });
        }

        let release = self.fetch_latest_release().await?;
        let update_available = is_newer_version(&release.version, CURRENT_VERSION);

        self.cached_release = Some(release.clone());
        self.last_check = Some(std::time::Instant::now());

        Ok(UpdateCheckResult {
            current_version: CURRENT_VERSION.to_string(),
            latest_version: release.version.clone(),
            update_available,
            release: if update_available {
                Some(release)
            } else {
                None
            },
        })
    }

    pub async fn check_update_now(
        &mut self,
        current_version: &str,
    ) -> CapabilityResult<UpdateCheckResult> {
        self.last_check = None;
        let mut result = self.check_update().await?;
        result.current_version = current_version.to_string();
        result.update_available = is_newer_version(&result.latest_version, current_version);
        result.release = if result.update_available {
            self.cached_release.clone()
        } else {
            None
        };
        Ok(result)
    }

    async fn fetch_latest_release(&self) -> CapabilityResult<ReleaseInfo> {
        let url = format!(
            "https://api.github.com/repos/{}/{}/releases/latest",
            GITHUB_OWNER, GITHUB_REPO
        );

        tracing::debug!(url = %url, "Fetching latest release");

        let mut request = self
            .client
            .get(&url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");

        if let Some(ref token) = self.github_token {
            request = request.header("Authorization", format!("Bearer {}", token));
        }

        let response = request
            .send()
            .await
            .map_err(|e| CapabilityError::Other(format!("Failed to fetch release: {}", e)))?;

        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            return Err(CapabilityError::Other(format!(
                "GitHub API error: {} - {}",
                status, body
            )));
        }

        let github_release: GitHubRelease = response
            .json()
            .await
            .map_err(|e| CapabilityError::Other(format!("Failed to parse release: {}", e)))?;

        let version = github_release
            .tag_name
            .strip_prefix('v')
            .unwrap_or(&github_release.tag_name)
            .to_string();

        Ok(ReleaseInfo {
            version,
            tag_name: github_release.tag_name,
            name: github_release.name,
            body: github_release.body,
            published_at: github_release.published_at,
            html_url: github_release.html_url,
            assets: github_release
                .assets
                .into_iter()
                .map(|a| AssetInfo {
                    name: a.name,
                    api_url: a.url,
                    browser_download_url: a.browser_download_url,
                    size: a.size,
                    content_type: a.content_type,
                })
                .collect(),
        })
    }

    pub fn find_platform_asset<'a>(&self, release: &'a ReleaseInfo) -> Option<&'a AssetInfo> {
        find_cli_asset(&release.assets, &current_platform_target())
    }

    pub async fn apply_update(&self, release: &ReleaseInfo) -> CapabilityResult<UpdateApplyResult> {
        let asset = self.find_platform_asset(release).ok_or_else(|| {
            CapabilityError::Other(format!(
                "No binary found for platform: {}",
                current_platform_target()
            ))
        })?;

        tracing::info!(
            version = %release.version,
            asset = %asset.name,
            size = asset.size,
            "Starting update download"
        );

        let binary_path = find_current_binary()?;
        let backup_path = binary_path.with_extension("backup");

        let temp_path = binary_path.with_extension("new");
        self.download_binary(asset, &temp_path).await?;

        if binary_path.exists() {
            tokio::fs::copy(&binary_path, &backup_path)
                .await
                .map_err(|e| CapabilityError::Other(format!("Failed to create backup: {}", e)))?;
            tracing::info!(backup = %backup_path.display(), "Created backup");
        }

        match self.replace_binary(&temp_path, &binary_path).await {
            Ok(_) => {
                let _ = tokio::fs::remove_file(&temp_path).await;

                #[cfg(windows)]
                {
                    self.update_sibling_gui(release, &binary_path).await;
                    self.update_sibling_vpw(release, &binary_path).await;
                }

                tracing::info!(
                    version = %release.version,
                    path = %binary_path.display(),
                    "Update applied successfully"
                );

                Ok(UpdateApplyResult {
                    success: true,
                    previous_version: CURRENT_VERSION.to_string(),
                    new_version: release.version.clone(),
                    binary_path: binary_path.display().to_string(),
                    backup_path: Some(backup_path.display().to_string()),
                    message: format!(
                        "Updated from {} to {}. Restart required.",
                        CURRENT_VERSION, release.version
                    ),
                    restart_required: true,
                })
            }
            Err(e) => {
                tracing::error!(error = %e, "Update failed, rolling back");
                if backup_path.exists() {
                    let _ = tokio::fs::copy(&backup_path, &binary_path).await;
                    let _ = tokio::fs::remove_file(&backup_path).await;
                }
                let _ = tokio::fs::remove_file(&temp_path).await;

                Err(CapabilityError::Other(format!(
                    "Update failed (rolled back): {}",
                    e
                )))
            }
        }
    }

    async fn download_binary(&self, asset: &AssetInfo, dest: &PathBuf) -> CapabilityResult<()> {
        tracing::debug!(url = %asset.api_url, "Downloading binary via API");

        // client 既定の 10s timeout は body 全体に効き、100MB 超の binary だと読み途中で切れるので延ばす。
        let mut request = self
            .client
            .get(&asset.api_url)
            .timeout(DOWNLOAD_TIMEOUT)
            .header("Accept", "application/octet-stream");

        if let Some(ref token) = self.github_token {
            request = request.header("Authorization", format!("Bearer {}", token));
        }

        let response = request
            .send()
            .await
            .map_err(|e| CapabilityError::Other(format!("Download failed: {}", e)))?;

        if !response.status().is_success() {
            return Err(CapabilityError::Other(format!(
                "Download failed: HTTP {}",
                response.status()
            )));
        }

        let bytes = response
            .bytes()
            .await
            .map_err(|e| CapabilityError::Other(format!("Failed to read response: {}", e)))?;

        let mut file = tokio::fs::File::create(dest)
            .await
            .map_err(|e| CapabilityError::Other(format!("Failed to create file: {}", e)))?;

        file.write_all(&bytes)
            .await
            .map_err(|e| CapabilityError::Other(format!("Failed to write file: {}", e)))?;

        file.flush()
            .await
            .map_err(|e| CapabilityError::Other(format!("Failed to flush file: {}", e)))?;

        tracing::info!(
            path = %dest.display(),
            size = bytes.len(),
            "Binary downloaded"
        );

        Ok(())
    }

    async fn replace_binary(&self, src: &PathBuf, dest: &PathBuf) -> CapabilityResult<()> {
        // Windows は実行中 exe の上書きを拒否するがリネームは許すので、旧 exe を退避してから配置する。
        #[cfg(windows)]
        let aside = set_aside_running_exe(dest)?;

        // move だと異なるファイルシステム間で失敗しうるので copy
        if let Err(e) = tokio::fs::copy(src, dest).await {
            #[cfg(windows)]
            if let Some(aside) = aside {
                let _ = std::fs::rename(&aside, dest);
            }
            return Err(CapabilityError::Other(format!(
                "Failed to copy binary: {}",
                e
            )));
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o755);
            tokio::fs::set_permissions(dest, perms)
                .await
                .map_err(|e| CapabilityError::Other(format!("Failed to set permissions: {}", e)))?;
        }

        Ok(())
    }

    #[cfg(windows)]
    async fn update_sibling_binary(
        &self,
        release: &ReleaseInfo,
        dest: &std::path::Path,
        asset_name: &str,
        label: &str,
        only_if_exists: bool,
    ) {
        if only_if_exists && !dest.exists() {
            tracing::info!(path = %dest.display(), "{label} が隣に無いため更新は skip");
            return;
        }
        let Some(asset) = release.assets.iter().find(|a| a.name == asset_name) else {
            tracing::warn!(asset = %asset_name, "release に {label} 添付物が無いため更新は skip");
            return;
        };
        let temp_path = dest.with_extension("new");
        if let Err(e) = self.download_binary(asset, &temp_path).await {
            let _ = tokio::fs::remove_file(&temp_path).await;
            tracing::warn!(error = %e, "{label} のダウンロードに失敗（CLI は更新済み）");
            return;
        }
        match self.replace_binary(&temp_path, &dest.to_path_buf()).await {
            Ok(()) => tracing::info!(path = %dest.display(), "{label} を更新"),
            Err(e) => tracing::warn!(error = %e, "{label} の差し替えに失敗（CLI は更新済み）"),
        }
        let _ = tokio::fs::remove_file(&temp_path).await;
    }

    #[cfg(windows)]
    async fn update_sibling_gui(&self, release: &ReleaseInfo, cli_path: &std::path::Path) {
        let gui_path = cli_path.with_file_name(format!("vp-app{}", std::env::consts::EXE_SUFFIX));
        let name = gui_asset_name(&current_platform_target());
        self.update_sibling_binary(release, &gui_path, &name, "GUI", true)
            .await;
    }

    /// 既存ユーザーへ届けるため、隣に `vpw.exe` が無くても配置する。
    #[cfg(windows)]
    async fn update_sibling_vpw(&self, release: &ReleaseInfo, cli_path: &std::path::Path) {
        let vpw_path = cli_path.with_file_name(format!("vpw{}", std::env::consts::EXE_SUFFIX));
        let name = vpw_asset_name(&current_platform_target());
        self.update_sibling_binary(release, &vpw_path, &name, "vpw", false)
            .await;
    }
}

impl Default for UpdateCapability {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Capability for UpdateCapability {
    fn info(&self) -> CapabilityInfo {
        CapabilityInfo::new(
            "update-capability",
            CURRENT_VERSION,
            "オートアップデート - GitHub Releasesからの更新チェック",
        )
    }

    fn state(&self) -> CapabilityState {
        self.state
    }

    async fn initialize(&mut self, _ctx: &CapabilityContext) -> CapabilityResult<()> {
        if self.state != CapabilityState::Uninitialized {
            return Err(CapabilityError::AlreadyInitialized);
        }

        self.state = CapabilityState::Initializing;

        tracing::info!(version = CURRENT_VERSION, "UpdateCapability initialized");

        self.state = CapabilityState::Idle;
        Ok(())
    }

    async fn shutdown(&mut self) -> CapabilityResult<()> {
        self.state = CapabilityState::Stopped;
        tracing::info!("UpdateCapability shutdown");
        Ok(())
    }

    fn subscriptions(&self) -> Vec<String> {
        vec!["update.*".to_string()]
    }

    async fn handle_event(
        &mut self,
        event: &CapabilityEvent,
        _ctx: &CapabilityContext,
    ) -> CapabilityResult<()> {
        if event.event_type == "update.check" {
            let _ = self.check_update().await;
        }

        Ok(())
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

fn is_newer_version(latest: &str, current: &str) -> bool {
    let parse = |v: &str| -> Option<(u32, u32, u32)> {
        let v = v.strip_prefix('v').unwrap_or(v);
        let parts: Vec<&str> = v.split('.').collect();
        if parts.len() >= 3 {
            Some((
                parts[0].parse().ok()?,
                parts[1].parse().ok()?,
                parts[2].split('-').next()?.parse().ok()?,
            ))
        } else if parts.len() == 2 {
            Some((parts[0].parse().ok()?, parts[1].parse().ok()?, 0))
        } else {
            None
        }
    };

    match (parse(latest), parse(current)) {
        (Some((l_major, l_minor, l_patch)), Some((c_major, c_minor, c_patch))) => {
            (l_major, l_minor, l_patch) > (c_major, c_minor, c_patch)
        }
        _ => false,
    }
}

const DOWNLOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

fn asset_exe_suffix(target: &str) -> &'static str {
    if target.contains("windows") {
        ".exe"
    } else {
        ""
    }
}

fn cli_asset_name(target: &str) -> String {
    format!("vp-{target}{}", asset_exe_suffix(target))
}

#[cfg(any(windows, test))]
fn gui_asset_name(target: &str) -> String {
    format!("vp-app-{target}{}", asset_exe_suffix(target))
}

#[cfg(any(windows, test))]
fn vpw_asset_name(target: &str) -> String {
    format!("vpw-{target}{}", asset_exe_suffix(target))
}

/// 完全一致のみ: 部分一致だと `vp-app-<target>.exe` や `SHA256SUMS-<target>.txt` を CLI として置いてしまう。
fn find_cli_asset<'a>(assets: &'a [AssetInfo], target: &str) -> Option<&'a AssetInfo> {
    let exact = cli_asset_name(target);
    assets.iter().find(|a| a.name == exact)
}

/// tag は退避ごとに一意にする — 前回退避した exe を旧プロセスが握っていると同名では上書きも削除もできない。
#[cfg(any(windows, test))]
fn set_aside_path(dest: &std::path::Path, tag: u128) -> PathBuf {
    let file_name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    dest.with_file_name(format!("{file_name}.old-{tag}"))
}

#[cfg(windows)]
fn set_aside_running_exe(dest: &std::path::Path) -> CapabilityResult<Option<PathBuf>> {
    if !dest.exists() {
        return Ok(None);
    }
    if let (Some(dir), Some(name)) = (dest.parent(), dest.file_name()) {
        let prefix = format!("{}.old-", name.to_string_lossy());
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(&prefix) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }
    let tag = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let aside = set_aside_path(dest, tag);
    std::fs::rename(dest, &aside).map_err(|e| {
        CapabilityError::Other(format!(
            "Failed to set aside running binary {}: {}",
            dest.display(),
            e
        ))
    })?;
    tracing::info!(aside = %aside.display(), "実行中の binary を退避");
    Ok(Some(aside))
}

fn current_platform_target() -> String {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    return "aarch64-apple-darwin".to_string();

    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    return "x86_64-apple-darwin".to_string();

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    return "x86_64-unknown-linux-gnu".to_string();

    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    return "x86_64-pc-windows-msvc".to_string();

    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64"),
    )))]
    return "unknown".to_string();
}

fn find_current_binary() -> CapabilityResult<PathBuf> {
    if let Ok(exe_path) = std::env::current_exe() {
        if let Ok(canonical) = dunce::canonicalize(&exe_path) {
            return Ok(canonical);
        }
        return Ok(exe_path);
    }

    if let Ok(output) = std::process::Command::new("which").arg("vp").output()
        && output.status.success()
    {
        let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !path.is_empty() {
            return Ok(PathBuf::from(path));
        }
    }

    let candidates = [
        dirs::home_dir().map(|h| h.join(".cargo/bin/vp")),
        Some(PathBuf::from("/usr/local/bin/vp")),
        Some(PathBuf::from("/opt/homebrew/bin/vp")),
    ];

    for candidate in candidates.into_iter().flatten() {
        if candidate.exists() {
            return Ok(candidate);
        }
    }

    Err(CapabilityError::Other(
        "Could not find vp binary path".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_newer_version() {
        assert!(is_newer_version("0.3.0", "0.2.2"));
        assert!(is_newer_version("0.2.3", "0.2.2"));
        assert!(is_newer_version("1.0.0", "0.9.9"));
        assert!(is_newer_version("v0.3.0", "0.2.2"));

        assert!(!is_newer_version("0.2.2", "0.2.2"));
        assert!(!is_newer_version("v0.2.2", "0.2.2"));

        assert!(!is_newer_version("0.2.1", "0.2.2"));
        assert!(!is_newer_version("0.1.0", "0.2.2"));
    }

    #[test]
    fn test_update_capability_new() {
        let cap = UpdateCapability::new();
        assert_eq!(cap.state(), CapabilityState::Uninitialized);
        assert_eq!(cap.current_version(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn test_cached_update_status() {
        let mut cap = UpdateCapability::new();

        assert_eq!(cap.cached_update_status(), (false, None));

        let release = |version: &str| ReleaseInfo {
            version: version.to_string(),
            tag_name: format!("v{}", version),
            name: None,
            body: None,
            published_at: None,
            html_url: String::new(),
            assets: vec![],
        };
        cap.cached_release = Some(release("999.0.0"));
        assert_eq!(
            cap.cached_update_status(),
            (true, Some("999.0.0".to_string()))
        );

        cap.cached_release = Some(release(CURRENT_VERSION));
        assert_eq!(
            cap.cached_update_status(),
            (false, Some(CURRENT_VERSION.to_string()))
        );
    }

    #[test]
    fn test_current_platform_target() {
        let target = current_platform_target();
        assert!(!target.is_empty());
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        assert_eq!(target, "aarch64-apple-darwin");
    }

    fn asset(name: &str) -> AssetInfo {
        AssetInfo {
            name: name.to_string(),
            api_url: String::new(),
            browser_download_url: String::new(),
            size: 0,
            content_type: String::new(),
        }
    }

    const WIN: &str = "x86_64-pc-windows-msvc";

    #[test]
    fn cli_asset_name_suffix_follows_target_not_host() {
        assert_eq!(cli_asset_name(WIN), "vp-x86_64-pc-windows-msvc.exe");
        assert_eq!(gui_asset_name(WIN), "vp-app-x86_64-pc-windows-msvc.exe");
        assert_eq!(vpw_asset_name(WIN), "vpw-x86_64-pc-windows-msvc.exe");
        assert_eq!(
            cli_asset_name("aarch64-apple-darwin"),
            "vp-aarch64-apple-darwin"
        );
    }

    #[test]
    fn find_cli_asset_skips_gui_asset_listed_first() {
        let assets = vec![
            asset(&format!("vp-app-{WIN}.exe")),
            asset(&format!("vp-{WIN}.exe")),
            asset("VantagePoint-0.79.0-arm64.dmg"),
        ];
        let picked = find_cli_asset(&assets, WIN).expect("CLI 添付物が選ばれるべき");
        assert!(
            picked.name.starts_with(&format!("vp-{WIN}")),
            "GUI を CLI と取り違えた: {}",
            picked.name
        );
    }

    #[test]
    fn find_cli_asset_none_when_only_gui_asset() {
        let assets = vec![asset(&format!("vp-app-{WIN}.exe"))];
        assert!(find_cli_asset(&assets, WIN).is_none());
    }

    #[test]
    fn find_cli_asset_ignores_checksum_file_listed_first() {
        let assets = vec![
            asset(&format!("SHA256SUMS-{WIN}.txt")),
            asset("VantagePoint-0.79.0-arm64.dmg"),
            asset(&format!("vp-app-{WIN}.exe")),
            asset(&format!("vp-{WIN}.exe")),
        ];
        let picked = find_cli_asset(&assets, WIN).expect("CLI 添付物が選ばれるべき");
        assert_eq!(picked.name, cli_asset_name(WIN));
    }

    #[test]
    fn find_cli_asset_none_without_exact_name() {
        let assets = vec![asset(&format!("SHA256SUMS-{WIN}.txt"))];
        assert!(find_cli_asset(&assets, WIN).is_none());
    }

    #[test]
    fn find_cli_asset_none_for_mac_dmg_only_release() {
        let assets = vec![asset("VantagePoint-0.79.0-arm64.dmg")];
        assert!(find_cli_asset(&assets, "aarch64-apple-darwin").is_none());
    }

    #[test]
    fn set_aside_path_keeps_name_and_appends_tag() {
        let dest = std::path::Path::new("bin").join("vp.exe");
        let aside = set_aside_path(&dest, 42);
        assert_eq!(aside, std::path::Path::new("bin").join("vp.exe.old-42"));
    }

    #[cfg(windows)]
    #[test]
    fn set_aside_running_exe_frees_path_while_file_is_open() {
        let dir = std::env::temp_dir().join(format!("vp-set-aside-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("vp.exe");
        std::fs::write(&dest, b"old").unwrap();
        let _held = std::fs::File::open(&dest).unwrap();

        let aside = set_aside_running_exe(&dest)
            .expect("退避できるべき")
            .expect("退避先パスが返るべき");
        assert!(aside.exists(), "退避先ファイルが存在するべき");
        assert!(!dest.exists(), "元の path が空いていない");
        std::fs::write(&dest, b"new").expect("空いた path に配置できるべき");
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");

        drop(_held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn replace_binary_restores_original_when_copy_fails() {
        let dir = std::env::temp_dir().join(format!("vp-replace-rollback-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("vpw.exe");
        std::fs::write(&dest, b"original-vpw").unwrap();
        let missing_src = dir.join("does-not-exist.new");

        let cap = UpdateCapability::new();
        let err = cap.replace_binary(&missing_src, &dest).await;
        assert!(err.is_err(), "コピー元不在なら失敗するべき");
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"original-vpw",
            "コピー失敗時は退避した元バイナリが復元されるべき"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
