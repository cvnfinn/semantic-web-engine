use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserSource {
    ExplicitPath,
    EnvVar,
    ManagedSetup,
    SystemChrome,
    SystemBrave,
    SystemChromium,
    SystemEdge,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedBrowser {
    pub path: PathBuf,
    pub source: BrowserSource,
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedBrowserManifest {
    pub variant: String,
    pub version: String,
    pub platform: String,
    pub executable_path: PathBuf,
}

/// Default user-private data directory (never CWD-relative `.swe-data`).
pub fn default_user_data_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Some(h) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            return PathBuf::from(h)
                .join("Library")
                .join("Application Support")
                .join("semantic-web-engine");
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg).join("semantic-web-engine");
        }
        if let Some(h) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            return PathBuf::from(h)
                .join(".local")
                .join("state")
                .join("semantic-web-engine");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(d) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(d).join("semantic-web-engine");
        }
    }
    std::env::temp_dir().join("semantic-web-engine")
}

/// Default directory for `swe setup` managed Chrome-for-Testing binaries.
pub fn default_browsers_dir(data_dir: Option<&Path>) -> PathBuf {
    if let Ok(env_dir) = std::env::var("SWE_BROWSERS_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Some(dir) = data_dir {
        return dir.join("browsers");
    }
    if let Some(cache) = user_cache_browsers_dir() {
        return cache;
    }
    default_user_data_dir().join("browsers")
}

pub fn user_cache_browsers_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").filter(|h| !h.is_empty()).map(|h| {
            PathBuf::from(h)
                .join("Library")
                .join("Caches")
                .join("semantic-web-engine")
                .join("browsers")
        })
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
            if !xdg.is_empty() {
                return Some(
                    PathBuf::from(xdg)
                        .join("semantic-web-engine")
                        .join("browsers"),
                );
            }
        }
        std::env::var_os("HOME").filter(|h| !h.is_empty()).map(|h| {
            PathBuf::from(h)
                .join(".cache")
                .join("semantic-web-engine")
                .join("browsers")
        })
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("LOCALAPPDATA")
            .filter(|d| !d.is_empty())
            .map(|d| {
                PathBuf::from(d)
                    .join("semantic-web-engine")
                    .join("browsers")
            })
    }
}

/// Resolves a Chromium-based browser executable in priority order:
/// 1. Explicit `--chrome-path`
/// 2. `SWE_CHROME_PATH` env var
/// 3. Pinned Chrome-for-Testing installed via `swe setup`
/// 4. Auto-detected local Chrome / Brave / Chromium / Edge
pub fn discover_browser(
    explicit_path: Option<&Path>,
    data_dir: Option<&Path>,
) -> Option<DetectedBrowser> {
    if let Some(p) = explicit_path {
        if is_executable_file(p) {
            return Some(DetectedBrowser {
                version: probe_browser_version(p),
                path: p.to_path_buf(),
                source: BrowserSource::ExplicitPath,
            });
        }
    }

    if let Ok(env_path) = std::env::var("SWE_CHROME_PATH") {
        let p = PathBuf::from(env_path.trim());
        if !env_path.trim().is_empty() && is_executable_file(&p) {
            return Some(DetectedBrowser {
                version: probe_browser_version(&p),
                path: p,
                source: BrowserSource::EnvVar,
            });
        }
    }

    // Check managed Chrome-for-Testing installations (`<data_dir>/browsers`, `SWE_BROWSERS_DIR`, user cache).
    let mut managed_dirs = Vec::new();
    if let Ok(env_dir) = std::env::var("SWE_BROWSERS_DIR") {
        if !env_dir.trim().is_empty() {
            managed_dirs.push(PathBuf::from(env_dir.trim()));
        }
    }
    if let Some(dir) = data_dir {
        managed_dirs.push(dir.join("browsers"));
    }
    if let Some(cache) = user_cache_browsers_dir() {
        managed_dirs.push(cache);
    }
    for dir in managed_dirs {
        if let Some(manifest) = read_managed_manifest(&dir) {
            if is_executable_file(&manifest.executable_path) {
                return Some(DetectedBrowser {
                    version: Some(format!("{} {}", manifest.variant, manifest.version)),
                    path: manifest.executable_path,
                    source: BrowserSource::ManagedSetup,
                });
            }
        }
    }

    discover_system_browser()
}

