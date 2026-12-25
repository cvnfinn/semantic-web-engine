mod bench;

use backend_chromium::{
    discover_browser, discovery::default_browsers_dir, install_chrome_for_testing_with_sha256,
    BackendMode, Config as ChromiumConfig, Pool as ChromiumPool, RouterBackend, SetupVariant,
};
use backend_harness::{fixtures, HarnessBackend};
use backend_trait::{EngineBackend, LeanLoaderPolicy};
use clap::{Parser, Subcommand, ValueEnum};
use daemon::{
    bind_unix_socket, build_router, run_mcp_stdio_with_shutdown, serve_http_with_shutdown,
    serve_unix_listener_with_shutdown, spawn_idle_throttler_with_shutdown,
    spawn_run_sweeper_with_shutdown, DaemonState, McpServer, TabManager,
};
use diff_engine::{compute_semantic_diff, DiffConfig};
use extractor::SemanticExtractor;
use semantic_ir::{
    wire::{encode_frame, WireMessage},
    LoadingMode,
};
use shorthand::{CompactGridEncoder, ShorthandEncoder};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tiktoken_rs::o200k_base;

#[derive(Parser)]
#[command(
    name = "swe",
    version,
    about = "Zero-Overhead Semantic Web Engine CLI, MCP Server, Daemon & Benchmark Runner"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ToolChoice {
    /// tab_open, page_snapshot, page_act, run, takeover_start and tab_close
    Default,
    All,
}

#[derive(Clone, Copy, ValueEnum, Debug)]
enum BackendChoice {
    Auto,
    Chromium,
    Harness,
    Servo,
}

impl From<BackendChoice> for BackendMode {
    fn from(value: BackendChoice) -> Self {
        match value {
            BackendChoice::Auto => BackendMode::Auto,
            BackendChoice::Chromium => BackendMode::Chromium,
            BackendChoice::Harness => BackendMode::Harness,
            BackendChoice::Servo => BackendMode::Servo,
        }
    }
}

#[derive(Clone, Copy, ValueEnum, Debug)]
enum CliSetupVariant {
    #[value(name = "chrome-headless-shell")]
    ChromeHeadlessShell,
    #[value(name = "chrome")]
    Chrome,
}

