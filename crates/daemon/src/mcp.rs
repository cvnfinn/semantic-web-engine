use crate::tab_manager::{parse_run_request, TabManager};
use action_policy::{ActionOp, BatchHalt};
use base64::Engine;
use semantic_ir::{
    wire::{encode_frame, WireMessage},
    LoadingMode,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const MAX_MCP_LINE_BYTES: usize = 2 * 1024 * 1024;
const MAX_MCP_BATCH_OPS: usize = 128;
const MAX_MCP_IN_FLIGHT: usize = 16;

/// Model Context Protocol (MCP) JSON-RPC 2.0 server backed directly by `TabManager`.
#[derive(Clone)]
pub struct McpServer {
    tabs: Arc<Mutex<TabManager>>,
    takeover_base_url: String,
    all_tools: bool,
}

const DEFAULT_TOOLS: [&str; 6] = [
    "tab_open",
    "tab_close",
    "page_snapshot",
    "page_act",
    "run",
    "takeover_start",
];

fn deserialize_some<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    #[serde(default, deserialize_with = "deserialize_some")]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Serialize)]
struct JsonRpcError {
    code: i32,
    message: String,
}

impl McpServer {
    pub fn new(tabs: Arc<Mutex<TabManager>>, takeover_base_url: impl Into<String>) -> Self {
        Self {
            tabs,
            takeover_base_url: takeover_base_url.into(),
            all_tools: false,
        }
    }

    /// Offers every tool, not only `DEFAULT_TOOLS`.
    pub fn with_all_tools(mut self, all: bool) -> Self {
        self.all_tools = all;
        self
    }

    fn tools(&self) -> Vec<Value> {
        let Value::Array(mut tools) = tool_definitions() else {
            unreachable!("a list");
        };
        tools.retain(|t| self.all_tools || DEFAULT_TOOLS.iter().any(|name| t["name"] == *name));
        tools
    }

    fn lock_tabs(&self) -> std::sync::MutexGuard<'_, TabManager> {
        self.tabs.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Processes a single JSON-RPC 2.0 request line, returning `Some(response_json)` for requests
    /// or `None` for notifications.
    pub fn handle_line(&self, line: &str) -> Option<String> {
        let req: JsonRpcRequest = match serde_json::from_str(line) {
            Ok(r) => r,
            Err(err) => {
                let resp = JsonRpcResponse {
                    jsonrpc: "2.0",
                    id: Value::Null,
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32700,
                        message: format!("Parse error: {err}"),
                    }),
                };
                return serde_json::to_string(&resp).ok();
            }
        };

        // JSON-RPC notifications omit `id` and expect no reply.
        let id = req.id?;

        let resp = match req.method.as_str() {
            "initialize" => ok_resp(
                id,
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {
                        "tools": {},
                        "resources": {}
                    },
                    "serverInfo": {
                        "name": "semantic-web-engine",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            ),
            "ping" => ok_resp(id, json!({})),
            "tools/list" => ok_resp(id, json!({ "tools": self.tools() })),
            "tools/call" => self.handle_tool_call(id, &req.params),
            "resources/list" => self.handle_resources_list(id),
            "resources/read" => self.handle_resources_read(id, &req.params),
            other => err_resp(id, -32601, format!("Method not found: {other}")),
        };

        serde_json::to_string(&resp).ok()
    }

    fn handle_resources_list(&self, id: Value) -> JsonRpcResponse {
        let tabs = self.lock_tabs().list_tabs();
        let resources: Vec<Value> = tabs
            .into_iter()
            .map(|t| {
                json!({
                    "uri": format!("swe://tab/{}", t.tab_id),
                    "name": if t.title.is_empty() { t.tab_id.clone() } else { format!("{} ({})", t.title, t.tab_id) },
                    "description": t.url,
                    "mimeType": "text/plain"
                })
            })
            .collect();
        ok_resp(id, json!({ "resources": resources }))
    }

    fn handle_resources_read(&self, id: Value, params: &Value) -> JsonRpcResponse {
        let Some(uri) = params.get("uri").and_then(|v| v.as_str()) else {
            return err_resp(id, -32602, "missing `uri`".into());
        };
        let Some(tab_id) = uri.strip_prefix("swe://tab/") else {
            return err_resp(id, -32602, format!("unsupported resource uri: {uri}"));
        };
        match TabManager::snapshot_concurrent(&self.tabs, tab_id) {
            Ok(snap) => ok_resp(
                id,
                json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": "text/plain",
                        "text": snap.shorthand
                    }]
                }),
            ),
            Err(e) => err_resp(id, -32000, e.to_string()),
        }
    }

    fn handle_tool_call(&self, id: Value, params: &Value) -> JsonRpcResponse {
        let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
            return err_resp(id, -32602, "missing tool `name`".into());
        };
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));

        let is_hidden = !self.all_tools && !DEFAULT_TOOLS.contains(&name);
        let result = match name {
            _ if is_hidden
                && tool_definitions()
                    .as_array()
                    .is_some_and(|all| all.iter().any(|t| t["name"] == name)) =>
            {
                Err(format!(
                    "`{name}` is only offered when swe is started with --tools all"
                ))
            }
            "tab_open" => self.tool_tab_open(&args),
            "tab_list" => self.tool_tab_list(),
            "tab_close" => self.tool_tab_close(&args),
            "tab_hibernate" => self.tool_tab_hibernate(&args),
            "page_snapshot" => self.tool_page_snapshot(&args),
            "page_navigate" => self.tool_page_navigate(&args),
            "page_load_html" => self.tool_page_load_html(&args),
            "page_act" => self.tool_page_act(&args),
            "page_scroll" => self.tool_page_scroll(&args),
            "page_peek" => self.tool_page_peek(&args),
            "site_loading_mode" => self.tool_site_loading_mode(&args),
            "run" => self.tool_run(args),
            "takeover_start" => self.tool_takeover_start(&args),
            "takeover_end" => self.tool_takeover_end(&args),
            other => Err(format!("unknown tool: {other}")),
        };

        match result {
            Ok(payload) => ok_resp(id, payload),
            Err(msg) => ok_resp(
                id,
                json!({
                    "isError": true,
                    "content": [{ "type": "text", "text": msg }]
                }),
            ),
        }
    }

    fn tool_tab_open(&self, args: &Value) -> Result<Value, String> {
        let url = args.get("url").and_then(|v| v.as_str());
        let html = args.get("html").and_then(|v| v.as_str());
        let profile = args.get("profile").and_then(|v| v.as_str());
        let alerts_subscribed = args
            .get("alerts_subscribed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let loading_mode = match args.get("loading_mode") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                serde_json::from_value::<LoadingMode>(v.clone()).map_err(|e| {
                    format!("invalid `loading_mode` (expected `lean` or `full`): {e}")
                })?,
            ),
        };

        let snap = TabManager::open_tab_concurrent(
            &self.tabs,
            url,
            html,
            profile,
            loading_mode,
            alerts_subscribed,
        )
        .map_err(|e| e.to_string())?;

        Ok(json!({
            "content": [{
                "type": "text",
                "text": format!("tab_id: {}\nwire_bytes: {}\n\n{}", snap.tab_id, snap.wire_bytes_len, snap.shorthand)
            }]
        }))
    }

    fn tool_tab_list(&self) -> Result<Value, String> {
        let list = self.lock_tabs().list_tabs();
        Ok(json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string_pretty(&list).unwrap_or_default()
            }]
        }))
    }

    fn tool_tab_close(&self, args: &Value) -> Result<Value, String> {
        let tab_id = req_str(args, "tab_id")?;
        TabManager::close_tab_concurrent(&self.tabs, tab_id).map_err(|e| e.to_string())?;
        Ok(json!({
            "content": [{ "type": "text", "text": format!("closed tab {tab_id}") }]
        }))
    }

    fn tool_tab_hibernate(&self, args: &Value) -> Result<Value, String> {
        let tab_id = req_str(args, "tab_id")?;
        let summary =
            TabManager::hibernate_tab_concurrent(&self.tabs, tab_id).map_err(|e| e.to_string())?;
        Ok(json!({
            "content": [{
                "type": "text",
                "text": format!(
                    "hibernated tab {} ({}) — memory & live tab slot released; will lazily rehydrate on next access.\n{}",
                    summary.tab_id,
                    summary.url,
                    serde_json::to_string_pretty(&summary).unwrap_or_default()
                )
            }]
        }))
    }

    fn tool_page_snapshot(&self, args: &Value) -> Result<Value, String> {
        let tab_id = req_str(args, "tab_id")?;
        let include_binary = args
            .get("include_binary_base64")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let snap =
            TabManager::snapshot_concurrent(&self.tabs, tab_id).map_err(|e| e.to_string())?;
        let mut content = vec![json!({ "type": "text", "text": snap.shorthand })];
        if include_binary {
            if let Ok(bin) = encode_frame(&WireMessage::Snapshot(snap.frame)) {
                let b64 = base64::engine::general_purpose::STANDARD.encode(bin);
                content.push(json!({
                    "type": "text",
                    "text": format!("binary_ir_base64: {b64}")
                }));
            }
        }
        Ok(json!({ "content": content }))
    }

    fn tool_page_navigate(&self, args: &Value) -> Result<Value, String> {
        let tab_id = req_str(args, "tab_id")?;
        let url = req_str(args, "url")?;
        let snap = TabManager::navigate_concurrent(&self.tabs, tab_id, url, None)
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "content": [{ "type": "text", "text": snap.shorthand }]
        }))
    }

    fn tool_page_load_html(&self, args: &Value) -> Result<Value, String> {
        let tab_id = req_str(args, "tab_id")?;
        let url = args
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("https://inline.local/");
        let html = req_str(args, "html")?;
        let snap = TabManager::load_html_concurrent(&self.tabs, tab_id, url, html, None)
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "content": [{ "type": "text", "text": snap.shorthand }]
        }))
    }

    fn tool_page_act(&self, args: &Value) -> Result<Value, String> {
        let tab_id = req_str(args, "tab_id")?;
        let approval_token = args.get("approval_token").and_then(|v| v.as_str());
        let given = |name: &str| args.get(name).filter(|v| !v.is_null());
        if given("action").is_some() && given("batch").is_some() {
            return Err("give `action` or `batch`, not both".into());
        }
        let ops: Vec<ActionOp> = if let Some(batch_val) = given("batch") {
            let steps = batch_val.as_array().ok_or("`batch` must be an array")?;
            if steps.len() > MAX_MCP_BATCH_OPS {
                return Err(format!(
                    "`batch` exceeds maximum of {MAX_MCP_BATCH_OPS} operations"
                ));
            }
            let read = |(i, step): (usize, &Value)| {
                serde_json::from_value(step.clone())
                    .map_err(|e| format!("invalid `batch[{i}]`: {e}"))
            };
            steps
                .iter()
                .enumerate()
                .map(read)
                .collect::<Result<_, _>>()?
        } else if let Some(action_val) = given("action") {
            vec![serde_json::from_value(action_val.clone())
                .map_err(|e| format!("invalid `action`: {e}"))?]
        } else {
            return Err("provide either `batch` (array of ops) or `action` (single op)".into());
        };

        let res = TabManager::act_concurrent(&self.tabs, tab_id, &ops, approval_token, None)
            .map_err(|e| e.to_string())?;

        let text = if !res.diff_shorthand.is_empty() {
            if let Some(ref halt) = res.halt {
                let header_has_halt = res
                    .diff_shorthand
                    .lines()
                    .next()
                    .is_some_and(|line| line.contains("halted"));
                if !header_has_halt {
                    format!(
                        "[batch: {}/{} halted — {}]\n{}",
                        res.completed,
                        res.total,
                        halt.short_description(),
                        res.diff_shorthand
                    )
                } else {
                    res.diff_shorthand
                }
            } else {
                res.diff_shorthand
            }
        } else if let Some(ref halt) = res.halt {
            format!(
                "[batch: {}/{} halted — {}]\n\n{}",
                res.completed,
                res.total,
                halt.short_description(),
                res.snapshot_shorthand
            )
        } else if ops.is_empty() {
            format!("[batch: 0/0 ok]\n\n{}", res.snapshot_shorthand)
        } else {
            res.snapshot_shorthand
        };
        let more = match &res.halt {
            Some(BatchHalt::TargetNotUnique {
                matches,
                candidates,
                ..
            }) => {
                let mut more = String::new();
                if !candidates.is_empty() {
                    more +=
                        "\n\npossible targets (if two are equal, use the `id` from page_snapshot):";
                }
                // One JSON object per line.
                more.extend(candidates.iter().map(|c| format!("\n{}", json!(c))));
                if *matches == 0 {
                    more +=
                        "\n\nRows that a long list has not drawn yet are not searched. Scroll or \
                             filter it first.";
                }
                more
            }
            Some(BatchHalt::ApprovalRequired { pending }) => format!(
                "\n\nneeds approval: {}\nCall takeover_start and give a person the URL. Once they have \
                 approved it there, repeat the step with approval_token {}. If what is named here \
                 has changed by then, that needs a new approval.",
                pending.action_summary, pending.token
            ),
            // The first line of the reply only has room for 80 letters.
            Some(BatchHalt::BackendError { message }) if message.len() > 60 => {
                format!("\n\nreason: {}", shorthand::escape_quoted(message, 400))
            }
            _ => String::new(),
        };
        let text = text + &more;
        Ok(json!({
            "content": [{ "type": "text", "text": text }]
        }))
    }

    fn tool_page_scroll(&self, args: &Value) -> Result<Value, String> {
        let tab_id = req_str(args, "tab_id")?;
        let dx_f64 = args.get("dx_px").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let dy_f64 = args.get("dy_px").and_then(|v| v.as_f64()).unwrap_or(500.0);
        if !dx_f64.is_finite() || !dy_f64.is_finite() {
            return Err("`dx_px` and `dy_px` must be finite numbers".into());
        }
        let dx_px = dx_f64 as f32;
        let dy_px = dy_f64 as f32;
        let target_id = match args.get("id") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let raw = v
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| "invalid u32 `id` handle".to_string())?;
                Some(raw)
            }
        };

        let res = TabManager::act_concurrent(
            &self.tabs,
            tab_id,
            &[ActionOp::Scroll {
                id: target_id,
                dx_px,
                dy_px,
            }],
            None,
            None,
        )
        .map_err(|e| e.to_string())?;
        let text = if let Some(ref halt) = res.halt {
            format!(
                "[batch: {}/{} halted — {}]\n{}\n\n{}",
                res.completed,
                res.total,
                halt.short_description(),
                res.diff_shorthand,
                res.snapshot_shorthand
            )
        } else {
            format!("{}\n\n{}", res.diff_shorthand, res.snapshot_shorthand)
        };
        Ok(json!({
            "content": [{
                "type": "text",
                "text": text
            }]
        }))
    }

    fn tool_page_peek(&self, args: &Value) -> Result<Value, String> {
        let tab_id = req_str(args, "tab_id")?;
        let handle = args
            .get("id")
            .and_then(|v| v.as_u64())
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| "missing or invalid u32 integer `id` handle".to_string())?;
        let max_dim = match args.get("max_dim_px") {
            None | Some(Value::Null) => 192u32,
            Some(v) => v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| "invalid u32 `max_dim_px`".to_string())?,
        };

        let peek = TabManager::peek_concurrent(&self.tabs, tab_id, handle, max_dim)
            .map_err(|e| e.to_string())?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&peek.image_bytes);
        Ok(json!({
            "content": [
                {
                    "type": "image",
                    "data": b64,
                    "mimeType": peek.mime_type
                },
                {
                    "type": "text",
                    "text": format!(
                        "peek(#{}) {}x{}px ({} bytes PNG, fetched_lazy_asset={})",
                        peek.handle,
                        peek.width_px,
                        peek.height_px,
                        peek.image_bytes.len(),
                        peek.fetched_lazy_asset
                    )
                }
            ]
        }))
    }

    fn tool_site_loading_mode(&self, args: &Value) -> Result<Value, String> {
        let tab_id = args.get("tab_id").and_then(|v| v.as_str());
        let host_or_url = req_str(args, "host_or_url")?;
        let mode: LoadingMode = serde_json::from_value(
            args.get("mode")
                .cloned()
                .ok_or_else(|| "missing `mode` (`lean` or `full`)".to_string())?,
        )
        .map_err(|e| format!("invalid `mode`: {e}"))?;
        TabManager::set_site_loading_mode_concurrent(&self.tabs, tab_id, host_or_url, mode)
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "content": [{ "type": "text", "text": format!("loading_mode for {host_or_url} set to {mode:?}") }]
        }))
    }

    fn tool_run(&self, args: Value) -> Result<Value, String> {
        let req = parse_run_request(args)?;
        let reply = TabManager::run_concurrent(&self.tabs, req).map_err(|e| e.to_string())?;
        Ok(json!({ "content": [{ "type": "text", "text": reply.to_string() }] }))
    }

    fn tool_takeover_start(&self, args: &Value) -> Result<Value, String> {
        let tab_id = req_str(args, "tab_id")?;
        let tk = TabManager::start_takeover_concurrent(&self.tabs, tab_id, &self.takeover_base_url)
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "content": [{
                "type": "text",
                "text": format!("Live takeover started (FULL loading enabled).\nURL: {}\nToken: {}", tk.takeover_url, tk.token)
            }]
        }))
    }

    fn tool_takeover_end(&self, args: &Value) -> Result<Value, String> {
        let tab_id = req_str(args, "tab_id")?;
        TabManager::end_takeover_by_tab_concurrent(&self.tabs, tab_id)
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "content": [{ "type": "text", "text": format!("Live takeover ended for {tab_id}; zero-paint LEAN mode restored.") }]
        }))
    }
}