pub fn read_managed_manifest(browsers_dir: &Path) -> Option<ManagedBrowserManifest> {
    let manifest_path = browsers_dir.join("current.json");
    let manifest_lmeta = std::fs::symlink_metadata(&manifest_path).ok()?;
    if manifest_lmeta.file_type().is_symlink() || !manifest_lmeta.file_type().is_file() {
        return None;
    }
    #[cfg(unix)]
    if is_untrusted_unix_path(browsers_dir) || is_untrusted_unix_path(&manifest_path) {
        return None;
    }
    let raw = std::fs::read_to_string(&manifest_path).ok()?;
    let manifest: ManagedBrowserManifest = serde_json::from_str(&raw).ok()?;
    let canon_root = std::fs::canonicalize(browsers_dir).ok()?;
    let canon_exe = std::fs::canonicalize(&manifest.executable_path).ok()?;
    if !canon_exe.starts_with(&canon_root) {
        return None;
    }
    #[cfg(unix)]
    {
        // Verify executable AND every intermediate directory from `canon_root` down to `canon_exe`.
        let mut cur = canon_exe.as_path();
        loop {
            if is_untrusted_unix_path(cur) {
                return None;
            }
            if cur == canon_root {
                break;
            }
            cur = cur.parent()?;
        }
    }
    Some(ManagedBrowserManifest {
        executable_path: canon_exe,
        ..manifest
    })
}

#[cfg(unix)]
fn current_process_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    static UID: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *UID.get_or_init(|| {
        tempfile::NamedTempFile::new()
            .ok()
            .and_then(|f| f.as_file().metadata().ok())
            .map(|m| m.uid())
    })
}

#[cfg(unix)]
fn is_untrusted_unix_path(path: &Path) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Ok(meta) = std::fs::metadata(path) else {
        return true; // Fail closed on metadata error.
    };
    if (meta.permissions().mode() & 0o002) != 0 {
        return true;
    }
    if let Some(euid) = current_process_uid() {
        if meta.uid() != euid && meta.uid() != 0 {
            return true;
        }
    }
    false
}

