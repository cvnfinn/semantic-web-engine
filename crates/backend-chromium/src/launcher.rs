use crate::cdp::CdpConnection;
use crate::discovery::{discover_browser, DetectedBrowser};
use backend_trait::BackendError;
use serde::Deserialize;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;

#[derive(Debug, Clone)]
pub struct ChromiumConfig {
    /// Attach to an already-running browser via HTTP (`http://127.0.0.1:9222`) or WebSocket (`ws://...`).
    pub cdp_url: Option<String>,
    /// Explicit Chromium/Chrome/Brave executable path.
    pub chrome_path: Option<PathBuf>,
    /// Daemon data directory (used for persistent profile Chrome user-data-dirs & managed browsers).
    pub data_dir: PathBuf,
    pub headless: bool,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub extra_args: Vec<String>,
}

impl Default for ChromiumConfig {
    fn default() -> Self {
        Self {
            cdp_url: std::env::var("SWE_CDP_URL")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            chrome_path: std::env::var("SWE_CHROME_PATH")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
            data_dir: PathBuf::from(".swe-data"),
            headless: true,
            viewport_width: 1280,
            viewport_height: 800,
            extra_args: Vec::new(),
        }
    }
}

pub struct BrowserHandle {
    pub cdp: Arc<CdpConnection>,
    pub ws_url: String,
    pub attached_external: bool,
    child: Mutex<Option<Child>>,
    _ephemeral_dir: Option<TempDir>,
}

