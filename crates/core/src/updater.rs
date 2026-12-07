//! GitHub Releases version checker and cross-platform self-updater.

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use reqwest::header::{ACCEPT, USER_AGENT};
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, CoreResult};
use crate::settings::validate_github_repo;

/// Running application version compiled into `narratide-core`.
pub const CURRENT_APP_VERSION: &str = env!("CARGO_PKG_VERSION");

const KNOWN_BINARY_NAMES: &[&str] = &[
    "narratide",
    "narratide.exe",
    "narratide-desktop",
    "narratide-desktop.exe",
];

/// GitHub Release asset metadata returned by `/repos/{owner}/{repo}/releases/latest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Deserialize)]
struct GithubReleasePayload {
    tag_name: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    published_at: String,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

/// Result of comparing the current version against the latest GitHub Release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub tag_name: String,
    pub update_available: bool,
    pub release_name: String,
    pub release_notes: String,
    pub release_url: String,
    pub published_at: String,
    pub asset_name: Option<String>,
    pub asset_download_url: Option<String>,
    pub asset_size: Option<u64>,
}

/// Outcome of downloading and installing a release archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateInstallResult {
    pub updated: bool,
    pub previous_version: String,
    pub new_version: String,
    pub installed_files: Vec<String>,
    pub restart_required: bool,
    pub message: String,
}

/// Parsed SemVer 2.0.0 version tuple.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl Ord for ParsedSemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for ParsedSemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Parses a version string such as `"0.3.0"`, `"v0.3.0"`, or `"v1.0.0-rc.1"`.
pub fn parse_semver(raw: &str) -> CoreResult<ParsedSemVer> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let without_build = trimmed.split('+').next().unwrap_or("");
    let (core_part, pre_part) = match without_build.split_once('-') {
        Some((core, pre)) => (
            core,
            (!pre.trim().is_empty()).then(|| pre.trim().to_string()),
        ),
        None => (without_build, None),
    };

    let mut nums = core_part.split('.');
    let major = nums
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| CoreError::Validation(format!("invalid semver '{raw}'")))?;
    let minor = nums
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| CoreError::Validation(format!("invalid semver '{raw}'")))?;
    let patch = nums
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| CoreError::Validation(format!("invalid semver '{raw}'")))?;
    if nums.next().is_some() {
        return Err(CoreError::Validation(format!("invalid semver '{raw}'")));
    }

    Ok(ParsedSemVer {
        major,
        minor,
        patch,
        pre: pre_part,
    })
}

/// Returns `true` if `candidate` is strictly newer than `current`.
pub fn is_newer_version(current: &str, candidate: &str) -> CoreResult<bool> {
    let cur = parse_semver(current)?;
    let cand = parse_semver(candidate)?;
    Ok(cand > cur)
}

/// Selects the release archive asset matching `target_os` (`"windows"`, `"macos"`, `"linux"`).
pub fn select_release_asset_for_os<'a>(
    assets: &'a [ReleaseAsset],
    target_os: &str,
) -> Option<&'a ReleaseAsset> {
    let lower_os = target_os.to_ascii_lowercase();
    match lower_os.as_str() {
        "windows" => assets
            .iter()
            .find(|a| {
                let n = a.name.to_ascii_lowercase();
                n.contains("windows-x86_64") && n.ends_with(".zip")
            })
            .or_else(|| {
                assets.iter().find(|a| {
                    let n = a.name.to_ascii_lowercase();
                    n.contains("windows") && n.ends_with(".zip")
                })
            }),
        "macos" => assets
            .iter()
            .find(|a| {
                let n = a.name.to_ascii_lowercase();
                n.contains("macos-universal") && (n.ends_with(".tar.gz") || n.ends_with(".zip"))
            })
            .or_else(|| {
                assets.iter().find(|a| {
                    let n = a.name.to_ascii_lowercase();
                    n.contains("macos") && (n.ends_with(".tar.gz") || n.ends_with(".zip"))
                })
            }),
        "linux" => assets
            .iter()
            .find(|a| {
                let n = a.name.to_ascii_lowercase();
                n.contains("linux-x86_64") && n.ends_with(".tar.gz")
            })
            .or_else(|| {
                assets.iter().find(|a| {
                    let n = a.name.to_ascii_lowercase();
                    n.contains("linux") && n.ends_with(".tar.gz")
                })
            }),
        _ => None,
    }
}

