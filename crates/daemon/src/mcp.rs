use crate::tab_manager::TabManager;
use action_policy::{ActionOp, BatchHalt, SafetyPolicy};
use base64::Engine;
use semantic_ir::{
    wire::{encode_frame, WireMessage},
    LoadingMode,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// Model Context Protocol (MCP) JSON-RPC 2.0 server backed directly by `TabManager`.
#[derive(Clone)]
pub struct McpServer {
    tabs: Arc<Mutex<TabManager>>,
    takeover_base_url: String,
}

#[derive(Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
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
        }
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
            "tools/list" => ok_resp(id, json!({ "tools": tool_definitions() })),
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

        let result = match name {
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
            "policy_configure" => self.tool_policy_configure(&args),
            "policy_approve" => self.tool_policy_approve(&args),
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
                "\n\nneeds approval: {}\nOnce a person has approved it, repeat the step with \
                 approval_token {}. If what is named here has changed by then, that needs a new \
                 approval.",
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
        let dx_px = args.get("dx_px").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
        let dy_px = args.get("dy_px").and_then(|v| v.as_f64()).unwrap_or(500.0) as f32;
        let target_id = args.get("id").and_then(|v| v.as_u64()).map(|n| n as u32);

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
        Ok(json!({
            "content": [{
                "type": "text",
                "text": format!("{}\n\n{}", res.diff_shorthand, res.snapshot_shorthand)
            }]
        }))
    }

    fn tool_page_peek(&self, args: &Value) -> Result<Value, String> {
        let tab_id = req_str(args, "tab_id")?;
        let handle = args
            .get("id")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| "missing integer `id` handle".to_string())? as u32;
        let max_dim = args
            .get("max_dim_px")
            .and_then(|v| v.as_u64())
            .unwrap_or(192) as u32;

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

    fn tool_policy_configure(&self, args: &Value) -> Result<Value, String> {
        let tab_id = req_str(args, "tab_id")?;
        let policy: SafetyPolicy = serde_json::from_value(
            args.get("policy")
                .cloned()
                .ok_or_else(|| "missing `policy` object".to_string())?,
        )
        .map_err(|e| format!("invalid `policy`: {e}"))?;
        TabManager::configure_policy_concurrent(&self.tabs, tab_id, policy)
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "content": [{ "type": "text", "text": format!("updated safety policy for tab {tab_id}") }]
        }))
    }

    fn tool_policy_approve(&self, args: &Value) -> Result<Value, String> {
        let tab_id = req_str(args, "tab_id")?;
        let token = req_str(args, "token")?;
        let ok = TabManager::approve_policy_token_concurrent(&self.tabs, tab_id, token)
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "content": [{ "type": "text", "text": if ok { format!("approved token {token}") } else { format!("unknown token {token}") } }]
        }))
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

/// Runs the MCP server over newline-delimited stdin/stdout (standard MCP stdio transport).
pub async fn run_mcp_stdio(server: McpServer) -> std::io::Result<()> {
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut lines = BufReader::new(stdin).lines();

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        let srv = server.clone();
        let reply_opt = tokio::task::spawn_blocking(move || srv.handle_line(&trimmed))
            .await
            .unwrap_or(None);
        if let Some(reply) = reply_opt {
            stdout.write_all(reply.as_bytes()).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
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
    let op = json!({
        "type": "object",
        "required": ["op"],
        "description": "click, fill, select and check need `id` or `target`; key_press and scroll can have one.",
        "properties": {
            "op": { "type": "string", "enum": ["click", "click_at", "fill", "select", "check", "key_press", "scroll", "navigate"] },
            "id": { "type": "integer", "description": "Node #id from the latest snapshot or diff" },
            "target": {
                "type": "object",
                "description": "Names the control instead of `id`. Searches the whole page, also what is out of view, scrolls to it, and stops without acting unless exactly one control fits. Rows that a long list has not drawn yet are not searched or counted, so scroll or filter it first. Prefer this for a control in a table row.",
                "required": ["role", "label"],
                "additionalProperties": false,
                "properties": {
                    "role": { "type": "string", "enum": ["button", "link", "input", "select", "tab", "menu_item", "switch"], "description": "input is also a checkbox, radio button or text area. select is also a combobox or list box" },
                    "label": { "type": "string", "description": "The whole label. Case and spaces do not matter" },
                    "row": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Column header to whole cell text, e.g. {\"Invoice\": \"INV-10\"}. Case matters in the cell text. An empty cell is \"\". A column without a header is \"1\", \"2\", ... For a control outside of table rows: {}" },
                    "under": { "type": "string", "description": "Text of the last heading before the control, or of the next one if the control comes before the title of its own card, or \"\" if there is none" }
                }
            },
            "value": { "type": "string", "description": "fill: the text. select: the whole text of the option, or its value" },
            "checked": { "type": "boolean", "description": "check: the wanted state" },
            "key": { "type": "string", "description": "key_press: one character, or Enter, Tab, Escape, Backspace, Delete, Insert, Space, ArrowUp, ArrowDown, ArrowLeft, ArrowRight, Home, End, PageUp, PageDown, F1 to F12. No combinations" },
            "url": { "type": "string", "description": "navigate" },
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
            "name": "policy_configure",
            "description": "Configure opt-in domain allow/deny lists and human approval gates for payments, deletions, and logins.",
            "inputSchema": {
                "type": "object",
                "required": ["tab_id", "policy"],
                "properties": {
                    "tab_id": { "type": "string" },
                    "policy": { "type": "object" }
                }
            }
        },
        {
            "name": "policy_approve",
            "description": "Approve a pending risky-action token generated by a safety policy gate.",
            "inputSchema": {
                "type": "object",
                "required": ["tab_id", "token"],
                "properties": {
                    "tab_id": { "type": "string" },
                    "token": { "type": "string" }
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