impl From<CliSetupVariant> for SetupVariant {
    fn from(value: CliSetupVariant) -> Self {
        match value {
            CliSetupVariant::ChromeHeadlessShell => SetupVariant::ChromeHeadlessShell,
            CliSetupVariant::Chrome => SetupVariant::Chrome,
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    /// Detect local Chrome/Chromium/Brave or install the latest Stable Chrome-for-Testing for servers/CI.
    Setup {
        /// Download latest Stable Chrome-for-Testing even if a local system browser is already installed.
        #[arg(long)]
        force: bool,
        /// Only detect and print browser availability without downloading anything.
        #[arg(long)]
        check_only: bool,
        /// Chrome-for-Testing variant (`chrome-headless-shell` or `chrome`).
        #[arg(long, value_enum, default_value_t = CliSetupVariant::ChromeHeadlessShell)]
        variant: CliSetupVariant,
        /// Optional expected hex SHA-256 digest of the downloaded Chrome-for-Testing zip archive (falls back to SWE_SETUP_SHA256).
        #[arg(long)]
        sha256: Option<String>,
        /// Optional custom data directory for managed browser installs (`<data_dir>/browsers`).
        /// Omit to install into the user cache directory so all `swe` invocations find it automatically.
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Inspect a live https:// URL, fixture:// URL, or local HTML file and print compact semantic shorthand & diagnostics.
    Inspect {
        target: String,
        #[arg(long, value_enum, default_value_t = BackendChoice::Auto)]
        backend: BackendChoice,
        #[arg(long, default_value_t = 1280.0)]
        width: f32,
        #[arg(long, default_value_t = 800.0)]
        height: f32,
        /// Attach to an existing Chrome/Chromium DevTools endpoint (`http://127.0.0.1:9222` or `ws://...`; falls back to SWE_CDP_URL).
        #[arg(long)]
        cdp_url: Option<String>,
        /// Explicit path to Chrome/Chromium/Brave executable (falls back to SWE_CHROME_PATH).
        #[arg(long)]
        chrome_path: Option<PathBuf>,
        /// Optional data directory for profiles/managed browser installs (defaults to OS user-private dir).
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Load all images/fonts/media (LoadingMode::Full) instead of default Smart Lean Loader.
        #[arg(long)]
        full: bool,
    },
    /// List built-in real-world benchmark & test fixtures.
    Fixtures,
    /// Compute a compact semantic diff between two local HTML files (or fixture:// URLs).
    Diff { before: String, after: String },
    /// Run the background multi-tab HTTP/WebSocket/Unix daemon & interactive Live Takeover server.
    Daemon {
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        #[arg(long, default_value_t = 7331)]
        port: u16,
        #[arg(long)]
        unix_socket: Option<PathBuf>,
        /// Data directory for profiles, run records, and managed browser installs (defaults to OS user-private dir).
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long, default_value_t = 100)]
        max_tabs: usize,
        /// Backend routing mode (`auto` routes fixture:// -> harness, http(s):// -> live Chromium).
        #[arg(long, value_enum, default_value_t = BackendChoice::Auto)]
        backend: BackendChoice,
        /// Attach to an already-running browser over CDP instead of spawning a managed Chromium (falls back to SWE_CDP_URL).
        #[arg(long)]
        cdp_url: Option<String>,
        /// Explicit path to Chrome/Chromium/Brave executable (falls back to SWE_CHROME_PATH).
        #[arg(long)]
        chrome_path: Option<PathBuf>,
        /// Launch Chrome with a visible desktop window (useful for local debugging).
        #[arg(long)]
        headed: bool,
        /// Optional bearer token for remote HTTP/WebSocket/Unix IPC auth (falls back to SWE_AUTH_TOKEN env var).
        #[arg(long)]
        auth_token: Option<String>,
        /// Separate operator admin token for `/tabs/{id}/policy` and `/tabs/{id}/policy/approve` when `--policy` is set (falls back to SWE_ADMIN_TOKEN).
        #[arg(long)]
        admin_token: Option<String>,
        /// Explicitly allow binding a non-loopback host without `--auth-token` / `SWE_AUTH_TOKEN`.
        #[arg(long)]
        allow_unauthenticated: bool,
        /// Auto-throttle unsubscribed idle background tabs after this many seconds (0 disables).
        #[arg(long, default_value_t = 30)]
        idle_throttle_secs: u64,
        /// JSON file with the safety policy of every tab (domains, approval gates).
        #[arg(long)]
        policy: Option<PathBuf>,

        /// Publicly routable base URL for generated `/takeover/{token}` links (e.g. `http://127.0.0.1:7331`
        /// or `https://swe.example.com` when binding `--host 0.0.0.0`; falls back to `SWE_PUBLIC_BASE_URL`).
        #[arg(long, alias = "takeover-base-url")]
        public_base_url: Option<String>,
        /// Where `run` keeps saved tasks (defaults to `<data_dir>/flows`).
        #[arg(long)]
        flows_dir: Option<PathBuf>,
    },
    /// Run the Model Context Protocol (MCP) JSON-RPC 2.0 server over stdio.
    Mcp {
        /// Data directory for profiles, run records, and managed browser installs (defaults to OS user-private dir).
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long, default_value_t = 100)]
        max_tabs: usize,
        /// Backend routing mode (`auto` routes fixture:// -> harness, http(s):// -> live Chromium).
        #[arg(long, value_enum, default_value_t = BackendChoice::Auto)]
        backend: BackendChoice,
        /// Attach to an already-running browser over CDP instead of spawning a managed Chromium (falls back to SWE_CDP_URL).
        #[arg(long)]
        cdp_url: Option<String>,
        /// Explicit path to Chrome/Chromium/Brave executable (falls back to SWE_CHROME_PATH).
        #[arg(long)]
        chrome_path: Option<PathBuf>,
        /// Launch Chrome with a visible desktop window.
        #[arg(long)]
        headed: bool,
        /// External takeover server base URL (if loopback, binds it locally; use `--takeover-bind` + `--takeover-public-url` behind a reverse proxy).
        #[arg(long)]
        takeover_base_url: Option<String>,
        /// Explicit local `host:port` to bind for the embedded takeover HTTP/WS server (defaults to `127.0.0.1:0`).
        #[arg(long)]
        takeover_bind: Option<String>,
        /// Publicly advertised URL for `/takeover/{token}` links while still binding the local embedded takeover server (falls back to `SWE_PUBLIC_BASE_URL`).
        #[arg(long)]
        takeover_public_url: Option<String>,
        /// Which tools to offer.
        #[arg(long, value_enum, default_value_t = ToolChoice::Default)]
        tools: ToolChoice,
        /// JSON file with the safety policy of every tab (domains, approval gates).
        #[arg(long)]
        policy: Option<PathBuf>,

