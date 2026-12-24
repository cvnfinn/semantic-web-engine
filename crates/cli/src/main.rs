mod bench;

use backend_chromium::{
    discover_browser, discovery::default_browsers_dir, install_chrome_for_testing_with_sha256,
    BackendMode, Config as ChromiumConfig, Pool as ChromiumPool, RouterBackend, SetupVariant,
};
use backend_harness::{fixtures, HarnessBackend};
use backend_trait::{EngineBackend, LeanLoaderPolicy};
use clap::{Parser, Subcommand, ValueEnum};
use daemon::{
    bind_unix_socket, build_router, run_mcp_stdio, serve_http, serve_http_with_shutdown,
    serve_unix_listener, spawn_idle_throttler, spawn_run_sweeper, DaemonState, McpServer,
    TabManager,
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
        #[arg(long, default_value = "chrome-headless-shell")]
        variant: String,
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
        #[arg(long)]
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
        /// External takeover server base URL (if omitted, starts a local loopback takeover HTTP/WS server automatically).
        #[arg(long)]
        takeover_base_url: Option<String>,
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
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("semantic-web-engine");
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_STATE_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("semantic-web-engine");
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("semantic-web-engine");
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            if !local.is_empty() {
                return PathBuf::from(local).join("semantic-web-engine");
            }
        }
    }
    PathBuf::from(".swe-data")
}

fn expand_tilde(path: PathBuf) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path;
    };
    if s == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = s.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    path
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
        Ok(policy) => tabs.lock().unwrap().set_policy(policy),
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
            if check_only || !force {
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

            let parsed_variant = match variant.as_str() {
                "chrome-headless-shell" => SetupVariant::ChromeHeadlessShell,
                "chrome" => SetupVariant::Chrome,
                other => {
                    eprintln!(
                        "error: unknown variant `{other}` (expected `chrome-headless-shell` or `chrome`)"
                    );
                    std::process::exit(2);
                }
            };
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
            let listen_url = if bind_host.contains(':') {
                format!("http://[{bind_host}]:{bound_port}")
            } else {
                format!("http://{bind_host}:{bound_port}")
            };
            let base_url = resolved_public_base.unwrap_or_else(|| listen_url.clone());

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
            let sweeper_handle = spawn_run_sweeper(Arc::clone(&tabs));
            let state = DaemonState::new(Arc::clone(&tabs), &base_url)
                .with_auth_token(resolved_token.clone())
                .with_admin_token(resolved_admin_token);
            let app = build_router(state);

            let throttler_handle = if idle_throttle_secs > 0 {
                let threshold = std::time::Duration::from_secs(idle_throttle_secs);
                let sweep = std::time::Duration::from_secs(idle_throttle_secs.clamp(1, 5));
                Some(spawn_idle_throttler(Arc::clone(&tabs), threshold, sweep))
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
                let sock_display = sock.display().to_string();
                unix_handle = Some(tokio::spawn(async move {
                    if let Err(e) = serve_unix_listener(unix_listener, tabs_unix, unix_token).await
                    {
                        eprintln!("unix socket error: {e}");
                    }
                }));
                eprintln!("Unix IPC listening on {sock_display}");
            }

            eprintln!(
                "Semantic Web Engine daemon listening on {listen_url} (public_base_url={base_url}, backend={backend:?}, max_tabs={max_tabs}, auth={auth_label}, idle_throttle_secs={idle_throttle_secs})"
            );
            let serve_res = serve_http_with_shutdown(listener, app, shutdown_signal()).await;
            sweeper_handle.abort();
            if let Some(h) = throttler_handle {
                h.abort();
            }
            if let Some(h) = unix_handle {
                h.abort();
            }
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
            tabs.lock().unwrap().set_flows_dir(flows_dir);
            spawn_run_sweeper(Arc::clone(&tabs));

            // Start a local loopback HTTP/WS takeover server so `takeover_start` always serves
            // live interactive browser URLs backed by this MCP process's in-process `TabManager`.
            let effective_takeover_url = match takeover_base_url {
                Some(raw) => {
                    let trimmed = raw.trim().trim_end_matches('/').to_string();
                    let parsed = match url::Url::parse(&trimmed) {
                        Ok(u) if matches!(u.scheme(), "http" | "https") => u,
                        _ => {
                            eprintln!("error: --takeover-base-url must be a valid http:// or https:// URL");
                            std::process::exit(2);
                        }
                    };
                    if let Some(h) = parsed.host_str() {
                        if is_loopback_host(h) {
                            let bind_h = h.trim_start_matches('[').trim_end_matches(']');
                            let bind_p = parsed.port_or_known_default().unwrap_or(0);
                            if let Ok(listener) =
                                tokio::net::TcpListener::bind((bind_h, bind_p)).await
                            {
                                let actual_port =
                                    listener.local_addr().map(|a| a.port()).unwrap_or(bind_p);
                                let base = if bind_p == 0 {
                                    format!("{}://{}:{actual_port}", parsed.scheme(), h)
                                } else {
                                    trimmed.clone()
                                };
                                let internal_token =
                                    format!("mcp_{}", uuid::Uuid::new_v4().simple());
                                let state = DaemonState::new(Arc::clone(&tabs), &base)
                                    .with_auth_token(Some(internal_token));
                                let app = build_router(state);
                                tokio::spawn(async move {
                                    let _ = serve_http(listener, app).await;
                                });
                                base
                            } else {
                                eprintln!(
                                    "warning: --takeover-base-url `{trimmed}` could not be bound locally; ensure traffic is forwarded to this MCP process"
                                );
                                trimmed
                            }
                        } else {
                            trimmed
                        }
                    } else {
                        trimmed
                    }
                }
                None => match tokio::net::TcpListener::bind("127.0.0.1:0").await {
                    Ok(listener) => {
                        let addr = match listener.local_addr() {
                            Ok(a) => a,
                            Err(e) => {
                                eprintln!("mcp takeover listener addr error: {e}");
                                std::process::exit(1);
                            }
                        };
                        let base = format!("http://{addr}");
                        // Protect non-takeover daemon routes with a random ephemeral UUID bearer token
                        // so only `/takeover/{token}` capability links and `/health` are reachable.
                        let internal_token = format!("mcp_{}", uuid::Uuid::new_v4().simple());
                        let state = DaemonState::new(Arc::clone(&tabs), &base)
                            .with_auth_token(Some(internal_token));
                        let app = build_router(state);
                        tokio::spawn(async move {
                            let _ = serve_http(listener, app).await;
                        });
                        base
                    }
                    Err(e) => {
                        eprintln!("warning: could not bind local takeover server: {e}");
                        "http://127.0.0.1:7331".to_string()
                    }
                },
            };

            let mcp = McpServer::new(Arc::clone(&tabs), effective_takeover_url)
                .with_all_tools(tools == ToolChoice::All);
            let res = run_mcp_stdio(mcp).await;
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