async fn read_bounded_mcp_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<Option<bool>> {
    buf.clear();
    let n = {
        let mut limited = reader.take((max_bytes + 1) as u64);
        limited.read_until(b'\n', buf).await?
    };
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes {
        // Drain the rest of the oversized line in small chunks without growing `buf`
        // so subsequent JSON-RPC requests remain cleanly framed.
        if !buf.ends_with(b"\n") {
            let mut discard = Vec::with_capacity(4096);
            loop {
                discard.clear();
                let m = {
                    let mut chunk = reader.take(4096);
                    chunk.read_until(b'\n', &mut discard).await?
                };
                if m == 0 || discard.ends_with(b"\n") {
                    break;
                }
            }
        }
        return Ok(Some(true));
    }
    Ok(Some(false))
}

fn never_shutdown() -> tokio::sync::watch::Receiver<bool> {
    static TX: std::sync::OnceLock<tokio::sync::watch::Sender<bool>> = std::sync::OnceLock::new();
    TX.get_or_init(|| tokio::sync::watch::channel(false).0)
        .subscribe()
}

/// Runs the MCP server over newline-delimited stdin/stdout (standard MCP stdio transport).
pub async fn run_mcp_stdio(server: McpServer) -> std::io::Result<()> {
    run_mcp_stdio_with_shutdown(server, never_shutdown()).await
}

