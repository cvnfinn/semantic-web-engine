pub mod mcp;
pub mod profiles;
pub mod server;
pub mod tab_manager;

pub use mcp::{run_mcp_stdio, McpServer};
pub use profiles::{ProfileData, ProfileStore, StoredCookie};
pub use server::{
    bind_unix_socket, build_router, serve_http, serve_http_with_shutdown, serve_unix_listener,
    serve_unix_socket, spawn_idle_throttler, spawn_run_sweeper, DaemonState,
};
pub use tab_manager::{
    ActResponse, BackendFactory, ContextBackendFactory, DaemonError, RunRequest, SnapshotResponse,
    TabBackendContext, TabEvent, TabEventKind, TabLifecycle, TabManager, TabSummary,
    TakeoverSession, DEFAULT_MAX_TABS,
};