/// Queries GitHub Releases `/repos/{github_repo}/releases/latest` for a newer version.
pub async fn check_for_update(github_repo: &str) -> CoreResult<UpdateCheckResult> {
    check_for_update_with_base(github_repo, "https://api.github.com", CURRENT_APP_VERSION).await
}

/// Queries a configurable GitHub API base URL (used by unit tests with a mock HTTP server).
pub async fn check_for_update_with_base(
    github_repo: &str,
    api_base_url: &str,
    current_version: &str,
) -> CoreResult<UpdateCheckResult> {
    validate_github_repo(github_repo)?;
    let base = api_base_url.trim_end_matches('/');
    let url = format!("{base}/repos/{}/releases/latest", github_repo.trim());

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(15))
        .build()?;

    let resp = client
        .get(&url)
        .header(USER_AGENT, format!("Narratide/{current_version}"))
        .header(ACCEPT, "application/vnd.github+json")
        .send()
        .await?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(CoreError::LlmApi {
            status: status.as_u16(),
            body: format!("GitHub release check failed ({url}): {body}"),
        });
    }

    let payload: GithubReleasePayload = resp.json().await?;
    let latest_version = payload
        .tag_name
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_string();
    let update_available = is_newer_version(current_version, &payload.tag_name)?;
    let selected = select_release_asset_for_os(&payload.assets, std::env::consts::OS);

    Ok(UpdateCheckResult {
        current_version: current_version.to_string(),
        latest_version,
        tag_name: payload.tag_name,
        update_available,
        release_name: payload.name,
        release_notes: payload.body,
        release_url: payload.html_url,
        published_at: payload.published_at,
        asset_name: selected.map(|a| a.name.clone()),
        asset_download_url: selected.map(|a| a.browser_download_url.clone()),
        asset_size: selected.map(|a| a.size),
    })
}

/// Downloads the matching release archive from `check` and replaces the running binary.
pub async fn download_and_apply_update(
    check: &UpdateCheckResult,
) -> CoreResult<UpdateInstallResult> {
    let exe_path = std::env::current_exe()?;
    download_and_apply_update_for_exe(check, &exe_path).await
}

/// Downloads the release archive and updates `target_exe` (and sibling Narratide binaries
/// residing in the same directory).
pub async fn download_and_apply_update_for_exe(
    check: &UpdateCheckResult,
    target_exe: &Path,
) -> CoreResult<UpdateInstallResult> {
    if !check.update_available {
        return Ok(UpdateInstallResult {
            updated: false,
            previous_version: check.current_version.clone(),
            new_version: check.latest_version.clone(),
            installed_files: Vec::new(),
            restart_required: false,
            message: "Already running the latest version.".to_string(),
        });
    }

    let download_url = check.asset_download_url.as_deref().ok_or_else(|| {
        CoreError::NotFound(format!(
            "no release archive asset found for OS '{}'",
            std::env::consts::OS
        ))
    })?;
    let asset_name = check
        .asset_name
        .as_deref()
        .unwrap_or("narratide-update.zip");

    let exe_dir = target_exe.parent().ok_or_else(|| {
        CoreError::Validation(format!(
            "executable '{}' has no parent directory",
            target_exe.display()
        ))
    })?;

    let staging_root = pick_staging_dir(exe_dir)?;
    let _cleanup_guard = StagingDirGuard(staging_root.clone());

    let safe_asset_name = Path::new(asset_name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("update.zip");
    let archive_path = staging_root.join(safe_asset_name);
    let extract_dir = staging_root.join("extracted");
    fs::create_dir_all(&extract_dir)?;

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(180))
        .build()?;

    let resp = client
        .get(download_url)
        .header(USER_AGENT, format!("Narratide/{}", check.current_version))
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(CoreError::LlmApi {
            status: status.as_u16(),
            body: format!("Failed to download update asset: {body}"),
        });
    }
    let bytes = resp.bytes().await?;
    fs::write(&archive_path, &bytes)?;

    extract_archive(&archive_path, &extract_dir)?;

    let discovered = collect_known_binaries(&extract_dir)?;
    if discovered.is_empty() {
        return Err(CoreError::NotFound(
            "downloaded archive did not contain any Narratide executable".to_string(),
        ));
    }

    let current_exe_name = target_exe
        .file_name()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    let mut installed_files = Vec::new();
    for (bin_name, new_bin_path) in &discovered {
        let lower = bin_name.to_ascii_lowercase();
        let dest = exe_dir.join(bin_name);
        let is_target = lower == current_exe_name;
        if is_target || dest.exists() {
            replace_binary(new_bin_path, &dest)?;
            installed_files.push(dest.display().to_string());
        }
    }

    // If the running binary had a custom name (e.g. during tests), replace it using the
    // first matching executable from the archive.
    if installed_files.is_empty() {
        let (_, first_bin) = &discovered[0];
        replace_binary(first_bin, target_exe)?;
        installed_files.push(target_exe.display().to_string());
    }

    Ok(UpdateInstallResult {
        updated: true,
        previous_version: check.current_version.clone(),
        new_version: check.latest_version.clone(),
        installed_files,
        restart_required: true,
        message: format!(
            "Updated from {} to {}. Please restart the application to use the new version.",
            check.current_version, check.latest_version
        ),
    })
}