        /// Where `run` keeps saved tasks (defaults to `<data_dir>/flows`).
        #[arg(long)]
        flows_dir: Option<PathBuf>,
    },
    /// Run the full BPE token, wire-byte, extraction latency, and 100-tab benchmark suite.
    Bench {
        #[arg(long, default_value_t = 100)]
        iterations: usize,
        #[arg(long)]
        markdown_out: Option<PathBuf>,
        #[arg(long)]
        json_out: Option<PathBuf>,
    },
    /// Count exact o200k_base BPE tokens from stdin (utility for eval & benchmark scripts).
    CountTokens,
}

/// OS user-private default state/data directory so sessions, cookies, and saved flows never
/// default into a git working tree.
fn default_data_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            return PathBuf::from(home)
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
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            return PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("semantic-web-engine");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(local).join("semantic-web-engine");
        }
    }
    PathBuf::from(".swe-data")
}

fn expand_tilde(path: PathBuf) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path;
    };
    if s == "~" {
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = s.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            return PathBuf::from(home).join(rest);
        }
    }
    path
}

fn expand_target_path(target: String) -> String {
    if target.contains("://") {
        return target;
    }
    expand_tilde(PathBuf::from(&target))
        .to_str()
        .map(String::from)
        .unwrap_or(target)
}

fn resolve_data_dir(arg: Option<PathBuf>) -> PathBuf {
    arg.map(expand_tilde).unwrap_or_else(default_data_dir)
}

fn resolve_flows_dir(arg: Option<PathBuf>, data_dir: &std::path::Path) -> PathBuf {
    arg.map(expand_tilde)
        .unwrap_or_else(|| data_dir.join("flows"))
}

fn is_loopback_host(host: &str) -> bool {
    let clean = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if clean == "localhost" {
        return true;
    }
    clean
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// Exits if the file cannot be read, so that no tab opens without the gates it asks for.
fn load_policy(tabs: &Mutex<TabManager>, file: Option<PathBuf>) {
    let Some(file) = file.map(expand_tilde) else {
        return;
    };
    let read = std::fs::read_to_string(&file).map_err(|e| e.to_string());
    match read.and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string())) {
        Ok(policy) => tabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_policy(policy),
        Err(e) => {
            eprintln!("cannot use policy file {}: {e}", file.display());
            std::process::exit(2);
        }
    }
}

