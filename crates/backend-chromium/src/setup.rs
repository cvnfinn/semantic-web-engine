use crate::discovery::{is_executable_file, read_managed_manifest, ManagedBrowserManifest};
use serde::Deserialize;
use std::io::Write;
use std::path::{Path, PathBuf};

const CFT_API_URL: &str =
    "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupVariant {
    ChromeHeadlessShell,
    Chrome,
}

impl SetupVariant {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChromeHeadlessShell => "chrome-headless-shell",
            Self::Chrome => "chrome",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SetupResult {
    pub variant: String,
    pub version: String,
    pub platform: String,
    pub executable_path: PathBuf,
    pub already_installed: bool,
}

#[derive(Debug, Deserialize)]
struct CftResponse {
    channels: CftChannels,
}

#[derive(Debug, Deserialize)]
struct CftChannels {
    #[serde(rename = "Stable")]
    stable: CftChannel,
}

#[derive(Debug, Deserialize)]
struct CftChannel {
    version: String,
    downloads: CftDownloads,
}

#[derive(Debug, Deserialize)]
struct CftDownloads {
    #[serde(default)]
    chrome: Vec<CftDownloadEntry>,
    #[serde(default, rename = "chrome-headless-shell")]
    chrome_headless_shell: Vec<CftDownloadEntry>,
}

#[derive(Debug, Deserialize)]
struct CftDownloadEntry {
    platform: String,
    url: String,
}

pub fn current_cft_platform() -> Result<&'static str, String> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Ok("mac-arm64"),
        ("macos", "x86_64") => Ok("mac-x64"),
        ("linux", "x86_64") => Ok("linux64"),
        ("windows", "x86_64") => Ok("win64"),
        (os, arch) => Err(format!(
            "Chrome-for-Testing official prebuilt binaries are not published for {os}/{arch}; install system Chromium/Chrome and pass --chrome-path or SWE_CHROME_PATH"
        )),
    }
}

/// Downloads and installs a pinned Chrome-for-Testing binary into `browsers_dir`.
pub async fn install_chrome_for_testing(
    browsers_dir: &Path,
    variant: SetupVariant,
    force: bool,
) -> Result<SetupResult, String> {
    if !force {
        if let Some(existing) = read_managed_manifest(browsers_dir) {
            if existing.variant == variant.as_str() && is_executable_file(&existing.executable_path)
            {
                return Ok(SetupResult {
                    variant: existing.variant,
                    version: existing.version,
                    platform: existing.platform,
                    executable_path: existing.executable_path,
                    already_installed: true,
                });
            }
        }
    }

    let platform = current_cft_platform()?;
    let client = reqwest::Client::builder()
        .user_agent(concat!("semantic-web-engine/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("failed to build HTTP client: {e}"))?;

    let meta: CftResponse = client
        .get(CFT_API_URL)
        .send()
        .await
        .map_err(|e| format!("failed to fetch Chrome-for-Testing manifest: {e}"))?
        .error_for_status()
        .map_err(|e| format!("Chrome-for-Testing manifest HTTP error: {e}"))?
        .json()
        .await
        .map_err(|e| format!("failed to parse Chrome-for-Testing manifest: {e}"))?;

    let version = meta.channels.stable.version;
    let entries = match variant {
        SetupVariant::ChromeHeadlessShell => &meta.channels.stable.downloads.chrome_headless_shell,
        SetupVariant::Chrome => &meta.channels.stable.downloads.chrome,
    };
    let download_url = entries
        .iter()
        .find(|e| e.platform == platform)
        .map(|e| e.url.clone())
        .ok_or_else(|| {
            format!(
                "no download found for {} on platform {}",
                variant.as_str(),
                platform
            )
        })?;

    std::fs::create_dir_all(browsers_dir)
        .map_err(|e| format!("failed to create {}: {e}", browsers_dir.display()))?;

    let install_root = browsers_dir.join(format!("{}-{}-{}", variant.as_str(), version, platform));
    if install_root.exists() {
        let _ = std::fs::remove_dir_all(&install_root);
    }
    std::fs::create_dir_all(&install_root)
        .map_err(|e| format!("failed to create {}: {e}", install_root.display()))?;

    let mut resp = client
        .get(&download_url)
        .send()
        .await
        .map_err(|e| format!("failed to download {download_url}: {e}"))?
        .error_for_status()
        .map_err(|e| format!("download HTTP error for {download_url}: {e}"))?;

    let tmp_zip = browsers_dir.join(format!(".download-{}.zip", std::process::id()));
    let write_res: Result<(), String> = async {
        let mut f = std::fs::File::create(&tmp_zip)
            .map_err(|e| format!("failed to create temp zip: {e}"))?;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("failed to stream download chunk: {e}"))?
        {
            f.write_all(&chunk)
                .map_err(|e| format!("failed to write temp zip: {e}"))?;
        }
        f.flush()
            .map_err(|e| format!("failed to flush temp zip: {e}"))?;
        Ok(())
    }
    .await;
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_zip);
        return Err(e);
    }

    let extract_res = extract_zip_safely(&tmp_zip, &install_root);
    let _ = std::fs::remove_file(&tmp_zip);
    extract_res?;

    let executable_path = find_installed_binary(&install_root, variant).ok_or_else(|| {
        format!(
            "extracted archive to {}, but could not locate executable for {}",
            install_root.display(),
            variant.as_str()
        )
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(&executable_path) {
            let mut perms = meta.permissions();
            perms.set_mode(perms.mode() | 0o755);
            let _ = std::fs::set_permissions(&executable_path, perms);
        }
    }

    let manifest = ManagedBrowserManifest {
        variant: variant.as_str().to_string(),
        version: version.clone(),
        platform: platform.to_string(),
        executable_path: executable_path.clone(),
    };
    let manifest_json = serde_json::to_string_pretty(&manifest)
        .map_err(|e| format!("failed to serialize browser manifest: {e}"))?;
    std::fs::write(browsers_dir.join("current.json"), manifest_json)
        .map_err(|e| format!("failed to write current.json: {e}"))?;

    Ok(SetupResult {
        variant: variant.as_str().to_string(),
        version,
        platform: platform.to_string(),
        executable_path,
        already_installed: false,
    })
}