impl Drop for BrowserHandle {
    fn drop(&mut self) {
        if self.attached_external {
            return;
        }
        // Request a graceful Chrome shutdown so SQLite Cookies / Local Storage / Preferences
        // flush cleanly to `--user-data-dir` instead of being lost to an immediate SIGKILL.
        let _ = self.cdp.send(
            None,
            "Browser.close",
            serde_json::json!({}),
            Duration::from_secs(2),
        );
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut child) = guard.take() {
                let deadline = std::time::Instant::now() + Duration::from_secs(3);
                let mut exited = false;
                while std::time::Instant::now() < deadline {
                    match child.try_wait() {
                        Ok(Some(_)) => {
                            exited = true;
                            break;
                        }
                        Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                        Err(_) => break,
                    }
                }
                if !exited {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
    }
}

/// Shared pool supervising one headless Chromium process per named profile (or one shared
/// ephemeral process using isolated `Target.createBrowserContext` incognito contexts per tab).
pub struct ChromiumPool {
    config: ChromiumConfig,
    browsers: Mutex<HashMap<Option<String>, Arc<BrowserHandle>>>,
    launch_locks: Mutex<HashMap<Option<String>, Arc<Mutex<()>>>>,
}

impl ChromiumPool {
    pub fn new(config: ChromiumConfig) -> Self {
        Self {
            config,
            browsers: Mutex::new(HashMap::new()),
            launch_locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn config(&self) -> &ChromiumConfig {
        &self.config
    }

    pub fn detected_browser(&self) -> Option<DetectedBrowser> {
        discover_browser(
            self.config.chrome_path.as_deref(),
            Some(&self.config.data_dir),
        )
    }

    /// Returns a live `BrowserHandle` for `profile` (`None` = shared ephemeral browser,
    /// `Some(name)` = persistent `--user-data-dir=<data_dir>/profiles/<name>/chrome`).
    pub fn acquire(&self, profile: Option<&str>) -> Result<Arc<BrowserHandle>, BackendError> {
        let key = if self.config.cdp_url.is_some() {
            // When attached to an external browser via `--cdp-url`, all tabs share that browser.
            None
        } else {
            profile.map(|s| s.to_string())
        };

        // Fast path: check existing live browser without holding the global pool lock across launches.
        let existing = {
            let map = self.browsers.lock().unwrap_or_else(|e| e.into_inner());
            map.get(&key).cloned()
        };
        if let Some(handle) = existing {
            if is_browser_alive(&handle) {
                return Ok(handle);
            }
        }

        // Serialize launches per-profile only, so launching profile A never stalls profile B.
        let profile_lock = {
            let mut locks = self.launch_locks.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(
                locks
                    .entry(key.clone())
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        let _launch_guard = profile_lock.lock().unwrap_or_else(|e| e.into_inner());

        // Double-check after acquiring the per-profile launch lock.
        let existing_after = {
            let map = self.browsers.lock().unwrap_or_else(|e| e.into_inner());
            map.get(&key).cloned()
        };
        if let Some(handle) = existing_after {
            if is_browser_alive(&handle) {
                return Ok(handle);
            }
            let mut map = self.browsers.lock().unwrap_or_else(|e| e.into_inner());
            if map.get(&key).is_some_and(|cur| Arc::ptr_eq(cur, &handle)) {
                map.remove(&key);
            }
        }

        let handle = if let Some(ref cdp_url) = self.config.cdp_url {
            attach_external_cdp(cdp_url)?
        } else {
            launch_managed_chrome(&self.config, key.as_deref())?
        };
        let arc = Arc::new(handle);
        let mut map = self.browsers.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(key, Arc::clone(&arc));
        Ok(arc)
    }
}

fn is_browser_alive(handle: &BrowserHandle) -> bool {
    if !handle.attached_external {
        if let Ok(mut guard) = handle.child.lock() {
            if let Some(ref mut child) = *guard {
                if let Ok(Some(_)) = child.try_wait() {
                    return false;
                }
            }
        }
    }
    handle
        .cdp
        .send(
            None,
            "Browser.getVersion",
            serde_json::json!({}),
            Duration::from_secs(2),
        )
        .is_ok()
}

#[derive(Deserialize)]
struct CdpVersionJson {
    #[serde(rename = "webSocketDebuggerUrl")]
    web_socket_debugger_url: String,
}

fn attach_external_cdp(cdp_url: &str) -> Result<BrowserHandle, BackendError> {
    let trimmed = cdp_url.trim();
    let ws_url = if trimmed.starts_with("ws://") || trimmed.starts_with("wss://") {
        trimmed.to_string()
    } else {
        let base = trimmed.trim_end_matches('/');
        let version_url = format!("{base}/json/version");
        fetch_cdp_ws_url(&version_url)?
    };
    let cdp = CdpConnection::connect(&ws_url)?;
    Ok(BrowserHandle {
        cdp,
        ws_url,
        attached_external: true,
        child: Mutex::new(None),
        _ephemeral_dir: None,
    })
}

fn fetch_cdp_ws_url(version_url: &str) -> Result<String, BackendError> {
    let url = version_url.to_string();
    let (tx, rx) = std_mpsc::sync_channel::<Result<String, String>>(1);
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                let _ = tx.send(Err(e.to_string()));
                return;
            }
        };
        let res = rt.block_on(async move {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .map_err(|e| e.to_string())?;
            let v: CftErrOrVer = client
                .get(&url)
                .send()
                .await
                .map_err(|e| e.to_string())?
                .error_for_status()
                .map_err(|e| e.to_string())?
                .json::<CdpVersionJson>()
                .await
                .map(CftErrOrVer::Ok)
                .map_err(|e| e.to_string())?;
            match v {
                CftErrOrVer::Ok(info) => Ok(info.web_socket_debugger_url),
            }
        });
        let _ = tx.send(res);
    });
    match rx.recv_timeout(Duration::from_secs(6)) {
        Ok(Ok(ws)) => Ok(ws),
        Ok(Err(e)) => Err(BackendError::Unavailable(format!(
            "failed to query `{version_url}`: {e}"
        ))),
        Err(_) => Err(BackendError::Unavailable(format!(
            "timed out querying `{version_url}`"
        ))),
    }
}

enum CftErrOrVer {
    Ok(CdpVersionJson),
}

fn launch_managed_chrome(
    config: &ChromiumConfig,
    profile: Option<&str>,
) -> Result<BrowserHandle, BackendError> {
    let detected = discover_browser(config.chrome_path.as_deref(), Some(&config.data_dir))
        .ok_or_else(|| {
            BackendError::Unavailable(
                "No Chrome/Chromium/Brave browser found. Install Google Chrome/Chromium, run `swe setup` to download Chrome-for-Testing, or pass `--chrome-path` / `--cdp-url`."
                    .into(),
            )
        })?;

    let (user_data_dir, ephemeral_dir) = if let Some(prof) = profile {
        let valid_profile = !prof.is_empty()
            && prof.len() <= 64
            && prof
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
            && !matches!(
                prof,
                "con"
                    | "prn"
                    | "aux"
                    | "nul"
                    | "com1"
                    | "com2"
                    | "com3"
                    | "com4"
                    | "com5"
                    | "com6"
                    | "com7"
                    | "com8"
                    | "com9"
                    | "lpt1"
                    | "lpt2"
                    | "lpt3"
                    | "lpt4"
                    | "lpt5"
                    | "lpt6"
                    | "lpt7"
                    | "lpt8"
                    | "lpt9"
            );
        if !valid_profile {
            return Err(BackendError::Unavailable(format!(
                "invalid profile name `{prof}`: only lowercase [a-z0-9_-] allowed"
            )));
        }
        let dir = config.data_dir.join("profiles").join(prof).join("chrome");
        std::fs::create_dir_all(&dir).map_err(|e| {
            BackendError::Unavailable(format!(
                "failed to create profile dir {}: {e}",
                dir.display()
            ))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        (dir, None)
    } else {
        let tmp = tempfile::Builder::new()
            .prefix("swe-chrome-")
            .tempdir()
            .map_err(|e| {
                BackendError::Unavailable(format!("failed to create temp chrome profile: {e}"))
            })?;
        let p = tmp.path().to_path_buf();
        (p, Some(tmp))
    };

    #[cfg(unix)]
    let mut cmd = {
        // Chrome quits when the pipe on its fd 3 closes. Our end is `child.stdin`, which the OS
        // closes however this process dies, so Chrome cannot outlive a killed daemon.
        let mut c = Command::new("/bin/sh");
        c.args(["-c", r#"exec "$0" "$@" 3<&0 4>/dev/null </dev/null"#]);
        c.arg(&detected.path);
        c
    };
    #[cfg(not(unix))]
    let mut cmd = Command::new(&detected.path);
    let is_headless_shell = detected
        .path
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n.contains("headless-shell"));

    if config.headless {
        if is_headless_shell {
            cmd.arg("--headless");
        } else {
            cmd.arg("--headless=new");
        }
    }

    cmd.args([
        "--remote-debugging-port=0",
        #[cfg(unix)]
        "--remote-debugging-pipe",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-background-networking",
        "--disable-background-timer-throttling",
        "--disable-renderer-backgrounding",
        "--disable-backgrounding-occluded-windows",
        "--disable-breakpad",
        "--disable-client-side-phishing-detection",
        "--disable-component-update",
        "--disable-default-apps",
        "--disable-extensions",
        // On macOS, Chrome starts from a copy of its app that another one may be deleting just then.
        "--disable-features=Translate,BackForwardCache,AcceptCHFrame,MediaRouter,OptimizationHints,MacAppCodeSignClone",
        "--disable-hang-monitor",
        "--disable-prompt-on-repost",
        "--disable-sync",
        "--metrics-recording-only",
        "--password-store=basic",
        "--use-mock-keychain",
        "--disable-blink-features=AutomationControlled",
        "--disable-smooth-scrolling",
        "--hide-scrollbars",
        "--mute-audio",
    ]);
    cmd.arg(format!(
        "--window-size={},{}",
        config.viewport_width, config.viewport_height
    ));
    cmd.arg(format!("--user-data-dir={}", user_data_dir.display()));

    // Keep Chromium's renderer sandbox enabled by default (including inside Docker with seccomp);
    // only disable when the operator explicitly sets `SWE_CHROME_NO_SANDBOX=1|true`.
    let needs_no_sandbox = std::env::var("SWE_CHROME_NO_SANDBOX")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if needs_no_sandbox {
        cmd.args(["--no-sandbox", "--disable-dev-shm-usage"]);
    }

    for extra in &config.extra_args {
        cmd.arg(extra);
    }
    cmd.arg("about:blank");

    #[cfg(unix)]
    cmd.stdin(Stdio::piped());
    #[cfg(not(unix))]
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::null()).stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| {
        BackendError::Unavailable(format!(
            "failed to launch Chromium at {}: {e}",
            detected.path.display()
        ))
    })?;

    let stderr = child.stderr.take().ok_or_else(|| {
        let _ = child.kill();
        let _ = child.wait();
        BackendError::Unavailable("failed to capture Chromium stderr".into())
    })?;

    let (ws_tx, ws_rx) = std_mpsc::sync_channel::<Result<String, String>>(1);
    std::thread::Builder::new()
        .name("swe-chrome-stderr".into())
        .spawn(move || {
            let reader = BufReader::new(stderr);
            let mut sent = false;
            let mut recent_lines = Vec::new();
            for line in reader.lines().map_while(Result::ok) {
                if !sent {
                    if let Some(pos) = line.find("DevTools listening on ") {
                        let url = line[pos + "DevTools listening on ".len()..]
                            .trim()
                            .to_string();
                        let _ = ws_tx.send(Ok(url));
                        sent = true;
                    } else if recent_lines.len() < 20 {
                        recent_lines.push(line);
                    }
                }
            }
            if !sent {
                let _ = ws_tx.send(Err(format!(
                    "Chromium exited before exposing DevTools endpoint: {}",
                    recent_lines.join(" | ")
                )));
            }
        })
        .map_err(|e| {
            let _ = child.kill();
            let _ = child.wait();
            BackendError::Unavailable(format!("failed to spawn stderr reader: {e}"))
        })?;

    let ws_url = match ws_rx.recv_timeout(Duration::from_secs(15)) {
        Ok(Ok(url)) => url,
        Ok(Err(err)) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(BackendError::Unavailable(err));
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(BackendError::Unavailable(
                "timed out waiting 15s for Chromium DevTools endpoint".into(),
            ));
        }
    };

    let cdp = match CdpConnection::connect(&ws_url) {
        Ok(c) => c,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
    };

    Ok(BrowserHandle {
        cdp,
        ws_url,
        attached_external: false,
        child: Mutex::new(Some(child)),
        _ephemeral_dir: ephemeral_dir,
    })
}