/// Removes leftover `*.old` executable backups created during prior Windows updates.
pub fn cleanup_old_binaries() {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cleanup_old_binaries_in_dir(dir);
        }
    }
}

/// Resolves the executable path to launch when restarting after an in-place update.
///
/// On Windows, `replace_binary` renames the active executable to `<name>.old` and
/// writes the new executable to `<name>`. On Linux, `/proc/self/exe` can carry a
/// `" (deleted)"` suffix after replacement. When the newly installed binary exists
/// alongside those suffixes, this returns the updated executable path.
pub fn resolve_restart_executable(current_exe: &Path) -> PathBuf {
    let Some(parent) = current_exe.parent() else {
        return current_exe.to_path_buf();
    };
    let Some(name) = current_exe.file_name().and_then(|s| s.to_str()) else {
        return current_exe.to_path_buf();
    };

    if let Some(stripped) = name.strip_suffix(" (deleted)") {
        let candidate = parent.join(stripped);
        if candidate.is_file() {
            return candidate;
        }
    }

    if name.len() > 4 && name[name.len() - 4..].eq_ignore_ascii_case(".old") {
        let candidate = parent.join(&name[..name.len() - 4]);
        if candidate.is_file() {
            return candidate;
        }
    }

    current_exe.to_path_buf()
}

/// Removes `<known_binary>.old` files inside `dir` (best-effort).
pub fn cleanup_old_binaries_in_dir(dir: &Path) {
    for name in KNOWN_BINARY_NAMES {
        let old = dir.join(format!("{name}.old"));
        if old.is_file() {
            let _ = fs::remove_file(old);
        }
    }
}

fn pick_staging_dir(exe_dir: &Path) -> CoreResult<PathBuf> {
    let dir_name = format!(".narratide_update_tmp_{}", std::process::id());
    let preferred = exe_dir.join(&dir_name);
    if fs::create_dir_all(&preferred).is_ok() {
        return Ok(preferred);
    }
    let fallback = std::env::temp_dir().join(&dir_name);
    fs::create_dir_all(&fallback)?;
    Ok(fallback)
}

struct StagingDirGuard(PathBuf);

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn extract_archive(archive_path: &Path, extract_dir: &Path) -> CoreResult<()> {
    let lower = archive_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if lower.ends_with(".zip") {
        #[cfg(target_os = "windows")]
        let output = {
            let src = archive_path.display().to_string().replace('\'', "''");
            let dst = extract_dir.display().to_string().replace('\'', "''");
            Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    &format!(
                        "$ProgressPreference = 'SilentlyContinue'; Add-Type -AssemblyName System.IO.Compression.FileSystem; [System.IO.Compression.ZipFile]::ExtractToDirectory('{src}', '{dst}')"
                    ),
                ])
                .output()?
        };

        #[cfg(not(target_os = "windows"))]
        let output = Command::new("unzip")
            .arg("-o")
            .arg(archive_path)
            .arg("-d")
            .arg(extract_dir)
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(CoreError::InvalidState(format!(
                "failed to extract zip archive: {stderr}"
            )));
        }
        Ok(())
    } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        let output = Command::new("tar")
            .arg("-xzf")
            .arg(archive_path)
            .arg("-C")
            .arg(extract_dir)
            .output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(CoreError::InvalidState(format!(
                "failed to extract tar.gz archive: {stderr}"
            )));
        }
        Ok(())
    } else {
        Err(CoreError::Validation(format!(
            "unsupported update archive format '{}'",
            archive_path.display()
        )))
    }
}

