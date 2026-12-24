//! Chrome for Testing discovery and downloader (ported from `src/chrome_downloader.py`).

use std::env;
use std::fs;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde_json::Value;

pub const CHROME_FOR_TESTING_API: &str =
    "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json";
pub const DEFAULT_CHROME_DIR: &str = "webdriver";

pub fn get_platform_identifier() -> Result<&'static str> {
    if cfg!(target_os = "windows") {
        if cfg!(target_pointer_width = "64") {
            Ok("win64")
        } else {
            Ok("win32")
        }
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            Ok("mac-arm64")
        } else {
            Ok("mac-x64")
        }
    } else if cfg!(target_os = "linux") {
        Ok("linux64")
    } else {
        Err(anyhow!("Unsupported platform: {}", env::consts::OS))
    }
}

pub fn get_chrome_executable_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "chrome.exe"
    } else if cfg!(target_os = "macos") {
        "Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"
    } else {
        "chrome"
    }
}

pub fn is_bundle_intact(chrome_exe: &Path) -> bool {
    if !cfg!(target_os = "macos") {
        return true;
    }
    let Some(app_dir) = chrome_exe
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
    else {
        return false;
    };
    let framework_current = app_dir
        .join("Contents")
        .join("Frameworks")
        .join("Google Chrome for Testing Framework.framework")
        .join("Versions")
        .join("Current");
    fs::symlink_metadata(framework_current)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

pub fn get_downloaded_chrome_path(base_dir: &Path) -> Option<PathBuf> {
    let platform_id = get_platform_identifier().ok()?;
    let chrome_exe = base_dir
        .join(format!("chrome-{}", platform_id))
        .join(get_chrome_executable_name());
    if chrome_exe.exists() && is_bundle_intact(&chrome_exe) {
        Some(chrome_exe)
    } else {
        None
    }
}

pub fn extract_zip(content: &[u8], dest_dir: &Path) -> Result<()> {
    let reader = Cursor::new(content);
    let mut archive = zip::ZipArchive::new(reader)?;
    for i in 0..archive.len() {
        let mut file = archive.by_index(i)?;
        let Some(rel_path) = file.enclosed_name() else {
            continue;
        };
        let out_path = dest_dir.join(rel_path);

        if file.is_dir() {
            fs::create_dir_all(&out_path)?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)?;
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = file.unix_mode().unwrap_or(0);
            let is_symlink = (mode & 0o170000) == 0o120000;
            if is_symlink {
                let mut target_buf = String::new();
                io::Read::read_to_string(&mut file, &mut target_buf)?;
                let _ = fs::remove_file(&out_path);
                std::os::unix::fs::symlink(target_buf, &out_path)?;
                continue;
            }
            let mut out_file = fs::File::create(&out_path)?;
            io::copy(&mut file, &mut out_file)?;
            if mode != 0 {
                let _ = fs::set_permissions(&out_path, fs::Permissions::from_mode(mode & 0o7777));
            }
        }

        #[cfg(not(unix))]
        {
            let mut out_file = fs::File::create(&out_path)?;
            io::copy(&mut file, &mut out_file)?;
        }
    }
    Ok(())
}

pub async fn get_chrome_download_info(no_ssl: bool) -> Result<(String, String)> {
    let api_url = if no_ssl {
        CHROME_FOR_TESTING_API.replace("https://", "http://")
    } else {
        CHROME_FOR_TESTING_API.to_string()
    };
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;
    let data: Value = client.get(&api_url).send().await?.error_for_status()?.json().await?;
    let stable = data
        .get("channels")
        .and_then(|c| c.get("Stable"))
        .ok_or_else(|| anyhow!("Missing Stable channel in Chrome for Testing API"))?;
    let version = stable
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let downloads = stable
        .get("downloads")
        .and_then(|d| d.get("chrome"))
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("No Chrome downloads found in API response"))?;

    let platform_id = get_platform_identifier()?;
    for item in downloads {
        if item.get("platform").and_then(Value::as_str) == Some(platform_id) {
            if let Some(url) = item.get("url").and_then(Value::as_str) {
                return Ok((url.to_string(), version));
            }
        }
    }
    Err(anyhow!("No Chrome download found for platform: {}", platform_id))
}