/// Runs the MCP server over stdio until EOF or `shutdown_rx` signals `true`, dispatching
/// concurrent JSON-RPC requests with bounded concurrency so slow tabs never block sibling calls.
pub async fn run_mcp_stdio_with_shutdown(
    server: McpServer,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    run_mcp_io_with_shutdown(server, tokio::io::stdin(), tokio::io::stdout(), shutdown_rx).await
}

#[cfg(test)]
pub(crate) async fn run_mcp_io<R, W>(server: McpServer, input: R, output: W) -> std::io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    run_mcp_io_with_shutdown(server, input, output, never_shutdown()).await
}

pub(crate) async fn run_mcp_io_with_shutdown<R, W>(
    server: McpServer,
    input: R,
    mut output: W,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut reader = BufReader::new(input);
    let mut buf = Vec::new();
    let in_flight_sem = Arc::new(tokio::sync::Semaphore::new(MAX_MCP_IN_FLIGHT));
    let (reply_tx, mut reply_rx) =
        tokio::sync::mpsc::channel::<Option<String>>(MAX_MCP_IN_FLIGHT * 2);
    let mut pending: usize = 0;
    let mut eof = false;
    let mut shutting_down = *shutdown_rx.borrow();

    loop {
        if (eof || shutting_down) && pending == 0 {
            break;
        }
        tokio::select! {
            biased;
            maybe_reply = reply_rx.recv(), if pending > 0 => {
                match maybe_reply {
                    Some(Some(reply)) => {
                        pending = pending.saturating_sub(1);
                        output.write_all(reply.as_bytes()).await?;
                        output.write_all(b"\n").await?;
                        output.flush().await?;
                    }
                    Some(None) => {
                        pending = pending.saturating_sub(1);
                    }
                    None => {
                        pending = 0;
                    }
                }
            }
            changed = shutdown_rx.changed(), if !shutting_down => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    shutting_down = true;
                }
            }
            line_res = read_bounded_mcp_line(&mut reader, &mut buf, MAX_MCP_LINE_BYTES), if !eof && !shutting_down && pending < MAX_MCP_IN_FLIGHT => {
                let Some(oversized) = line_res? else {
                    eof = true;
                    continue;
                };
                if oversized {
                    if let Ok(reply) = serde_json::to_string(&err_resp(
                        Value::Null,
                        -32700,
                        format!("Parse error: request line exceeds {MAX_MCP_LINE_BYTES} byte limit"),
                    )) {
                        output.write_all(reply.as_bytes()).await?;
                        output.write_all(b"\n").await?;
                        output.flush().await?;
                    }
                    continue;
                }
                let Ok(line) = std::str::from_utf8(&buf) else {
                    if let Ok(reply) = serde_json::to_string(&err_resp(
                        Value::Null,
                        -32700,
                        "Parse error: invalid UTF-8 input".into(),
                    )) {
                        output.write_all(reply.as_bytes()).await?;
                        output.write_all(b"\n").await?;
                        output.flush().await?;
                    }
                    continue;
                };
                let trimmed = line.trim().to_string();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(permit) = Arc::clone(&in_flight_sem).acquire_owned().await else {
                    break;
                };
                let srv = server.clone();
                let tx = reply_tx.clone();
                pending += 1;
                tokio::spawn(async move {
                    let _permit = permit;
                    let trimmed_for_err = trimmed.clone();
                    let reply_opt = match tokio::task::spawn_blocking(move || srv.handle_line(&trimmed)).await {
                        Ok(opt) => opt,
                        Err(join_err) => {
                            let id = serde_json::from_str::<Value>(&trimmed_for_err)
                                .ok()
                                .and_then(|v| v.get("id").cloned())
                                .unwrap_or(Value::Null);
                            serde_json::to_string(&err_resp(
                                id,
                                -32603,
                                format!("Internal error: worker task failed: {join_err}"),
                            ))
                            .ok()
                        }
                    };
                    let _ = tx.send(reply_opt).await;
                });
            }
        }
    }
    Ok(())
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("missing string argument `{key}`"))
}