pub fn discover_system_browser() -> Option<DetectedBrowser> {
    #[cfg(target_os = "macos")]
    {
        let candidates: &[(&str, BrowserSource)] = &[
            (
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                BrowserSource::SystemChrome,
            ),
            (
                "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
                BrowserSource::SystemChrome,
            ),
            (
                "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
                BrowserSource::SystemBrave,
            ),
            (
                "/Applications/Chromium.app/Contents/MacOS/Chromium",
                BrowserSource::SystemChromium,
            ),
            (
                "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
                BrowserSource::SystemEdge,
            ),
        ];
        for (candidate, source) in candidates {
            let p = Path::new(candidate);
            if is_executable_file(p) {
                return Some(DetectedBrowser {
                    version: probe_browser_version(p),
                    path: p.to_path_buf(),
                    source: *source,
                });
            }
        }
        // Also check ~/Applications on macOS
        if let Some(home) = std::env::var_os("HOME") {
            let home_p = PathBuf::from(home);
            for (rel, source) in [
                (
                    "Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                    BrowserSource::SystemChrome,
                ),
                (
                    "Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
                    BrowserSource::SystemBrave,
                ),
                (
                    "Applications/Chromium.app/Contents/MacOS/Chromium",
                    BrowserSource::SystemChromium,
                ),
            ] {
                let p = home_p.join(rel);
                if is_executable_file(&p) {
                    return Some(DetectedBrowser {
                        version: probe_browser_version(&p),
                        path: p,
                        source,
                    });
                }
            }
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let path_candidates: &[(&str, BrowserSource)] = &[
            ("google-chrome", BrowserSource::SystemChrome),
            ("google-chrome-stable", BrowserSource::SystemChrome),
            ("chromium", BrowserSource::SystemChromium),
            ("chromium-browser", BrowserSource::SystemChromium),
            ("chrome-headless-shell", BrowserSource::SystemChromium),
            ("brave-browser", BrowserSource::SystemBrave),
            ("microsoft-edge", BrowserSource::SystemEdge),
        ];
        for (bin, source) in path_candidates {
            let Some(found) = find_in_path(bin) else {
                continue;
            };
            if let Some(version) = probe_browser_version(&found) {
                return Some(DetectedBrowser {
                    version: Some(version),
                    path: found,
                    source: *source,
                });
            }
        }
        let abs_candidates: &[(&str, BrowserSource)] = &[
            ("/usr/bin/google-chrome", BrowserSource::SystemChrome),
            ("/usr/bin/google-chrome-stable", BrowserSource::SystemChrome),
            ("/usr/bin/chromium", BrowserSource::SystemChromium),
            ("/usr/bin/chromium-browser", BrowserSource::SystemChromium),
            ("/snap/bin/chromium", BrowserSource::SystemChromium),
            ("/usr/bin/brave-browser", BrowserSource::SystemBrave),
            ("/usr/bin/microsoft-edge", BrowserSource::SystemEdge),
        ];
        for (candidate, source) in abs_candidates {
            let p = Path::new(candidate);
            if !is_executable_file(p) {
                continue;
            }
            if let Some(version) = probe_browser_version(p) {
                return Some(DetectedBrowser {
                    version: Some(version),
                    path: p.to_path_buf(),
                    source: *source,
                });
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        let mut candidates: Vec<(PathBuf, BrowserSource)> = vec![
            (
                PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
                BrowserSource::SystemChrome,
            ),
            (
                PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
                BrowserSource::SystemChrome,
            ),
            (
                PathBuf::from(
                    r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe",
                ),
                BrowserSource::SystemBrave,
            ),
            (
                PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
                BrowserSource::SystemEdge,
            ),
        ];
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let lp = PathBuf::from(local);
            candidates.push((
                lp.join(r"Google\Chrome\Application\chrome.exe"),
                BrowserSource::SystemChrome,
            ));
            candidates.push((
                lp.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"),
                BrowserSource::SystemBrave,
            ));
        }
        for (p, source) in candidates {
            if is_executable_file(&p) {
                return Some(DetectedBrowser {
                    version: probe_browser_version(&p),
                    path: p,
                    source,
                });
            }
        }
    }

    None
}

#[cfg(all(unix, not(target_os = "macos")))]
fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn probe_browser_version(path: &Path) -> Option<String> {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = Command::new(path)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        match child.try_wait().ok()? {
            Some(status) => {
                if !status.success() {
                    return None;
                }
                let mut stdout = String::new();
                if let Some(out) = child.stdout.take() {
                    let _ = out.take(4096).read_to_string(&mut stdout);
                }
                let s = stdout.trim().to_string();
                return (!s.is_empty()).then_some(s);
            }
            None => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn probe_browser_version_rejects_broken_snap_stub_and_accepts_working_binary() {
        let tmp = tempfile::tempdir().unwrap();

        let snap_stub = tmp.path().join("chromium-browser");
        std::fs::write(
            &snap_stub,
            "#!/bin/sh\necho \"Command requires chromium snap\"\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&snap_stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(is_executable_file(&snap_stub));
        assert_eq!(probe_browser_version(&snap_stub), None);

        let good_chrome = tmp.path().join("google-chrome");
        std::fs::write(
            &good_chrome,
            "#!/bin/sh\necho \"Google Chrome 131.0.6778.85\"\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&good_chrome, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            probe_browser_version(&good_chrome).as_deref(),
            Some("Google Chrome 131.0.6778.85")
        );
    }

    #[test]
    fn managed_manifest_rejects_executable_outside_browsers_dir_and_world_writable() {
        let tmp = tempfile::tempdir().unwrap();
        let browsers_dir = tmp.path().join("browsers");
        std::fs::create_dir_all(&browsers_dir).unwrap();
        std::fs::set_permissions(&browsers_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        let outside_bin = tmp.path().join("evil-bin");
        std::fs::write(&outside_bin, "#!/bin/sh\necho pwned\n").unwrap();
        std::fs::set_permissions(&outside_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let manifest = ManagedBrowserManifest {
            variant: "chrome".into(),
            version: "131.0.0.0".into(),
            platform: "mac-arm64".into(),
            executable_path: outside_bin.clone(),
        };
        std::fs::write(
            browsers_dir.join("current.json"),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
        assert!(
            read_managed_manifest(&browsers_dir).is_none(),
            "manifest pointing outside browsers_dir MUST be rejected"
        );

        // Symlink inside browsers_dir pointing outside MUST also be rejected after canonicalize.
        let escape_link = browsers_dir.join("chrome-link");
        std::os::unix::fs::symlink(&outside_bin, &escape_link).unwrap();
        let sym_manifest = ManagedBrowserManifest {
            executable_path: escape_link,
            ..manifest.clone()
        };
        std::fs::write(
            browsers_dir.join("current.json"),
            serde_json::to_string(&sym_manifest).unwrap(),
        )
        .unwrap();
        assert!(
            read_managed_manifest(&browsers_dir).is_none(),
            "manifest symlink escaping browsers_dir MUST be rejected"
        );

        // Valid contained non-world-writable binary succeeds.
        let inside_bin = browsers_dir.join("chrome-inside");
        std::fs::write(&inside_bin, "#!/bin/sh\necho ok\n").unwrap();
        std::fs::set_permissions(&inside_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ok_manifest = ManagedBrowserManifest {
            executable_path: inside_bin.clone(),
            ..manifest
        };
        std::fs::write(
            browsers_dir.join("current.json"),
            serde_json::to_string(&ok_manifest).unwrap(),
        )
        .unwrap();
        assert!(read_managed_manifest(&browsers_dir).is_some());

        // World-writable binary is rejected.
        std::fs::set_permissions(&inside_bin, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(
            read_managed_manifest(&browsers_dir).is_none(),
            "world-writable executable MUST be rejected"
        );
    }
}