pub async fn download_chrome(download_dir: &Path, no_ssl: bool) -> Result<PathBuf> {
    if let Some(existing) = get_downloaded_chrome_path(download_dir) {
        return Ok(existing);
    }
    let (url, version) = get_chrome_download_info(no_ssl).await?;
    let platform_id = get_platform_identifier()?;
    println!(
        "[Chrome Downloader] Downloading Chrome {} for {}...",
        version, platform_id
    );
    fs::create_dir_all(download_dir)?;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .build()?;
    let mut last_err = None;
    let mut bytes = None;
    for attempt in 0..3 {
        let target_url = if attempt > 0 && no_ssl {
            url.replace("https://", "http://")
        } else {
            url.clone()
        };
        match client.get(&target_url).send().await {
            Ok(resp) => match resp.error_for_status() {
                Ok(ok_resp) => match ok_resp.bytes().await {
                    Ok(b) => {
                        bytes = Some(b);
                        break;
                    }
                    Err(e) => last_err = Some(anyhow!(e)),
                },
                Err(e) => last_err = Some(anyhow!(e)),
            },
            Err(e) => last_err = Some(anyhow!(e)),
        }
    }
    let content = bytes.ok_or_else(|| {
        last_err.unwrap_or_else(|| anyhow!("All Chrome download attempts failed"))
    })?;

    let chrome_dir = download_dir.join(format!("chrome-{}", platform_id));
    if chrome_dir.exists() {
        let _ = fs::remove_dir_all(&chrome_dir);
    }
    extract_zip(&content, download_dir)?;

    get_downloaded_chrome_path(download_dir)
        .ok_or_else(|| anyhow!("Chrome extraction succeeded but executable not found"))
}

fn is_executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|m| (m.permissions().mode() & 0o111) != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn find_system_chrome() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if cfg!(target_os = "windows") {
        for var in [
            "PROGRAMFILES",
            "PROGRAMFILES(X86)",
            "LOCALAPPDATA",
            "PROGRAMW6432",
        ] {
            if let Ok(base) = env::var(var) {
                for subdir in [
                    "Google/Chrome/Application",
                    "Google/Chrome Beta/Application",
                    "Google/Chrome Canary/Application",
                ] {
                    candidates.push(PathBuf::from(&base).join(subdir).join("chrome.exe"));
                }
            }
        }
    } else {
        if let Some(path_var) = env::var_os("PATH") {
            for dir in env::split_paths(&path_var) {
                for name in [
                    "google-chrome",
                    "chromium",
                    "chromium-browser",
                    "chrome",
                    "google-chrome-stable",
                ] {
                    candidates.push(dir.join(name));
                }
            }
        }
        if cfg!(target_os = "macos") {
            candidates.push(PathBuf::from(
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            ));
            candidates.push(PathBuf::from(
                "/Applications/Chromium.app/Contents/MacOS/Chromium",
            ));
        }
    }

    candidates.into_iter().find(|p| is_executable(p))
}

pub async fn ensure_chrome_available(download_dir: &Path, no_ssl: bool) -> Result<PathBuf> {
    if let Some(sys_chrome) = find_system_chrome() {
        return Ok(sys_chrome);
    }
    if let Some(dl_chrome) = get_downloaded_chrome_path(download_dir) {
        return Ok(dl_chrome);
    }
    println!("[Chrome Downloader] Chrome not found on system, downloading Chrome for Testing...");
    download_chrome(download_dir, no_ssl).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_platform_identifier_and_system_chrome() {
        let id = get_platform_identifier().expect("platform identifier");
        assert!(!id.is_empty());
        // On this VM, google-chrome is installed
        let chrome = find_system_chrome();
        assert!(chrome.is_some());
    }
}
