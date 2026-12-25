pub mod mcp;
pub mod profiles;
pub mod server;
pub mod tab_manager;

pub use mcp::{run_mcp_stdio, run_mcp_stdio_with_shutdown, McpServer};
pub use profiles::{ProfileData, ProfileStore, StoredCookie};
pub use server::{
    bind_unix_socket, build_router, serve_http, serve_http_with_shutdown, serve_unix_listener,
    serve_unix_listener_with_shutdown, serve_unix_socket, spawn_idle_throttler,
    spawn_idle_throttler_with_shutdown, spawn_run_sweeper, spawn_run_sweeper_with_shutdown,
    DaemonState,
};
pub use tab_manager::{
    parse_run_request, ActResponse, BackendFactory, ContextBackendFactory, DaemonError, RunRequest,
    SnapshotResponse, TabBackendContext, TabEvent, TabEventKind, TabLifecycle, TabManager,
    TabSummary, TakeoverSession, DEFAULT_MAX_TABS,
};