#[cfg(unix)]
fn validate_symlink_target(
    dest_root: &Path,
    link_path: &Path,
    target: &Path,
) -> Result<(), String> {
    use std::path::Component;
    if target.is_absolute() {
        return Err(format!(
            "zip symlink `{}` points to absolute path `{}`",
            link_path.display(),
            target.display()
        ));
    }
    let rel_parent = link_path
        .parent()
        .and_then(|p| p.strip_prefix(dest_root).ok())
        .unwrap_or(Path::new(""));
    let mut depth: i32 = 0;
    for comp in rel_parent.components().chain(target.components()) {
        match comp {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return Err(format!(
                        "zip symlink `{}` escapes extraction root via `{}`",
                        link_path.display(),
                        target.display()
                    ));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "zip symlink `{}` contains root/prefix component",
                    link_path.display()
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn extract_zip_safely(zip_path: &Path, dest: &Path) -> Result<(), String> {
    let file = std::fs::File::open(zip_path).map_err(|e| format!("open zip error: {e}"))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("invalid zip archive: {e}"))?;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("zip entry read error: {e}"))?;
        let Some(rel) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
            return Err("zip archive contains unsafe path traversal entry".into());
        };
        let out_path = dest.join(rel);

        #[cfg(unix)]
        let is_symlink = entry.is_symlink()
            || entry
                .unix_mode()
                .is_some_and(|m| (m & 0o170000) == 0o120000);
        #[cfg(not(unix))]
        let is_symlink = false;

        if entry.is_dir() {
            std::fs::create_dir_all(&out_path)
                .map_err(|e| format!("mkdir {} failed: {e}", out_path.display()))?;
        } else if is_symlink {
            #[cfg(unix)]
            {
                use std::io::Read;
                let mut target_str = String::new();
                entry.read_to_string(&mut target_str).map_err(|e| {
                    format!("read symlink entry {} failed: {e}", out_path.display())
                })?;
                let target_trimmed = target_str.trim_end_matches(['\0', '\r', '\n']);
                validate_symlink_target(dest, &out_path, Path::new(target_trimmed))?;
                if let Some(parent) = out_path.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("mkdir {} failed: {e}", parent.display()))?;
                }
                if out_path.symlink_metadata().is_ok() {
                    let _ = std::fs::remove_file(&out_path);
                }
                std::os::unix::fs::symlink(target_trimmed, &out_path).map_err(|e| {
                    format!(
                        "create symlink {} -> {} failed: {e}",
                        out_path.display(),
                        target_trimmed
                    )
                })?;
            }
        } else {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("mkdir {} failed: {e}", parent.display()))?;
            }
            let mut out_file = std::fs::File::create(&out_path)
                .map_err(|e| format!("create {} failed: {e}", out_path.display()))?;
            std::io::copy(&mut entry, &mut out_file)
                .map_err(|e| format!("extract {} failed: {e}", out_path.display()))?;
            #[cfg(unix)]
            if let Some(mode) = entry.unix_mode() {
                use std::os::unix::fs::PermissionsExt;
                let perm = (mode & 0o777) | 0o600;
                let _ = std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(perm));
            }
        }
    }
    Ok(())
}