fn ok_resp(id: Value, result: Value) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: Some(result),
        error: None,
    }
}

fn err_resp(id: Value, code: i32, message: String) -> JsonRpcResponse {
    JsonRpcResponse {
        jsonrpc: "2.0",
        id,
        result: None,
        error: Some(JsonRpcError { code, message }),
    }
}

fn tool_definitions() -> Value {
    let target_properties = json!({
        "role": { "type": "string", "enum": ["button", "link", "input", "select", "tab", "menu_item", "switch"], "description": "input is also a checkbox, radio button or text area. select is also a combobox. An option of a list that the page draws itself is a menu_item" },
        "label": { "type": "string", "description": "The whole label. Case and spaces do not matter" },
        "row": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Column header to whole cell text, e.g. {\"Invoice\": \"INV-10\"}. Case matters in the cell text. An empty cell is \"\". A column without a header is \"1\", \"2\", ... For a control outside of table rows: {}" },
        "under": { "type": "string", "description": "Text of the last heading before the control, or of the next one if the control comes before the title of its own card, or \"\" if there is none" }
    });
    let target_patch_schema = json!({
        "type": "object",
        "description": "Only the fields that change: role, label, row, under (pass null for row or under to clear it)",
        "additionalProperties": false,
        "properties": {
            "role": { "type": "string", "enum": ["button", "link", "input", "select", "tab", "menu_item", "switch"] },
            "label": { "type": "string" },
            "row": { "type": ["object", "null"], "additionalProperties": { "type": "string" } },
            "under": { "type": ["string", "null"] }
        }
    });
    let dismiss_schema = json!({
        "type": "object",
        "description": "A control, like {\"role\": \"button\", \"label\": \"Close\"}, to click first if it is there, now and in later runs",
        "required": ["role", "label"],
        "additionalProperties": false,
        "properties": target_properties
    });
    let op = json!({
        "type": "object",
        "required": ["op"],
        "description": "click, fill, select and check need `id` or `target`; key_press and scroll can have one.",
        "properties": {
            "op": { "type": "string", "enum": ["click", "click_at", "fill", "select", "check", "key_press", "scroll", "navigate", "fill_form"] },
            "id": { "type": "integer", "description": "Node #id from the latest snapshot or diff" },
            "target": {
                "type": "object",
                "description": "Names the control instead of `id`. Searches the whole page, also what is out of view, scrolls to it, and stops without acting unless exactly one control fits. Rows that a long list has not drawn yet are not searched or counted, so scroll or filter it first. Prefer this for a control in a table row.",
                "required": ["role", "label"],
                "additionalProperties": false,
                "properties": target_properties
            },
            "value": { "type": "string", "description": "fill: the text. select: the whole text of the option, or its value" },
            "checked": { "type": "boolean", "description": "check: the wanted state" },
            "key": { "type": "string", "description": "key_press: one character, or Enter, Tab, Escape, Backspace, Delete, Insert, Space, ArrowUp, ArrowDown, ArrowLeft, ArrowRight, Home, End, PageUp, PageDown, F1 to F12. No combinations" },
            "url": { "type": "string", "description": "navigate" },
            "fields": {
                "type": "array",
                "description": "fill_form: all fields at once. Nothing is filled in unless each fits exactly one control, and nothing is submitted",
                "items": {
                    "type": "object",
                    "required": ["label"],
                    "additionalProperties": false,
                    "properties": {
                        "label": { "type": "string" },
                        "value": { "type": "string", "description": "The text, or the text of the option" },
                        "checked": { "type": "boolean", "description": "For a checkbox, radio button or switch" }
                    }
                }
            },
            "under": { "type": "string", "description": "fill_form: the heading above the fields, if labels occur more than once" },
            "dialog": { "type": "string", "description": "The question that the page will ask during this step, word for word, to answer it with yes. Any other one is answered with no and stops the batch" },
            "x_pct": { "type": "number", "description": "click_at: 0-100 across the viewport" },
            "y_pct": { "type": "number", "description": "click_at: 0-100 down the viewport" },
            "dx_px": { "type": "number", "description": "scroll" },
            "dy_px": { "type": "number", "description": "scroll" }
        }
    });
    json!([
        {
            "name": "tab_open",
            "description": "Open a new live tab (1-100 tabs supported) with optional persistent profile and lean/full loading mode, returning its compact semantic viewport map.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "URL or built-in fixture:// URL (e.g. fixture://shop-checkout, fixture://github-pr, fixture://saas-dashboard, fixture://flight-booking, fixture://enterprise-spa)" },
                    "html": { "type": "string", "description": "Optional raw HTML document to load directly" },
                    "profile": { "type": "string", "description": "Named persistent profile (or omit for ephemeral tab)" },
                    "loading_mode": { "type": "string", "enum": ["lean", "full"] },
                    "alerts_subscribed": { "type": "boolean" }
                }
            }
        },
        {
            "name": "tab_list",
            "description": "List all open tabs with lifecycle state, loading mode, and URL.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "tab_close",
            "description": "Close an open tab by tab_id.",
            "inputSchema": {
                "type": "object",
                "required": ["tab_id"],
                "properties": { "tab_id": { "type": "string" } }
            }
        },
        {
            "name": "tab_hibernate",
            "description": "Hibernate a tab (retaining URL, title, profile, and live DOM snapshot while dropping layout/DOM memory and releasing its live tab slot; lazily rehydrates on next snapshot/act/navigate). A page from a server is loaded again, so take a new page_snapshot: its old #ids are gone.",
            "inputSchema": {
                "type": "object",
                "required": ["tab_id"],
                "properties": { "tab_id": { "type": "string" } }
            }
        },
        {
            "name": "page_snapshot",
            "description": "Fetch the current zero-paint ultra-compact semantic shorthand map of the visible viewport (with optional Canonical Binary IR base64).",
            "inputSchema": {
                "type": "object",
                "required": ["tab_id"],
                "properties": {
                    "tab_id": { "type": "string" },
                    "include_binary_base64": { "type": "boolean" }
                }
            }
        },
        {
            "name": "page_navigate",
            "description": "Navigate an existing tab to a URL or fixture:// page and return its compact viewport map.",
            "inputSchema": {
                "type": "object",
                "required": ["tab_id", "url"],
                "properties": {
                    "tab_id": { "type": "string" },
                    "url": { "type": "string" }
                }
            }
        },
        {
            "name": "page_load_html",
            "description": "Load raw HTML into an existing tab and return its compact viewport map.",
            "inputSchema": {
                "type": "object",
                "required": ["tab_id", "html"],
                "properties": {
                    "tab_id": { "type": "string" },
                    "url": { "type": "string" },
                    "html": { "type": "string" }
                }
            }
        },
        {
            "name": "page_act",
            "description": "Execute a single semantic action or safe multi-step batch, each step on a node #id or on a control named by role and label (with automatic halt on popup occlusion, layout shift, or policy gate) and return a minimal settled diff.",
            "inputSchema": {
                "type": "object",
                "required": ["tab_id"],
                "properties": {
                    "tab_id": { "type": "string" },
                    "action": op,
                    "batch": { "type": "array", "items": op, "description": "Steps run in order; the first one that cannot run stops the rest" },
                    "approval_token": { "type": "string", "description": "Human-approved token for a previously gated risky action" }
                }
            }
        },
        {
            "name": "page_scroll",
            "description": "Scroll the viewport or a scrollable container and return the settled diff and updated viewport map.",
            "inputSchema": {
                "type": "object",
                "required": ["tab_id"],
                "properties": {
                    "tab_id": { "type": "string" },
                    "id": { "type": "integer" },
                    "dx_px": { "type": "number" },
                    "dy_px": { "type": "number" }
                }
            }
        },
        {
            "name": "page_peek",
            "description": "On-demand surgical peek: lazily download (if skipped) and render a tiny cropped PNG of just node #id (image, SVG icon, or <canvas>).",
            "inputSchema": {
                "type": "object",
                "required": ["tab_id", "id"],
                "properties": {
                    "tab_id": { "type": "string" },
                    "id": { "type": "integer" },
                    "max_dim_px": { "type": "integer" }
                }
            }
        },
        {
            "name": "site_loading_mode",
            "description": "Switch a domain between `lean` (skip ads/video/unviewed images) and `full` (per-site fallback for finicky sites).",
            "inputSchema": {
                "type": "object",
                "required": ["host_or_url", "mode"],
                "properties": {
                    "tab_id": { "type": "string" },
                    "host_or_url": { "type": "string" },
                    "mode": { "type": "string", "enum": ["lean", "full"] }
                }
            }
        },
        {
            "name": "run",
            "description": "Save a task you have just done in a tab, and do it again later for other values without a model. To save: `save` (its name), `tab_id`, and `params` with a name for every value you typed or chose, like {\"invoice\": \"INV-10\"}. To do it: `name` and `args`. If a step cannot be done, the reply has `stopped_at`, `step_state`, the page and the controls that come close: continue with `run_id`, `from` and, if the page has changed, `patch` or `dismiss`. A change that works is stored. A step that sends something is never sent twice. Passwords and PINs are read from the environment. If one is not set, the reply names the variable.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "save": { "type": "string", "description": "Save the actions of `tab_id` under this name" },
                    "tab_id": { "type": "string", "description": "With `save`: the tab the task was done in. With `name`: do it in this tab, not in a new one, for example because it has the right profile" },
                    "from": { "type": "integer", "description": "With `save`: number of the first action, 1 is the oldest. With `run_id`: `stopped_at`, or the step after it if that step is done" },
                    "to": { "type": "integer", "description": "With `save`: number of the last action" },
                    "params": { "type": "object", "description": "With `save`: name and value, as used this time, of everything that will be different next time" },
                    "repeatable": { "type": "array", "items": { "type": "integer" }, "description": "With `save`: actions that do no harm when done twice, like opening a menu. Actions of the tab are counted from 1, the reply of a save has the number of each as `action`" },
                    "optional": { "type": "array", "items": { "type": "integer" }, "description": "With `save`: actions to leave out when their control is not there, counted in the same way" },
                    "name": { "type": "string", "description": "Do this saved task" },
                    "args": { "type": "object", "description": "With `name`: a value for every parameter that is not secret" },
                    "run_id": { "type": "string", "description": "Continue this stopped run" },
                    "patch": {
                        "type": "object",
                        "description": "What changes in the step it stopped at",
                        "properties": {
                            "target": target_patch_schema,
                            "expect": { "type": "string", "description": "A whole text that the page shows once the step has worked" },
                            "wait_s": { "type": "number", "description": "How long to wait for the control and for the result" }
                        }
                    },
                    "dismiss": dismiss_schema,
                    "approval_token": { "type": "string", "description": "From the stop reply, once a person has approved the step" }
                }
            }
        },
        {
            "name": "takeover_start",
            "description": "Start a Live Human Takeover session (login / 2FA handoff), temporarily enabling full loading and returning the takeover URL.",
            "inputSchema": {
                "type": "object",
                "required": ["tab_id"],
                "properties": { "tab_id": { "type": "string" } }
            }
        },
        {
            "name": "takeover_end",
            "description": "End a Live Human Takeover session and immediately restore zero-paint lean mode.",
            "inputSchema": {
                "type": "object",
                "required": ["tab_id"],
                "properties": { "tab_id": { "type": "string" } }
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_handles_null_id_and_rejects_oversized_batch_and_u32_overflow() {
        let tmp = tempfile::tempdir().unwrap();
        let tabs = Arc::new(Mutex::new(TabManager::new(tmp.path(), 5)));
        let srv = McpServer::new(tabs, "http://127.0.0.1:7331").with_all_tools(true);

        // Omitted `id` is a notification -> no response.
        assert!(srv
            .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .is_none());

        // Explicit `"id": null` is a valid JSON-RPC request -> MUST return a response with `"id": null`.
        let null_reply = srv
            .handle_line(r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#)
            .expect("ping with id:null must reply");
        let parsed: Value = serde_json::from_str(&null_reply).unwrap();
        assert_eq!(parsed["id"], Value::Null);
        assert!(parsed.get("result").is_some());

        // Batch > 128 rejected cleanly.
        let open_reply = srv
            .handle_line(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"tab_open","arguments":{"url":"fixture://shop-checkout"}}}"#,
            )
            .unwrap();
        let open_v: Value = serde_json::from_str(&open_reply).unwrap();
        let text = open_v["result"]["content"][0]["text"].as_str().unwrap();
        let tab_id = text
            .lines()
            .next()
            .unwrap()
            .strip_prefix("tab_id: ")
            .unwrap()
            .to_string();

        let big_batch: Vec<Value> = (0..129)
            .map(|_| json!({ "op": "scroll", "dy_px": 10.0 }))
            .collect();
        let act_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "page_act",
                "arguments": { "tab_id": tab_id, "batch": big_batch }
            }
        });
        let act_reply: Value =
            serde_json::from_str(&srv.handle_line(&act_req.to_string()).unwrap()).unwrap();
        assert_eq!(act_reply["result"]["isError"], true);
        assert!(act_reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("128"));

        // Overflowing u32 handle rejected instead of silently truncated.
        let peek_req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "page_peek",
                "arguments": { "tab_id": tab_id, "id": 4294967297u64 }
            }
        });
        let peek_reply: Value =
            serde_json::from_str(&srv.handle_line(&peek_req.to_string()).unwrap()).unwrap();
        assert_eq!(peek_reply["result"]["isError"], true);

        // Scroll halt surfaced instead of discarded.
        let scroll_req = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "page_scroll",
                "arguments": { "tab_id": tab_id, "id": 999999u64, "dy_px": 100.0 }
            }
        });
        let scroll_reply: Value =
            serde_json::from_str(&srv.handle_line(&scroll_req.to_string()).unwrap()).unwrap();
        assert!(scroll_reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("halted"));
    }

    #[tokio::test]
    async fn mcp_io_recovers_from_invalid_utf8_without_exiting() {
        let tmp = tempfile::tempdir().unwrap();
        let tabs = Arc::new(Mutex::new(TabManager::new(tmp.path(), 5)));
        let srv = McpServer::new(tabs, "http://127.0.0.1:7331");

        let mut input = Vec::new();
        input.extend_from_slice(b"\xff\xfe\xfd\n");
        input.extend_from_slice(br#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#);
        input.push(b'\n');

        let mut output = Vec::new();
        run_mcp_io(srv, &input[..], &mut output).await.unwrap();
        let out_str = String::from_utf8(output).unwrap();
        let lines: Vec<Value> = out_str
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["error"]["code"], -32700);
        assert_eq!(lines[1]["id"], 7);
        assert!(lines[1].get("result").is_some());
    }
}
