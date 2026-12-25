use crate::discovery::{is_executable_file, read_managed_manifest, ManagedBrowserManifest};
use serde::Deserialize;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

const CFT_API_URL: &str =
    "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json";
const MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024; // 512 MiB cap on remote archive download
const MAX_EXTRACT_BYTES: u64 = 1024 * 1024 * 1024; // 1 GiB decompression cap against zip bombs
const MAX_EXTRACT_ENTRIES: usize = 10_000;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const TRUSTED_CFT_HOSTS: &[&str] = &["storage.googleapis.com", "edgedl.me.gvt1.com"];

fn normalize_sha256_hex(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(trimmed)
    } else {
        Err(format!(
            "invalid SHA-256 digest `{raw}`: expected 64 hexadecimal characters"
        ))
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn validate_cft_version(version: &str) -> Result<(), String> {
    let valid = !version.is_empty()
        && version.len() <= 64
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    if valid {
        Ok(())
    } else {
        Err(format!(
            "Chrome-for-Testing manifest returned invalid version `{version}`"
        ))
    }
}

fn validate_cft_download_url(raw_url: &str) -> Result<(), String> {
    let parsed = url::Url::parse(raw_url)
        .map_err(|_| format!("Chrome-for-Testing manifest returned invalid URL `{raw_url}`"))?;
    if parsed.scheme() != "https" {
        return Err(format!(
            "Chrome-for-Testing download URL must use https (got `{raw_url}`)"
        ));
    }
    let host = parsed
        .host_str()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if !TRUSTED_CFT_HOSTS.contains(&host.as_str()) {
        return Err(format!(
            "Chrome-for-Testing download host `{host}` is not in trusted download hosts"
        ));
    }
    Ok(())
}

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
    pub sha256: Option<String>,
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

/// Downloads and installs the latest Stable Chrome-for-Testing binary into `browsers_dir`.
pub async fn install_chrome_for_testing(
    browsers_dir: &Path,
    variant: SetupVariant,
    force: bool,
) -> Result<SetupResult, String> {
    install_chrome_for_testing_with_sha256(browsers_dir, variant, force, None).await
}

/// Downloads and installs the latest Stable Chrome-for-Testing binary into `browsers_dir`,
/// optionally verifying the downloaded archive against an expected hex SHA-256 digest before
/// extraction and promoting into place atomically.
pub async fn install_chrome_for_testing_with_sha256(
    browsers_dir: &Path,
    variant: SetupVariant,
    force: bool,
    expected_sha256: Option<&str>,
) -> Result<SetupResult, String> {
    let expected_digest = match expected_sha256 {
        Some(raw) => Some(normalize_sha256_hex(raw)?),
        None => None,
    };

    if !force && expected_digest.is_none() {
        if let Some(existing) = read_managed_manifest(browsers_dir) {
            if existing.variant == variant.as_str() && is_executable_file(&existing.executable_path)
            {
                return Ok(SetupResult {
                    variant: existing.variant,
                    version: existing.version,
                    platform: existing.platform,
                    executable_path: existing.executable_path,
                    already_installed: true,
                    sha256: None,
                });
            }
        }
    }

    let platform = current_cft_platform()?;
    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("too many redirects");
            }
            let url = attempt.url().as_str().to_string();
            if validate_cft_download_url(&url).is_ok()
                || attempt
                    .url()
                    .host_str()
                    .is_some_and(|h| h.eq_ignore_ascii_case("googlechromelabs.github.io"))
            {
                attempt.follow()
            } else {
                attempt.error(format!("blocked redirect to untrusted host `{url}`"))
            }
        }))
        .connect_timeout(CONNECT_TIMEOUT)
        .user_agent(concat!("semantic-web-engine/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| format!("failed to build HTTP client: {e}"))?;

    let mut manifest_resp = client
        .get(CFT_API_URL)
        .timeout(MANIFEST_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("failed to fetch Chrome-for-Testing manifest: {e}"))?
        .error_for_status()
        .map_err(|e| format!("Chrome-for-Testing manifest HTTP error: {e}"))?;
    const MAX_MANIFEST_BYTES: usize = 16 * 1024 * 1024;
    let mut manifest_buf = Vec::new();
    while let Some(chunk) = manifest_resp
        .chunk()
        .await
        .map_err(|e| format!("failed to read Chrome-for-Testing manifest: {e}"))?
    {
        if manifest_buf.len().saturating_add(chunk.len()) > MAX_MANIFEST_BYTES {
            return Err("Chrome-for-Testing manifest exceeded 16 MiB safety limit".into());
        }
        manifest_buf.extend_from_slice(&chunk);
    }
    let meta: CftResponse = serde_json::from_slice(&manifest_buf)
        .map_err(|e| format!("failed to parse Chrome-for-Testing manifest: {e}"))?;

    let version = meta.channels.stable.version;
    validate_cft_version(&version)?;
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
    validate_cft_download_url(&download_url)?;

    std::fs::create_dir_all(browsers_dir)
        .map_err(|e| format!("failed to create {}: {e}", browsers_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(browsers_dir, std::fs::Permissions::from_mode(0o700));
    }

    let mut resp = client
        .get(&download_url)
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("failed to download {download_url}: {e}"))?
        .error_for_status()
        .map_err(|e| format!("download HTTP error for {download_url}: {e}"))?;
    // Re-validate final URL after any redirects.
    validate_cft_download_url(resp.url().as_str())?;
    if let Some(len) = resp.content_length() {
        if len > MAX_DOWNLOAD_BYTES {
            return Err(format!(
                "Chrome-for-Testing archive content-length {len} exceeds maximum allowed size ({MAX_DOWNLOAD_BYTES} bytes)"
            ));
        }
    }

    let mut tmp_zip = tempfile::Builder::new()
        .prefix(".download-")
        .suffix(".zip")
        .tempfile_in(browsers_dir)
        .map_err(|e| format!("failed to create temp zip: {e}"))?;
    let mut sha_ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut downloaded: u64 = 0;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("failed to stream download chunk: {e}"))?
    {
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > MAX_DOWNLOAD_BYTES {
            return Err(format!(
                "Chrome-for-Testing download exceeded maximum allowed size ({MAX_DOWNLOAD_BYTES} bytes)"
            ));
        }
        sha_ctx.update(&chunk);
        tmp_zip
            .as_file_mut()
            .write_all(&chunk)
            .map_err(|e| format!("failed to write temp zip: {e}"))?;
    }
    tmp_zip
        .as_file_mut()
        .flush()
        .map_err(|e| format!("failed to flush temp zip: {e}"))?;

    let actual_sha256 = hex_encode(sha_ctx.finish().as_ref());
    if let Some(ref want) = expected_digest {
        if &actual_sha256 != want {
            return Err(format!(
                "Chrome-for-Testing SHA-256 mismatch: expected {want}, got {actual_sha256}"
            ));
        }
    }

    // Extract into a private staging directory so any existing working install remains intact
    // until download, SHA-256 verification, extraction, and binary discovery all succeed.
    let staging_dir = tempfile::Builder::new()
        .prefix(".stage-")
        .tempdir_in(browsers_dir)
        .map_err(|e| format!("failed to create staging dir: {e}"))?;
    extract_zip_safely(tmp_zip.path(), staging_dir.path())?;
    drop(tmp_zip);

    let staged_binary = find_installed_binary(staging_dir.path(), variant).ok_or_else(|| {
        format!(
            "extracted archive to {}, but could not locate executable for {}",
            staging_dir.path().display(),
            variant.as_str()
        )
    })?;
    let rel_binary = staged_binary
        .strip_prefix(staging_dir.path())
        .map_err(|_| "failed to compute relative executable path".to_string())?
        .to_path_buf();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(&staged_binary) {
            let mut perms = meta.permissions();
            perms.set_mode((perms.mode() | 0o700) & !0o022);
            let _ = std::fs::set_permissions(&staged_binary, perms);
        }
    }

    let install_root = browsers_dir.join(format!("{}-{}-{}", variant.as_str(), version, platform));
    let backup_root = if install_root.exists() {
        let bak = browsers_dir.join(format!(".backup-{}-{}", version, std::process::id()));
        if bak.exists() {
            let _ = std::fs::remove_dir_all(&bak);
        }
        std::fs::rename(&install_root, &bak)
            .map_err(|e| format!("failed to stage backup of {}: {e}", install_root.display()))?;
        Some(bak)
    } else {
        None
    };

    let staged_path = staging_dir.keep();
    if let Err(e) = std::fs::rename(&staged_path, &install_root) {
        let _ = std::fs::remove_dir_all(&staged_path);
        if let Some(bak) = backup_root {
            let _ = std::fs::rename(&bak, &install_root);
        }
        return Err(format!(
            "failed to promote staged browser into {}: {e}",
            install_root.display()
        ));
    }
    if let Some(bak) = backup_root {
        let _ = std::fs::remove_dir_all(&bak);
    }

    let executable_path = install_root.join(rel_binary);
    let manifest = ManagedBrowserManifest {
        variant: variant.as_str().to_string(),
        version: version.clone(),
        platform: platform.to_string(),
        executable_path: executable_path.clone(),
    };
    let manifest_json = serde_json::to_string_pretty(&manifest)
        .map_err(|e| format!("failed to serialize browser manifest: {e}"))?;
    let mut manifest_tmp = tempfile::Builder::new()
        .prefix(".current-")
        .suffix(".json.tmp")
        .tempfile_in(browsers_dir)
        .map_err(|e| format!("failed to create temp manifest: {e}"))?;
    manifest_tmp
        .as_file_mut()
        .write_all(manifest_json.as_bytes())
        .and_then(|_| manifest_tmp.as_file_mut().sync_all())
        .map_err(|e| format!("failed to write temp manifest: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ =
            std::fs::set_permissions(manifest_tmp.path(), std::fs::Permissions::from_mode(0o600));
    }
    manifest_tmp
        .persist(browsers_dir.join("current.json"))
        .map_err(|e| format!("failed to atomically replace current.json: {}", e.error))?;

    Ok(SetupResult {
        variant: variant.as_str().to_string(),
        version,
        platform: platform.to_string(),
        executable_path,
        already_installed: false,
        sha256: Some(actual_sha256),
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

/// Ensures no path component under `dest` along `rel` is a symlink before creating directories or files.
fn ensure_no_symlink_components(dest: &Path, rel: &Path) -> Result<(), String> {
    let mut cur = dest.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if let Ok(meta) = std::fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "zip extraction refused to traverse symlink component `{}`",
                    cur.display()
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
    if archive.len() > MAX_EXTRACT_ENTRIES {
        return Err(format!(
            "zip archive contains {} entries, exceeding maximum allowed ({MAX_EXTRACT_ENTRIES})",
            archive.len()
        ));
    }
    let canon_dest = std::fs::canonicalize(dest)
        .map_err(|e| format!("canonicalize {} failed: {e}", dest.display()))?;

    let mut symlink_entries: Vec<(PathBuf, usize)> = Vec::new();
    let mut total_written: u64 = 0;

    // Pass 1: Extract directories and regular files only, verifying no path component is a symlink
    // and capping total uncompressed bytes against zip bombs.
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("zip entry read error: {e}"))?;
        let Some(rel) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
            return Err("zip archive contains unsafe path traversal entry".into());
        };
        let out_path = dest.join(&rel);

        #[cfg(unix)]
        let is_symlink = entry.is_symlink()
            || entry
                .unix_mode()
                .is_some_and(|m| (m & 0o170000) == 0o120000);
        #[cfg(not(unix))]
        let is_symlink = false;

        if is_symlink {
            symlink_entries.push((rel, i));
            continue;
        }

        ensure_no_symlink_components(dest, &rel)?;

        if entry.is_dir() {
            std::fs::create_dir_all(&out_path)
                .map_err(|e| format!("mkdir {} failed: {e}", out_path.display()))?;
        } else {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("mkdir {} failed: {e}", parent.display()))?;
            }
            if out_path.symlink_metadata().is_ok() {
                return Err(format!(
                    "zip archive contains duplicate or colliding entry `{}`",
                    rel.display()
                ));
            }
            let remaining = MAX_EXTRACT_BYTES.saturating_sub(total_written);
            let mut out_file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&out_path)
                .map_err(|e| format!("create {} failed: {e}", out_path.display()))?;
            let mut limited = std::io::Read::take(&mut entry, remaining.saturating_add(1));
            let written = std::io::copy(&mut limited, &mut out_file)
                .map_err(|e| format!("extract {} failed: {e}", out_path.display()))?;
            total_written = total_written.saturating_add(written);
            if total_written > MAX_EXTRACT_BYTES {
                drop(out_file);
                let _ = std::fs::remove_file(&out_path);
                return Err(format!(
                    "zip archive exceeds maximum allowed extraction size ({MAX_EXTRACT_BYTES} bytes)"
                ));
            }
            #[cfg(unix)]
            if let Some(mode) = entry.unix_mode() {
                use std::os::unix::fs::PermissionsExt;
                // Preserve owner/group/exec bits without ever setting world-writable or setuid/setgid.
                let perm = ((mode & 0o755) | 0o600) & !0o022;
                let _ = std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(perm));
            }
        }
    }

    // Pass 2: Create validated symlinks only after all real directories and files exist, ensuring
    // no parent component is a symlink and no symlink target exceeds 4096 bytes.
    #[cfg(unix)]
    let mut created_symlinks: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(symlink_entries.len());
    #[cfg(unix)]
    for (rel, i) in symlink_entries {
        use std::io::Read;
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("zip entry read error: {e}"))?;
        ensure_no_symlink_components(dest, &rel)?;
        let out_path = dest.join(&rel);
        let mut raw_target = Vec::new();
        entry
            .by_ref()
            .take(4097)
            .read_to_end(&mut raw_target)
            .map_err(|e| format!("read symlink entry {} failed: {e}", out_path.display()))?;
        if raw_target.len() > 4096 {
            return Err(format!(
                "zip symlink `{}` target exceeds 4096-byte safety cap",
                rel.display()
            ));
        }
        let target_str = String::from_utf8(raw_target)
            .map_err(|_| format!("zip symlink `{}` target is not valid UTF-8", rel.display()))?;
        let target_trimmed = target_str.trim_end_matches(['\0', '\r', '\n']);
        validate_symlink_target(dest, &out_path, Path::new(target_trimmed))?;
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("mkdir {} failed: {e}", parent.display()))?;
            let canon_parent = std::fs::canonicalize(parent)
                .map_err(|e| format!("canonicalize {} failed: {e}", parent.display()))?;
            if !canon_parent.starts_with(&canon_dest) {
                return Err(format!(
                    "zip symlink parent `{}` escapes extraction root",
                    parent.display()
                ));
            }
        }
        if out_path.symlink_metadata().is_ok() {
            return Err(format!(
                "zip symlink `{}` collides with existing entry",
                rel.display()
            ));
        }
        std::os::unix::fs::symlink(target_trimmed, &out_path).map_err(|e| {
            format!(
                "create symlink {} -> {} failed: {e}",
                out_path.display(),
                target_trimmed
            )
        })?;
        created_symlinks.push((rel, out_path));
    }
    // Pass 3: Re-resolve EVERY created symlink step-by-step (including dangling and reverse-ordered
    // chained symlinks) so no chain can escape `canon_dest`.
    #[cfg(unix)]
    for (rel, out_path) in &created_symlinks {
        if let Err(err) = verify_symlink_chain_contained(&canon_dest, out_path, 40) {
            for (_, p) in &created_symlinks {
                let _ = std::fs::remove_file(p);
            }
            return Err(format!(
                "zip symlink `{}` failed containment check: {err}",
                rel.display()
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = (symlink_entries, canon_dest);

    Ok(())
}

/// Resolves a path component-by-component following symlinks (even when the final target is
/// dangling) and fails immediately if any intermediate or final path escapes `canon_root` or
/// exceeds `max_hops` symlink dereferences.
#[cfg(unix)]
fn verify_symlink_chain_contained(
    canon_root: &Path,
    start_path: &Path,
    max_hops: usize,
) -> Result<(), String> {
    use std::collections::VecDeque;
    use std::path::Component;

    let mut current = canon_root.to_path_buf();
    let rel_start: PathBuf = match start_path.strip_prefix(canon_root) {
        Ok(rel) => rel.to_path_buf(),
        Err(_) => {
            let parent = start_path
                .parent()
                .ok_or_else(|| "missing symlink parent".to_string())?;
            let canon_p = std::fs::canonicalize(parent).map_err(|e| e.to_string())?;
            let rel_p = canon_p
                .strip_prefix(canon_root)
                .map_err(|_| "symlink parent escapes root".to_string())?;
            rel_p.join(start_path.file_name().unwrap_or_default())
        }
    };

    let mut queue: VecDeque<std::ffi::OsString> = rel_start
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => Some(os.to_os_string()),
            _ => None,
        })
        .collect();
    let mut hops = 0usize;

    while let Some(part) = queue.pop_front() {
        if part == "." {
            continue;
        }
        if part == ".." {
            if current == canon_root || !current.pop() || !current.starts_with(canon_root) {
                return Err("symlink chain traverses above extraction root".into());
            }
            continue;
        }
        let next = current.join(&part);
        match std::fs::symlink_metadata(&next) {
            Ok(meta) if meta.file_type().is_symlink() => {
                hops += 1;
                if hops > max_hops {
                    return Err("symlink loop or excessive chain depth".into());
                }
                let target =
                    std::fs::read_link(&next).map_err(|e| format!("read_link failed: {e}"))?;
                if target.is_absolute() {
                    return Err(format!("absolute symlink target `{}`", target.display()));
                }
                let mut expanded = Vec::new();
                for comp in target.components() {
                    match comp {
                        Component::CurDir => {}
                        Component::ParentDir => expanded.push(std::ffi::OsString::from("..")),
                        Component::Normal(s) => expanded.push(s.to_os_string()),
                        Component::RootDir | Component::Prefix(_) => {
                            return Err("absolute symlink component".into());
                        }
                    }
                }
                for item in expanded.into_iter().rev() {
                    queue.push_front(item);
                }
            }
            Ok(_) | Err(_) => {
                // Regular file, dir, or dangling leaf: advance `current` and continue checking
                // any remaining `..` components!
                current = next;
            }
        }
        if !current.starts_with(canon_root) {
            return Err("resolved path escaped extraction root".into());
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

        // Two-step chained symlink zip-slip MUST be rejected!
        let chain_zip = tmp.path().join("chain.zip");
        {
            let f = std::fs::File::create(&chain_zip).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            zw.add_symlink("a/b/c/l1", "../../..", SimpleFileOptions::default())
                .unwrap();
            zw.add_symlink("a/b/c/l1/l2", "../../../..", SimpleFileOptions::default())
                .unwrap();
            zw.start_file("l2/pwned.txt", SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"escaped").unwrap();
            zw.finish().unwrap();
        }
        let chain_dest = tmp.path().join("chain_out");
        std::fs::create_dir_all(&chain_dest).unwrap();
        assert!(
            extract_zip_safely(&chain_zip, &chain_dest).is_err(),
            "chained symlink zip-slip MUST fail"
        );
        assert!(
            !tmp.path().join("pwned.txt").exists(),
            "zip-slip must never write outside extraction root"
        );
    }

    #[test]
    fn validates_cft_version_and_download_url() {
        assert!(validate_cft_version("131.0.6778.85").is_ok());
        assert!(validate_cft_version("../../etc").is_err());
        assert!(validate_cft_version("131/../../x").is_err());
        assert!(validate_cft_version("").is_err());

        assert!(validate_cft_download_url(
            "https://storage.googleapis.com/chrome-for-testing-public/131.0.6778.85/mac-arm64/chrome.zip"
        )
        .is_ok());
        assert!(validate_cft_download_url(
            "http://storage.googleapis.com/chrome-for-testing-public/chrome.zip"
        )
        .is_err());
        assert!(validate_cft_download_url("https://evil.example/chrome.zip").is_err());

        assert_eq!(
            normalize_sha256_hex(&"A".repeat(64)).unwrap(),
            "a".repeat(64)
        );
        assert!(normalize_sha256_hex("not-a-hash").is_err());
        assert!(normalize_sha256_hex(&"g".repeat(64)).is_err());
    }
}