fn find_installed_binary(root: &Path, variant: SetupVariant) -> Option<PathBuf> {
    let target_names: &[&str] = match (std::env::consts::OS, variant) {
        ("macos", SetupVariant::ChromeHeadlessShell) => &["chrome-headless-shell"],
        ("macos", SetupVariant::Chrome) => &["Google Chrome for Testing"],
        ("linux", SetupVariant::ChromeHeadlessShell) => &["chrome-headless-shell"],
        ("linux", SetupVariant::Chrome) => &["chrome"],
        ("windows", SetupVariant::ChromeHeadlessShell) => &["chrome-headless-shell.exe"],
        ("windows", SetupVariant::Chrome) => &["chrome.exe"],
        _ => &["chrome-headless-shell", "chrome"],
    };

    fn walk(dir: &Path, names: &[&str], depth: usize) -> Option<PathBuf> {
        if depth > 8 {
            return None;
        }
        let entries = std::fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            // Never recurse into symlinked directories (e.g. macOS Framework Versions/Current).
            if ft.is_symlink() {
                continue;
            }
            let p = entry.path();
            if ft.is_file() {
                if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
                    if names.contains(&fname) {
                        return Some(p);
                    }
                }
            } else if ft.is_dir() {
                if let Some(found) = walk(&p, names, depth + 1) {
                    return Some(found);
                }
            }
        }
        None
    }

    walk(root, target_names, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    #[test]
    #[cfg(unix)]
    fn extract_zip_preserves_valid_unix_symlinks_and_rejects_escapes() {
        let tmp = tempfile::tempdir().unwrap();
        let good_zip = tmp.path().join("good.zip");
        {
            let f = std::fs::File::create(&good_zip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            zw.start_file(
                "App.framework/Versions/1.0/Lib",
                SimpleFileOptions::default().unix_permissions(0o100755),
            )
            .unwrap();
            zw.write_all(b"binary-payload").unwrap();
            zw.add_symlink(
                "App.framework/Versions/Current",
                "1.0",
                SimpleFileOptions::default(),
            )
            .unwrap();
            zw.finish().unwrap();
        }
        let dest = tmp.path().join("out");
        std::fs::create_dir_all(&dest).unwrap();
        extract_zip_safely(&good_zip, &dest).unwrap();

        let link = dest.join("App.framework/Versions/Current");
        let meta = std::fs::symlink_metadata(&link).unwrap();
        assert!(meta.file_type().is_symlink(), "expected real Unix symlink");
        assert_eq!(std::fs::read_link(&link).unwrap(), PathBuf::from("1.0"));
        assert_eq!(std::fs::read(link.join("Lib")).unwrap(), b"binary-payload");

        // Symlink escaping extraction root MUST be rejected!
        let evil_zip = tmp.path().join("evil.zip");
        {
            let f = std::fs::File::create(&evil_zip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            zw.add_symlink(
                "sub/escape",
                "../../../etc/passwd",
                SimpleFileOptions::default(),
            )
            .unwrap();
            zw.finish().unwrap();
        }
        let evil_dest = tmp.path().join("evil_out");
        std::fs::create_dir_all(&evil_dest).unwrap();
        assert!(
            extract_zip_safely(&evil_zip, &evil_dest).is_err(),
            "symlink escaping extraction root must fail"
        );
    }
}