fn collect_known_binaries(root: &Path) -> CoreResult<Vec<(String, PathBuf)>> {
    let mut found: Vec<(String, PathBuf)> = Vec::new();
    let mut seen_names = std::collections::HashSet::<String>::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                let lower = name.to_ascii_lowercase();
                if KNOWN_BINARY_NAMES.contains(&lower.as_str()) && seen_names.insert(lower) {
                    found.push((name.to_string(), path));
                }
            }
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(found)
}

fn replace_binary(new_bin: &Path, dest: &Path) -> CoreResult<()> {
    let parent = dest.parent().ok_or_else(|| {
        CoreError::Validation(format!("destination '{}' has no parent", dest.display()))
    })?;
    fs::create_dir_all(parent)?;

    let staged_dest = parent.join(format!(
        ".{}.new.{}",
        dest.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("narratide"),
        std::process::id()
    ));
    fs::copy(new_bin, &staged_dest)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&staged_dest)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&staged_dest, perms)?;
        fs::rename(&staged_dest, dest)?;
    }

    #[cfg(windows)]
    {
        if dest.exists() {
            let old_path = parent.join(format!(
                "{}.old",
                dest.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("narratide.exe")
            ));
            if old_path.exists() {
                let _ = fs::remove_file(&old_path);
            }
            fs::rename(dest, &old_path)?;
        }
        if let Err(err) = fs::rename(&staged_dest, dest) {
            let _ = fs::remove_file(&staged_dest);
            return Err(CoreError::Io(err));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 2048];
        loop {
            let n = stream.read(&mut tmp).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&buf).to_string()
    }

    #[test]
    fn semver_comparison_handles_v_prefix_and_prereleases() {
        assert!(is_newer_version("0.2.0", "v0.3.0").unwrap());
        assert!(is_newer_version("0.3.0", "0.3.1").unwrap());
        assert!(is_newer_version("0.3.0-rc.1", "0.3.0").unwrap());
        assert!(!is_newer_version("0.3.0", "v0.3.0").unwrap());
        assert!(!is_newer_version("0.3.0", "v0.2.9").unwrap());
        assert!(!is_newer_version("0.3.0", "0.3.0-beta.1").unwrap());
    }

    #[test]
    fn selects_matching_os_release_asset() {
        let assets = vec![
            ReleaseAsset {
                name: "narratide-v0.3.0-windows-x86_64.zip".to_string(),
                browser_download_url: "https://example.test/win.zip".to_string(),
                size: 100,
            },
            ReleaseAsset {
                name: "narratide-v0.3.0-macos-universal.tar.gz".to_string(),
                browser_download_url: "https://example.test/mac.tar.gz".to_string(),
                size: 200,
            },
            ReleaseAsset {
                name: "narratide-v0.3.0-linux-x86_64.tar.gz".to_string(),
                browser_download_url: "https://example.test/linux.tar.gz".to_string(),
                size: 300,
            },
        ];

        assert_eq!(
            select_release_asset_for_os(&assets, "windows")
                .unwrap()
                .name,
            "narratide-v0.3.0-windows-x86_64.zip"
        );
        assert_eq!(
            select_release_asset_for_os(&assets, "macos").unwrap().name,
            "narratide-v0.3.0-macos-universal.tar.gz"
        );
        assert_eq!(
            select_release_asset_for_os(&assets, "linux").unwrap().name,
            "narratide-v0.3.0-linux-x86_64.tar.gz"
        );
    }

    #[tokio::test]
    async fn check_for_update_against_mock_github_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let req = read_http_request(&mut sock).await;
                assert!(req.starts_with("GET /repos/Othkkartho/NarratideProject/releases/latest"));

                let payload = serde_json::json!({
                    "tag_name": "v0.4.0",
                    "name": "Narratide v0.4.0",
                    "body": "Release notes here",
                    "html_url": "https://github.com/Othkkartho/NarratideProject/releases/tag/v0.4.0",
                    "published_at": "2026-12-05T10:00:00Z",
                    "assets": [
                        {
                            "name": "narratide-v0.4.0-windows-x86_64.zip",
                            "browser_download_url": "https://example.test/win.zip",
                            "size": 1024
                        },
                        {
                            "name": "narratide-v0.4.0-linux-x86_64.tar.gz",
                            "browser_download_url": "https://example.test/linux.tar.gz",
                            "size": 1024
                        },
                        {
                            "name": "narratide-v0.4.0-macos-universal.tar.gz",
                            "browser_download_url": "https://example.test/mac.tar.gz",
                            "size": 1024
                        }
                    ]
                })
                .to_string();

                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let base = format!("http://{addr}");
        let res_newer = check_for_update_with_base("Othkkartho/NarratideProject", &base, "0.3.0")
            .await
            .unwrap();
        assert!(res_newer.update_available);
        assert_eq!(res_newer.latest_version, "0.4.0");
        assert!(res_newer.asset_download_url.is_some());

        let res_same = check_for_update_with_base("Othkkartho/NarratideProject", &base, "0.4.0")
            .await
            .unwrap();
        assert!(!res_same.update_available);
    }

    #[tokio::test]
    async fn download_and_apply_update_replaces_target_binary_in_tempdir() {
        let tmp = tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        let app_dir = tmp.path().join("app");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&app_dir).unwrap();

        #[cfg(target_os = "windows")]
        let (bin_name, archive_name) = ("narratide.exe", "narratide-v0.4.0-windows-x86_64.zip");
        #[cfg(not(target_os = "windows"))]
        let (bin_name, archive_name) = ("narratide", "narratide-v0.4.0-linux-x86_64.tar.gz");

        let new_bin_src = src_dir.join(bin_name);
        fs::write(&new_bin_src, b"NEW_BINARY_V040").unwrap();
        let archive_path = tmp.path().join(archive_name);

        #[cfg(target_os = "windows")]
        {
            let src_s = new_bin_src.display().to_string().replace('\'', "''");
            let dst_s = archive_path.display().to_string().replace('\'', "''");
            let status = Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    &format!(
                        "$ProgressPreference = 'SilentlyContinue'; Compress-Archive -LiteralPath '{src_s}' -DestinationPath '{dst_s}' -Force"
                    ),
                ])
                .status()
                .unwrap();
            assert!(status.success());
        }
        #[cfg(not(target_os = "windows"))]
        {
            let status = Command::new("tar")
                .arg("-czf")
                .arg(&archive_path)
                .arg("-C")
                .arg(&src_dir)
                .arg(bin_name)
                .status()
                .unwrap();
            assert!(status.success());
        }

        let archive_bytes = fs::read(&archive_path).unwrap();
        let target_exe = app_dir.join(bin_name);
        fs::write(&target_exe, b"OLD_BINARY_V030").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let archive_bytes_srv = archive_bytes.clone();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut sock).await;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                archive_bytes_srv.len()
            );
            sock.write_all(header.as_bytes()).await.unwrap();
            sock.write_all(&archive_bytes_srv).await.unwrap();
        });

        let check = UpdateCheckResult {
            current_version: "0.3.0".to_string(),
            latest_version: "0.4.0".to_string(),
            tag_name: "v0.4.0".to_string(),
            update_available: true,
            release_name: "v0.4.0".to_string(),
            release_notes: String::new(),
            release_url: String::new(),
            published_at: String::new(),
            asset_name: Some(archive_name.to_string()),
            asset_download_url: Some(format!("http://{addr}/{archive_name}")),
            asset_size: Some(archive_bytes.len() as u64),
        };

        let result = download_and_apply_update_for_exe(&check, &target_exe)
            .await
            .unwrap();
        assert!(result.updated);
        assert!(result.restart_required);
        assert_eq!(fs::read(&target_exe).unwrap(), b"NEW_BINARY_V040");

        #[cfg(target_os = "windows")]
        {
            assert!(app_dir.join("narratide.exe.old").is_file());
            cleanup_old_binaries_in_dir(&app_dir);
            assert!(!app_dir.join("narratide.exe.old").exists());
        }
    }

    #[test]
    fn resolves_restart_executable_after_old_rename_and_deleted_suffix() {
        let tmp = tempdir().unwrap();
        let new_exe = tmp.path().join("narratide-desktop.exe");
        let old_exe = tmp.path().join("narratide-desktop.exe.old");
        fs::write(&new_exe, b"NEW").unwrap();
        fs::write(&old_exe, b"OLD").unwrap();

        assert_eq!(resolve_restart_executable(&old_exe), new_exe);
        assert_eq!(resolve_restart_executable(&new_exe), new_exe);

        let unix_new = tmp.path().join("narratide-desktop");
        let unix_deleted = tmp.path().join("narratide-desktop (deleted)");
        fs::write(&unix_new, b"NEW").unwrap();
        assert_eq!(resolve_restart_executable(&unix_deleted), unix_new);
    }
}