fn build_chromium_config(
    cdp_url: Option<String>,
    chrome_path: Option<PathBuf>,
    data_dir: PathBuf,
    headed: bool,
    width: u32,
    height: u32,
) -> ChromiumConfig {
    let mut cfg = ChromiumConfig {
        data_dir,
        headless: !headed,
        viewport_width: width.max(320),
        viewport_height: height.max(240),
        ..Default::default()
    };
    if let Some(raw) = cdp_url {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            cfg.cdp_url = Some(trimmed.to_string());
        }
    }
    if let Some(p) = chrome_path {
        if !p.as_os_str().is_empty() {
            cfg.chrome_path = Some(p);
        }
    }
    cfg
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    // Always log strictly to stderr so `swe mcp` stdout stays 100% pure JSON-RPC.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();

    match cli.command {
        Commands::Setup {
            force,
            check_only,
            variant,
            sha256,
            data_dir,
        } => {
            let data_dir = data_dir.map(expand_tilde);
            let expected_sha256 = match sha256.or_else(|| std::env::var("SWE_SETUP_SHA256").ok()) {
                Some(raw) => {
                    let trimmed = raw.trim().to_string();
                    if trimmed.is_empty() {
                        eprintln!("error: --sha256 / SWE_SETUP_SHA256 must not be empty");
                        std::process::exit(2);
                    }
                    Some(trimmed)
                }
                None => None,
            };
            if check_only || (!force && expected_sha256.is_none()) {
                if let Some(detected) = discover_browser(None, data_dir.as_deref()) {
                    println!(
                        "Detected Chromium browser ({:?}): {}",
                        detected.source,
                        detected.path.display()
                    );
                    if let Some(v) = detected.version {
                        println!("Version: {v}");
                    }
                    if check_only {
                        println!("Status: ready (zero download needed)");
                        return;
                    }
                    println!(
                        "Already ready for live browsing! Pass `--force` to download latest Stable Chrome-for-Testing anyway."
                    );
                    return;
                }
            }

            if check_only {
                eprintln!(
                    "No local Chrome/Chromium/Brave detected. Run `swe setup` to install latest Stable Chrome-for-Testing."
                );
                std::process::exit(1);
            }

            let parsed_variant: SetupVariant = variant.into();
            let browsers_dir = default_browsers_dir(data_dir.as_deref());
            eprintln!(
                "Installing latest Stable Chrome-for-Testing ({}) into {}...",
                parsed_variant.as_str(),
                browsers_dir.display()
            );
            match install_chrome_for_testing_with_sha256(
                &browsers_dir,
                parsed_variant,
                force,
                expected_sha256.as_deref(),
            )
            .await
            {
                Ok(res) => {
                    println!(
                        "{}: {} {} ({})",
                        if res.already_installed {
                            "Already installed"
                        } else {
                            "Installed"
                        },
                        res.variant,
                        res.version,
                        res.platform
                    );
                    if let Some(digest) = res.sha256 {
                        println!("SHA-256: {digest}");
                    }
                    println!("Executable: {}", res.executable_path.display());
                }
                Err(e) => {
                    eprintln!("setup failed: {e}");
                    std::process::exit(1);
                }
            }
        }
        Commands::Fixtures => {
            println!("Built-in Semantic Web Engine fixtures:\n");
            for f in fixtures::ALL_FIXTURES {
                println!("  {:<36} {} — {}", f.url, f.name, f.description);
            }
        }
        Commands::Inspect {
            target,
            backend,
            width,
            height,
            cdp_url,
            chrome_path,
            data_dir,
            full,
        } => {
            let target = expand_target_path(target);
            let data_dir = resolve_data_dir(data_dir);
            let chrome_path = chrome_path.map(expand_tilde);
            let mut lean_policy = LeanLoaderPolicy::default();
            if full {
                lean_policy.default_mode = LoadingMode::Full;
            }
            let chromium_cfg = build_chromium_config(
                cdp_url,
                chrome_path,
                data_dir,
                false,
                width.round() as u32,
                height.round() as u32,
            );
            let pool = Arc::new(ChromiumPool::new(chromium_cfg));

            let is_local_file = std::path::Path::new(&target).exists();
            let initial_url = if is_local_file {
                None
            } else {
                Some(target.as_str())
            };

            let mut engine: Box<dyn EngineBackend> =
                match RouterBackend::new(backend.into(), pool, None, lean_policy, initial_url) {
                    Ok(r) => Box::new(r),
                    Err(e) => {
                        eprintln!("backend init error: {e}");
                        std::process::exit(1);
                    }
                };

            if is_local_file {
                let canon = std::fs::canonicalize(&target).unwrap_or_else(|e| {
                    eprintln!("failed to canonicalize `{target}`: {e}");
                    std::process::exit(1);
                });
                let html = std::fs::read_to_string(&canon).unwrap_or_else(|e| {
                    eprintln!("failed to read `{target}`: {e}");
                    std::process::exit(1);
                });
                let url = format!("file://{}", canon.display());
                if let Err(e) = engine.load_html(&url, &html) {
                    eprintln!("load error: {e}");
                    std::process::exit(1);
                }
            } else if let Err(e) = engine.navigate(&target) {
                eprintln!("navigation error: {e}");
                std::process::exit(1);
            }

            let t0 = Instant::now();
            let raw = match engine.layout_frame() {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("layout extraction error: {e}");
                    std::process::exit(1);
                }
            };
            let mut extractor = SemanticExtractor::default();
            let frame = extractor.extract(&raw, 1);
            let encoder = CompactGridEncoder::default();
            let text = encoder.encode_frame(&frame);
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

            let bin_len = encode_frame(&WireMessage::Snapshot(frame.clone()))
                .map(|b| b.len())
                .unwrap_or_else(|e| {
                    eprintln!("wire encode error: {e}");
                    std::process::exit(1);
                });
            let bpe = o200k_base().unwrap_or_else(|e| {
                eprintln!("tokenizer init error: {e}");
                std::process::exit(1);
            });
            let short_tok = bpe.encode_with_special_tokens(&text).len();
            let raw_html = engine.current_html().unwrap_or_default();
            let raw_tok = if raw_html.is_empty() {
                0
            } else {
                bpe.encode_with_special_tokens(&raw_html).len()
            };

            println!("{text}\n");
            println!("--- diagnostics ---");
            println!("backend:          {}", engine.backend_name());
            println!("layout+extract:   {elapsed_ms:.2} ms");
            println!(
                "nodes emitted:    {} (from {} layout boxes)",
                frame.nodes.len(),
                raw.boxes.len()
            );
            println!("binary IR wire:   {bin_len} bytes");
            if raw_tok > 0 {
                println!(
                    "o200k tokens:     {short_tok} (vs {raw_tok} raw HTML -> -{:.1}%)",
                    (1.0 - short_tok as f64 / raw_tok as f64) * 100.0
                );
            } else {
                println!("o200k tokens:     {short_tok}");
            }
            println!(
                "hygiene stripped: hidden={}, zero_op={}, tiny={}, camo={}, offscreen={}, clipped={}, invis_chars={}, occluded={}",
                frame.hygiene.stripped_hidden,
                frame.hygiene.stripped_zero_opacity,
                frame.hygiene.stripped_tiny_font,
                frame.hygiene.stripped_camouflaged,
                frame.hygiene.stripped_offscreen_trap,
                frame.hygiene.stripped_clipped,
                frame.hygiene.sanitized_invisible_chars,
                frame.hygiene.occluded_nodes
            );
            println!(
                "lean loader:      mode={:?}, trackers_blocked={}, images_deferred={}, media_skipped={}, est_bytes_saved={}",
                raw.loading_mode,
                raw.network_stats.trackers_blocked,
                raw.network_stats.images_deferred,
                raw.network_stats.media_skipped,
                raw.network_stats.estimated_bytes_saved
            );
        }
        Commands::Diff { before, after } => {
            let before = expand_target_path(before);
            let after = expand_target_path(after);
            let mut backend = HarnessBackend::default();
            let mut extractor = SemanticExtractor::default();
            let encoder = CompactGridEncoder::default();

            let load = |b: &mut HarnessBackend, target: &str| {
                if std::path::Path::new(target).exists() {
                    let canon = std::fs::canonicalize(target).map_err(|e| {
                        backend_trait::BackendError::NavigationFailed {
                            url: target.to_string(),
                            reason: e.to_string(),
                        }
                    })?;
                    let html = std::fs::read_to_string(&canon).map_err(|e| {
                        backend_trait::BackendError::NavigationFailed {
                            url: target.to_string(),
                            reason: e.to_string(),
                        }
                    })?;
                    b.load_html(&format!("file://{}", canon.display()), &html)
                } else {
                    b.navigate(target)
                }
            };

            if let Err(e) = load(&mut backend, &before) {
                eprintln!("before load error: {e}");
                std::process::exit(1);
            }
            let r1 = backend.layout_frame().unwrap_or_else(|e| {
                eprintln!("before layout error: {e}");
                std::process::exit(1);
            });
            let f1 = extractor.extract(&r1, 1);

            if let Err(e) = load(&mut backend, &after) {
                eprintln!("after load error: {e}");
                std::process::exit(1);
            }
            let r2 = backend.layout_frame().unwrap_or_else(|e| {
                eprintln!("after layout error: {e}");
                std::process::exit(1);
            });
            let f2 = extractor.extract(&r2, 2);

            let diff = compute_semantic_diff(&f1, &f2, 0, None, &DiffConfig::default());
            println!("{}", encoder.encode_diff(&diff));
        }
        Commands::Daemon {
            host,
            port,
            unix_socket,
            data_dir,
            max_tabs,
            backend,
            cdp_url,
            chrome_path,
            headed,
            auth_token,
            admin_token,
            allow_unauthenticated,
            idle_throttle_secs,
            policy,
            public_base_url,
            flows_dir,
        } => {
            let resolved_token = match auth_token {
                Some(raw) => {
                    let trimmed = raw.trim().to_string();
                    if trimmed.is_empty() {
                        eprintln!("error: --auth-token must not be empty");
                        std::process::exit(2);
                    }
                    Some(trimmed)
                }
                None => match std::env::var("SWE_AUTH_TOKEN") {
                    Ok(raw) => {
                        let trimmed = raw.trim().to_string();
                        if trimmed.is_empty() {
                            eprintln!("error: SWE_AUTH_TOKEN is set but empty; unset it or provide a non-empty token");
                            std::process::exit(2);
                        }
                        Some(trimmed)
                    }
                    Err(_) => None,
                },
            };
            let resolved_admin_token = match admin_token {
                Some(raw) => {
                    let trimmed = raw.trim().to_string();
                    if trimmed.is_empty() {
                        eprintln!("error: --admin-token must not be empty");
                        std::process::exit(2);
                    }
                    Some(trimmed)
                }
                None => match std::env::var("SWE_ADMIN_TOKEN") {
                    Ok(raw) => {
                        let trimmed = raw.trim().to_string();
                        if trimmed.is_empty() {
                            eprintln!("error: SWE_ADMIN_TOKEN is set but empty; unset it or provide a non-empty token");
                            std::process::exit(2);
                        }
                        Some(trimmed)
                    }
                    Err(_) => None,
                },
            };
            let resolved_public_base = public_base_url
                .or_else(|| std::env::var("SWE_PUBLIC_BASE_URL").ok())
                .map(|s| s.trim().trim_end_matches('/').to_string())
                .filter(|s| !s.is_empty());
            if let Some(ref pub_url) = resolved_public_base {
                if !pub_url.starts_with("http://") && !pub_url.starts_with("https://") {
                    eprintln!("error: --public-base-url / SWE_PUBLIC_BASE_URL must start with http:// or https://");
                    std::process::exit(2);
                }
            }
            if !is_loopback_host(&host) && resolved_token.is_none() && !allow_unauthenticated {
                eprintln!(
                    "error: refusing to bind non-loopback host `{host}` without --auth-token (or SWE_AUTH_TOKEN). Pass --auth-token <token> or explicitly opt in with --allow-unauthenticated."
                );
                std::process::exit(2);
            }
            let auth_label = if resolved_token.is_some() {
                "bearer"
            } else {
                "none"
            };
            let bind_host = host
                .trim()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_string();
            let listener = match tokio::net::TcpListener::bind((bind_host.as_str(), port)).await {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("error: failed to bind TCP listener on {bind_host}:{port}: {e}");
                    std::process::exit(1);
                }
            };
            let bound_port = listener.local_addr().map(|a| a.port()).unwrap_or(port);
            let is_wildcard_bind = matches!(bind_host.as_str(), "0.0.0.0" | "::");
            let listen_url = if bind_host.contains(':') {
                format!("http://[{bind_host}]:{bound_port}")
            } else {
                format!("http://{bind_host}:{bound_port}")
            };
            let base_url = resolved_public_base.unwrap_or_else(|| {
                if is_wildcard_bind {
                    format!("http://127.0.0.1:{bound_port}")
                } else {
                    listen_url.clone()
                }
            });

            let data_dir = resolve_data_dir(data_dir);
            let flows_dir = resolve_flows_dir(flows_dir, &data_dir);
            let chrome_path = chrome_path.map(expand_tilde);
            let chromium_cfg =
                build_chromium_config(cdp_url, chrome_path, data_dir.clone(), headed, 1280, 800);
            let tabs = Arc::new(Mutex::new(TabManager::with_router(
                data_dir,
                max_tabs,
                backend.into(),
                chromium_cfg,
            )));
            load_policy(&tabs, policy);
            tabs.lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_flows_dir(flows_dir);
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            let sweeper_handle =
                spawn_run_sweeper_with_shutdown(Arc::clone(&tabs), shutdown_rx.clone());
            let mut state = DaemonState::new(Arc::clone(&tabs), &base_url)
                .with_auth_token(resolved_token.clone())
                .with_admin_token(resolved_admin_token)
                .with_shutdown(shutdown_rx.clone());
            if is_wildcard_bind {
                // When listening on 0.0.0.0 / ::, permit requests addressed by the remote host IP/DNS.
                state = state.with_allowed_hosts(None);
            }
            let app = build_router(state);

            let throttler_handle = if idle_throttle_secs > 0 {
                let threshold = std::time::Duration::from_secs(idle_throttle_secs);
                let sweep = std::time::Duration::from_secs(idle_throttle_secs.clamp(1, 5));
                Some(spawn_idle_throttler_with_shutdown(
                    Arc::clone(&tabs),
                    threshold,
                    sweep,
                    shutdown_rx.clone(),
                ))
            } else {
                None
            };

            let mut bound_unix_socket: Option<PathBuf> = None;
            let mut unix_handle = None;
            if let Some(sock) = unix_socket.map(expand_tilde) {
                let unix_listener = match bind_unix_socket(&sock) {
                    Ok(l) => l,
                    Err(e) => {
                        eprintln!("error: failed to bind unix socket {}: {e}", sock.display());
                        std::process::exit(1);
                    }
                };
                bound_unix_socket = Some(sock.clone());
                let tabs_unix = Arc::clone(&tabs);
                let unix_token = resolved_token.clone();
                let unix_shutdown = shutdown_rx.clone();
                let sock_display = sock.display().to_string();
                unix_handle = Some(tokio::spawn(async move {
                    if let Err(e) = serve_unix_listener_with_shutdown(
                        unix_listener,
                        tabs_unix,
                        unix_token,
                        unix_shutdown,
                    )
                    .await
                    {
                        eprintln!("unix socket error: {e}");
                    }
                }));
                eprintln!("Unix IPC listening on {sock_display}");
            }

            eprintln!(
                "Semantic Web Engine daemon listening on {listen_url} (public_base_url={base_url}, backend={backend:?}, max_tabs={max_tabs}, auth={auth_label}, idle_throttle_secs={idle_throttle_secs})"
            );
            let tx_for_sig = shutdown_tx.clone();
            let serve_res = serve_http_with_shutdown(listener, app, async move {
                shutdown_signal().await;
                let _ = tx_for_sig.send(true);
            })
            .await;
            let _ = shutdown_tx.send(true);
            let drain = async {
                let _ = sweeper_handle.await;
                if let Some(h) = throttler_handle {
                    let _ = h.await;
                }
                if let Some(h) = unix_handle {
                    let _ = h.await;
                }
            };
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), drain).await;
            if let Some(sock) = bound_unix_socket {
                let _ = std::fs::remove_file(sock);
            }
            // Drop live tabs cleanly on a blocking thread so Chromium flushes persistent profiles.
            let _ = tokio::task::spawn_blocking(move || drop(tabs)).await;
            if let Err(e) = serve_res {
                eprintln!("daemon server error: {e}");
                std::process::exit(1);
            }
        }
        Commands::Mcp {
            data_dir,
            max_tabs,
            backend,
            cdp_url,
            chrome_path,
            headed,
            takeover_base_url,
            takeover_bind,
            takeover_public_url,
            tools,
            policy,
            flows_dir,
        } => {
            let data_dir = resolve_data_dir(data_dir);
            let flows_dir = resolve_flows_dir(flows_dir, &data_dir);
            let chrome_path = chrome_path.map(expand_tilde);
            let chromium_cfg =
                build_chromium_config(cdp_url, chrome_path, data_dir.clone(), headed, 1280, 800);
            let tabs = Arc::new(Mutex::new(TabManager::with_router(
                data_dir,
                max_tabs,
                backend.into(),
                chromium_cfg,
            )));
            load_policy(&tabs, policy);
            tabs.lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_flows_dir(flows_dir);
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
            let sweeper_handle =
                spawn_run_sweeper_with_shutdown(Arc::clone(&tabs), shutdown_rx.clone());

            let explicit_public = takeover_public_url
                .or_else(|| std::env::var("SWE_PUBLIC_BASE_URL").ok())
                .map(|s| s.trim().trim_end_matches('/').to_string())
                .filter(|s| !s.is_empty());
            if let Some(ref pub_url) = explicit_public {
                if !pub_url.starts_with("http://") && !pub_url.starts_with("https://") {
                    eprintln!("error: --takeover-public-url / SWE_PUBLIC_BASE_URL must start with http:// or https://");
                    std::process::exit(2);
                }
            }
            let legacy_base = takeover_base_url
                .map(|s| s.trim().trim_end_matches('/').to_string())
                .filter(|s| !s.is_empty());
            if let Some(ref legacy) = legacy_base {
                match url::Url::parse(legacy) {
                    Ok(u) if matches!(u.scheme(), "http" | "https") => {}
                    _ => {
                        eprintln!(
                            "error: --takeover-base-url must be a valid http:// or https:// URL"
                        );
                        std::process::exit(2);
                    }
                }
            }

            // Decide local bind target for the embedded takeover HTTP/WS server.
            let bind_target: Option<String> = if let Some(b) = takeover_bind {
                Some(b)
            } else if explicit_public.is_some() {
                Some("127.0.0.1:0".to_string())
            } else if let Some(ref legacy) = legacy_base {
                let parsed = url::Url::parse(legacy).ok();
                if let Some(h) = parsed.as_ref().and_then(|u| u.host_str()) {
                    if is_loopback_host(h) {
                        let bind_h = h.trim_start_matches('[').trim_end_matches(']');
                        let bind_p = parsed
                            .as_ref()
                            .and_then(|u| u.port_or_known_default())
                            .unwrap_or(0);
                        Some(if bind_h.contains(':') {
                            format!("[{bind_h}]:{bind_p}")
                        } else {
                            format!("{bind_h}:{bind_p}")
                        })
                    } else {
                        // Legacy non-loopback `--takeover-base-url`: bind local loopback anyway so
                        // a reverse proxy or port forward can reach the embedded takeover server.
                        Some("127.0.0.1:0".to_string())
                    }
                } else {
                    Some("127.0.0.1:0".to_string())
                }
            } else {
                Some("127.0.0.1:0".to_string())
            };

            let mut takeover_srv_handle = None;
            let effective_takeover_url = match bind_target {
                Some(ref addr_spec) => match tokio::net::TcpListener::bind(addr_spec).await {
                    Ok(listener) => {
                        let local_addr = match listener.local_addr() {
                            Ok(a) => a,
                            Err(e) => {
                                eprintln!("mcp takeover listener addr error: {e}");
                                std::process::exit(1);
                            }
                        };
                        let local_url = format!("http://{local_addr}");
                        let advertised = if let Some(pub_url) = explicit_public {
                            pub_url
                        } else if let Some(legacy) = legacy_base {
                            if let Ok(u) = url::Url::parse(&legacy) {
                                if u.port() == Some(0) {
                                    format!(
                                        "{}://{}:{}",
                                        u.scheme(),
                                        u.host_str().unwrap_or("127.0.0.1"),
                                        local_addr.port()
                                    )
                                } else {
                                    legacy
                                }
                            } else {
                                legacy
                            }
                        } else {
                            local_url.clone()
                        };
                        // Protect non-takeover daemon routes with a random ephemeral UUID bearer token
                        // so only `/takeover/{token}` capability links and `/health` are reachable.
                        let internal_token = format!("mcp_{}", uuid::Uuid::new_v4().simple());
                        let state = DaemonState::new(Arc::clone(&tabs), &advertised)
                            .with_auth_token(Some(internal_token))
                            .with_shutdown(shutdown_rx.clone());
                        let app = build_router(state);
                        let mut srv_shutdown = shutdown_rx.clone();
                        takeover_srv_handle = Some(tokio::spawn(async move {
                            let _ = serve_http_with_shutdown(listener, app, async move {
                                while !*srv_shutdown.borrow() {
                                    if srv_shutdown.changed().await.is_err() {
                                        break;
                                    }
                                }
                            })
                            .await;
                        }));
                        if advertised != local_url {
                            eprintln!(
                                "Embedded takeover server listening on {local_url} (advertised as {advertised})"
                            );
                        }
                        advertised
                    }
                    Err(e) => {
                        let fallback = explicit_public
                            .or(legacy_base)
                            .unwrap_or_else(|| "http://127.0.0.1:7331".to_string());
                        eprintln!(
                            "warning: could not bind local takeover server on `{addr_spec}`: {e}; using {fallback}"
                        );
                        fallback
                    }
                },
                None => explicit_public
                    .or(legacy_base)
                    .unwrap_or_else(|| "http://127.0.0.1:7331".to_string()),
            };

            let tx_sig = shutdown_tx.clone();
            let sig_handle = tokio::spawn(async move {
                shutdown_signal().await;
                let _ = tx_sig.send(true);
            });
            let mcp = McpServer::new(Arc::clone(&tabs), effective_takeover_url)
                .with_all_tools(tools == ToolChoice::All);
            let res = run_mcp_stdio_with_shutdown(mcp, shutdown_rx.clone()).await;
            let _ = shutdown_tx.send(true);
            sig_handle.abort();
            let drain = async {
                let _ = sweeper_handle.await;
                if let Some(h) = takeover_srv_handle {
                    let _ = h.await;
                }
            };
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), drain).await;
            let _ = tokio::task::spawn_blocking(move || drop(tabs)).await;
            if let Err(e) = res {
                eprintln!("mcp stdio error: {e}");
                std::process::exit(1);
            }
        }
        Commands::Bench {
            iterations,
            markdown_out,
            json_out,
        } => {
            let markdown_out = markdown_out.map(expand_tilde);
            let json_out = json_out.map(expand_tilde);
            let report = bench::run_benchmarks(iterations);
            let md = bench::format_markdown_report(&report);
            println!("{md}");
            if let Some(p) = markdown_out {
                if let Some(parent) = p.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if let Err(e) = std::fs::write(&p, &md) {
                    eprintln!("failed to write markdown report {}: {e}", p.display());
                    std::process::exit(1);
                }
                eprintln!("Saved Markdown report to {}", p.display());
            }
            if let Some(p) = json_out {
                if let Some(parent) = p.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let json = serde_json::to_string_pretty(&report).unwrap_or_else(|e| {
                    eprintln!("failed to serialize json report: {e}");
                    std::process::exit(1);
                });
                if let Err(e) = std::fs::write(&p, json) {
                    eprintln!("failed to write json report {}: {e}", p.display());
                    std::process::exit(1);
                }
                eprintln!("Saved JSON report to {}", p.display());
            }
        }
        Commands::CountTokens => {
            use std::io::Read;
            let mut input = String::new();
            if let Err(e) = std::io::stdin().read_to_string(&mut input) {
                eprintln!("failed to read UTF-8 stdin: {e}");
                std::process::exit(1);
            }
            let bpe = o200k_base().unwrap_or_else(|e| {
                eprintln!("tokenizer init error: {e}");
                std::process::exit(1);
            });
            println!("{}", bpe.encode_with_special_tokens(&input).len());
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
