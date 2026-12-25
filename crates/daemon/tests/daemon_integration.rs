use daemon::{
    bind_unix_socket, build_router, serve_http, serve_unix_listener, serve_unix_socket,
    spawn_idle_throttler, DaemonState, McpServer, TabLifecycle, TabManager,
};
use futures_util::{SinkExt, StreamExt};
use semantic_ir::{
    wire::{decode_frame, WireMessage},
    AlertKind,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixStream};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

fn extract_mcp_tab_id(open_text: &str) -> String {
    let id = open_text
        .lines()
        .find_map(|l| l.strip_prefix("tab_id: "))
        .expect("missing tab_id line in MCP tab_open reply")
        .trim()
        .to_string();
    assert!(
        id.starts_with("t_") && id.len() == 14,
        "expected random tab id t_<12hex>, got {id}"
    );
    id
}

fn extract_http_tab_id(http_resp: &str) -> String {
    let body = http_resp.split("\r\n\r\n").nth(1).unwrap_or("");
    let v: Value = serde_json::from_str(body)
        .unwrap_or_else(|e| panic!("failed parsing HTTP JSON ({e}): {http_resp}"));
    v["tab_id"].as_str().unwrap().to_string()
}

fn extract_form_key(html: &str) -> String {
    let rest = html
        .split("name=\"key\" value=\"")
        .nth(1)
        .expect("missing hidden form key in takeover HTML");
    rest.split('"').next().unwrap().to_string()
}

fn extract_takeover_ws_cookie(http_resp: &str) -> String {
    for line in http_resp.split("\r\n\r\n").next().unwrap_or("").lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("set-cookie") {
                if let Some(pair) = v.trim().split(';').next() {
                    if pair.starts_with("swe_tk_ws=") {
                        return pair.to_string();
                    }
                }
            }
        }
    }
    panic!("missing swe_tk_ws Set-Cookie header in:\n{http_resp}");
}

async fn connect_takeover_ws(
    addr: std::net::SocketAddr,
    token: &str,
    cookie_pair: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let mut req = format!("ws://{addr}/takeover/{token}/ws")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("Cookie", cookie_pair.parse().unwrap());
    req.headers_mut()
        .insert("Origin", format!("http://{addr}").parse().unwrap());
    let (ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    ws
}

#[test]
fn mcp_full_agent_workflow_initialize_open_batch_peek_takeover() {
    let tmp = tempfile::tempdir().unwrap();
    let tabs = Arc::new(Mutex::new(TabManager::new(tmp.path(), 100)));
    let mcp = McpServer::new(tabs, "http://127.0.0.1:7331").with_all_tools(true);

    // 1. Initialize handshake
    let init_reply = mcp
        .handle_line(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}).to_string())
        .unwrap();
    let init_v: Value = serde_json::from_str(&init_reply).unwrap();
    assert_eq!(
        init_v["result"]["serverInfo"]["name"],
        "semantic-web-engine"
    );

    // Notification returns None
    assert!(mcp
        .handle_line(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string())
        .is_none());

    // 2. List tools
    let tools_reply = mcp
        .handle_line(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}).to_string())
        .unwrap();
    let tools_v: Value = serde_json::from_str(&tools_reply).unwrap();
    assert_eq!(tools_v["result"]["tools"].as_array().unwrap().len(), 14);

    // 3. Open checkout tab
    let open_reply = mcp
        .handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "tab_open",
                    "arguments": { "url": "fixture://shop-checkout", "profile": "agent-shop" }
                }
            })
            .to_string(),
        )
        .unwrap();
    let open_v: Value = serde_json::from_str(&open_reply).unwrap();
    let open_text = open_v["result"]["content"][0]["text"].as_str().unwrap();
    let tab_id = extract_mcp_tab_id(open_text);
    assert!(open_text.contains("Checkout — Acme Store"));
    assert!(open_text.contains("coffee-grinder.jpg"));

    // Parse handles from shorthand (supports both multi-line and compact `|` row segments)
    let find_handle = |needle: &str| -> u32 {
        for line in open_text.lines() {
            for seg in line.split('|') {
                let t = seg.trim();
                if t.starts_with('#') && t.contains(needle) {
                    let num = t[1..].split_whitespace().next().unwrap();
                    return num.parse::<u32>().unwrap();
                }
            }
        }
        panic!("handle for `{needle}` not found in:\n{open_text}");
    };
    let img_id = find_handle("coffee-grinder.jpg");
    let name_id = find_handle("Full name");
    let email_id = find_handle("Email");
    let ship_id = find_handle("Shipping");
    let submit_id = find_handle("Continue to Payment");

    // 4. Surgical peek on deferred product image!
    let peek_reply = mcp
        .handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "page_peek",
                    "arguments": { "tab_id": tab_id, "id": img_id, "max_dim_px": 128 }
                }
            })
            .to_string(),
        )
        .unwrap();
    let peek_v: Value = serde_json::from_str(&peek_reply).unwrap();
    assert_eq!(peek_v["result"]["content"][0]["type"], "image");
    assert_eq!(peek_v["result"]["content"][0]["mimeType"], "image/png");
    assert!(peek_v["result"]["content"][1]["text"]
        .as_str()
        .unwrap()
        .contains("fetched_lazy_asset=true"));

    // 5. Execute 4-step batch in one turn!
    let act_reply = mcp
        .handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "page_act",
                    "arguments": {
                        "tab_id": tab_id,
                        "batch": [
                            { "op": "fill", "id": name_id, "value": "Jane Doe" },
                            { "op": "fill", "id": email_id, "value": "jane@example.com" },
                            { "op": "select", "id": ship_id, "value": "Express ($12)" },
                            { "op": "click", "id": submit_id }
                        ]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
    let act_v: Value = serde_json::from_str(&act_reply).unwrap();
    let diff_text = act_v["result"]["content"][0]["text"].as_str().unwrap();
    assert!(diff_text.contains("[batch: 4/4 ok]"));
    assert!(diff_text.contains("Verify Address"));
    assert!(diff_text.contains("! occluded:"));

    // 6. Start and end Live Takeover + read MCP resource
    let tk_reply = mcp
        .handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": { "name": "takeover_start", "arguments": { "tab_id": tab_id } }
            })
            .to_string(),
        )
        .unwrap();
    assert!(tk_reply.contains("http://127.0.0.1:7331/takeover/tk_"));

    let res_read = mcp
        .handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "resources/read",
                "params": { "uri": format!("swe://tab/{tab_id}") }
            })
            .to_string(),
        )
        .unwrap();
    assert!(res_read.contains("Verify Address"));

    let end_reply = mcp
        .handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": { "name": "takeover_end", "arguments": { "tab_id": tab_id } }
            })
            .to_string(),
        )
        .unwrap();
    assert!(end_reply.contains("zero-paint LEAN mode restored"));
}

#[tokio::test]
async fn live_websocket_streams_both_text_shorthand_and_binary_swe1_ir() {
    let tmp = tempfile::tempdir().unwrap();
    let tabs = Arc::new(Mutex::new(TabManager::new(tmp.path(), 100)));
    let tab_id = {
        let mut mgr = tabs.lock().unwrap();
        mgr.open_tab(Some("fixture://github-pr"), None, None, None, false)
            .unwrap()
            .tab_id
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = DaemonState::new(Arc::clone(&tabs), format!("http://{addr}"));
    let app = build_router(state);

    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let ws_url = format!("ws://{addr}/ws/{tab_id}");
    let (mut ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();

    // 1. Initial server push is compact text shorthand
    let first = ws.next().await.unwrap().unwrap();
    let Message::Text(first_txt) = first else {
        panic!("expected initial text snapshot");
    };
    assert!(first_txt.contains("Implement exact 2D occlusion culling"));

    // 2. Request Layer 1 Canonical Binary IR (`SWE1` framed MessagePack!)
    ws.send(Message::Text(
        json!({ "type": "snapshot", "binary": true })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let bin_msg = ws.next().await.unwrap().unwrap();
    let Message::Binary(bytes) = bin_msg else {
        panic!("expected binary SWE1 frame");
    };
    let (decoded, consumed) = decode_frame(&bytes).unwrap();
    assert_eq!(consumed, bytes.len());
    match decoded {
        WireMessage::Snapshot(frame) => {
            assert_eq!(frame.url, "https://github.com/servo/semantic-web/pull/412");
            assert!(!frame.nodes.is_empty());
        }
        other => panic!("expected Snapshot, got {other:?}"),
    }

    server_task.abort();
}

#[tokio::test]
async fn unix_socket_ipc_streams_binary_swe1_frames() {
    let tmp = tempfile::tempdir().unwrap();
    let sock_path = tmp.path().join("swe-test.sock");
    let tabs = Arc::new(Mutex::new(TabManager::new(tmp.path(), 100)));
    let tab_id = {
        let mut mgr = tabs.lock().unwrap();
        mgr.open_tab(Some("fixture://flight-booking"), None, None, None, false)
            .unwrap()
            .tab_id
    };

    let sock_clone = sock_path.clone();
    let tabs_clone = Arc::clone(&tabs);
    let task = tokio::spawn(async move {
        let _ = serve_unix_socket(&sock_clone, tabs_clone).await;
    });

    // Wait briefly for socket bind
    for _ in 0..20 {
        if sock_path.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let mut stream = UnixStream::connect(&sock_path).await.unwrap();
    let snap_cmd = json!({"cmd": "snapshot", "tab_id": tab_id, "binary": true}).to_string() + "\n";
    stream.write_all(snap_cmd.as_bytes()).await.unwrap();

    // Read full length-prefixed SWE1 binary frame across OS socket chunks.
    let mut header = [0u8; semantic_ir::wire::HEADER_LEN];
    stream.read_exact(&mut header).await.unwrap();
    let payload_len = u32::from_be_bytes([header[6], header[7], header[8], header[9]]) as usize;
    let mut full_frame = Vec::with_capacity(header.len() + payload_len);
    full_frame.extend_from_slice(&header);
    let mut payload = vec![0u8; payload_len];
    stream.read_exact(&mut payload).await.unwrap();
    full_frame.extend_from_slice(&payload);

    let (msg, consumed) = decode_frame(&full_frame).unwrap();
    assert_eq!(consumed, full_frame.len());
    match msg {
        WireMessage::Snapshot(f) => {
            assert!(f.title.contains("SkyRoute"));
        }
        other => panic!("expected Snapshot, got {other:?}"),
    }

    // Also test Unix IPC binary `act` (`WireMessage::Diff`) and `peek` (`WireMessage::Peek`)!
    let act_cmd = json!({
        "cmd": "act",
        "tab_id": tab_id,
        "binary": true,
        "batch": [{"op": "select", "id": 8, "value": "Business"}]
    })
    .to_string()
        + "\n";
    stream.write_all(act_cmd.as_bytes()).await.unwrap();
    let mut hdr2 = [0u8; semantic_ir::wire::HEADER_LEN];
    stream.read_exact(&mut hdr2).await.unwrap();
    let len2 = u32::from_be_bytes([hdr2[6], hdr2[7], hdr2[8], hdr2[9]]) as usize;
    let mut f2 = Vec::with_capacity(hdr2.len() + len2);
    f2.extend_from_slice(&hdr2);
    let mut p2 = vec![0u8; len2];
    stream.read_exact(&mut p2).await.unwrap();
    f2.extend_from_slice(&p2);
    let (msg2, _) = decode_frame(&f2).unwrap();
    assert!(matches!(msg2, WireMessage::Diff(d) if !d.ops.is_empty()));

    task.abort();
}

#[test]
fn mcp_blocks_file_urls_fqdn_trailing_dots_and_cross_action_token_hijack() {
    let tmp = tempfile::tempdir().unwrap();
    let tabs = Arc::new(Mutex::new(TabManager::new(tmp.path(), 20)));
    let mcp = McpServer::new(Arc::clone(&tabs), "http://127.0.0.1:7331").with_all_tools(true);

    // 1. file:// local file read MUST be rejected!
    let file_reply: Value = serde_json::from_str(
        &mcp.handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "tab_open",
                    "arguments": { "url": "file:///etc/hosts" }
                }
            })
            .to_string(),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(file_reply["result"]["isError"], true);

    // 2. Open page with Login + Delete buttons, configure strict policy
    let html = r#"<!DOCTYPE html><html><body><main>
      <button id="login-btn">Sign In</button>
      <button id="del-btn">Delete Production Database</button>
    </main></body></html>"#;
    let open_reply: Value = serde_json::from_str(
        &mcp.handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "tab_open",
                    "arguments": { "url": "https://app.example/login", "html": html }
                }
            })
            .to_string(),
        )
        .unwrap(),
    )
    .unwrap();
    let tab_id = extract_mcp_tab_id(open_reply["result"]["content"][0]["text"].as_str().unwrap());
    let policy = json!({
        "blocked_domains": ["evil.example"],
        "require_approval_for_logins": true,
        "require_approval_for_deletions": true
    });
    let policy = serde_json::from_value(policy).unwrap();
    tabs.lock()
        .unwrap()
        .configure_policy(&tab_id, policy)
        .unwrap();

    // 3. FQDN trailing-dot bypass MUST be blocked by safety policy!
    let fqdn_reply: Value = serde_json::from_str(
        &mcp.handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "page_navigate",
                    "arguments": { "tab_id": tab_id, "url": "https://evil.example./steal" }
                }
            })
            .to_string(),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(fqdn_reply["result"]["isError"], true);
    assert!(fqdn_reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("blocked by safety policy"));

    // 4. Request approval for Login (#1), approve it, then attempt to hijack token on Delete (#2) -> MUST FAIL!
    let req_login: Value = serde_json::from_str(
        &mcp.handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "page_act",
                    "arguments": { "tab_id": tab_id, "action": { "op": "click", "id": 1 } }
                }
            })
            .to_string(),
        )
        .unwrap(),
    )
    .unwrap();
    let txt = req_login["result"]["content"][0]["text"].as_str().unwrap();
    let tok = txt.split("approval_token ").nth(1).unwrap();
    let tok = tok.split('.').next().unwrap();

    let approved = tabs.lock().unwrap().approve_policy_token(&tab_id, tok);
    assert!(approved.unwrap());

    let hijack_reply: Value = serde_json::from_str(
        &mcp.handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "page_act",
                    "arguments": {
                        "tab_id": tab_id,
                        "action": { "op": "click", "id": 2 },
                        "approval_token": tok
                    }
                }
            })
            .to_string(),
        )
        .unwrap(),
    )
    .unwrap();
    let hijack_txt = hijack_reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        hijack_txt.contains("0/1 halted") && hijack_txt.contains("Deletion"),
        "login token MUST NOT authorize deletion:\n{hijack_txt}"
    );
}

#[tokio::test]
async fn live_http_takeover_handback_and_concurrent_multi_tab_ws_clients() {
    let tmp = tempfile::tempdir().unwrap();
    let tabs = Arc::new(Mutex::new(TabManager::new(tmp.path(), 100)));
    let (t1, t2, t3) = {
        let mut mgr = tabs.lock().unwrap();
        let a = mgr
            .open_tab(Some("fixture://shop-checkout"), None, None, None, false)
            .unwrap()
            .tab_id;
        let b = mgr
            .open_tab(Some("fixture://github-pr"), None, None, None, false)
            .unwrap()
            .tab_id;
        let c = mgr
            .open_tab(Some("fixture://saas-dashboard"), None, None, None, false)
            .unwrap()
            .tab_id;
        (a, b, c)
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = DaemonState::new(Arc::clone(&tabs), format!("http://{addr}"));
    let app = build_router(state);
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // 1. Live HTTP Takeover GET + POST /takeover/{token}/handback over raw TCP!
    let token = {
        let mut mgr = tabs.lock().unwrap();
        mgr.start_takeover(&t1, &format!("http://{addr}"))
            .unwrap()
            .token
    };
    let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let get_req =
        format!("GET /takeover/{token} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    tcp.write_all(get_req.as_bytes()).await.unwrap();
    let mut get_resp = String::new();
    tcp.read_to_string(&mut get_resp).await.unwrap();
    assert!(
        get_resp.contains("200 OK"),
        "takeover GET failed: {get_resp}"
    );
    assert!(get_resp.contains("Hand Back to Agent"));
    let form_key = extract_form_key(&get_resp);

    // Forged handback without hidden CSRF form key MUST fail (403 Forbidden)!
    let forged = http(addr, "POST", &format!("/takeover/{token}/handback"), "").await;
    assert!(
        forged.contains("403 Forbidden"),
        "forged handback without key must return 403: {forged}"
    );

    let post_resp = http(
        addr,
        "POST",
        &format!("/takeover/{token}/handback"),
        &format!("key={form_key}"),
    )
    .await;
    assert!(
        post_resp.contains("200 OK"),
        "handback POST failed: {post_resp}"
    );
    assert!(post_resp.contains("Zero-paint lean mode restored"));

    // Verify tab t1 is back to Lean mode and token is invalidated!
    {
        let mgr = tabs.lock().unwrap();
        let tab1 = mgr
            .list_tabs()
            .into_iter()
            .find(|t| t.tab_id == t1)
            .unwrap();
        assert_eq!(tab1.loading_mode, semantic_ir::LoadingMode::Lean);
        assert!(!tab1.takeover_active);
    }

    // 2. Concurrent WebSocket clients hitting t1, t2, t3 simultaneously!
    let mut handles = Vec::new();
    for tab_id in [t1, t2, t3] {
        let url = format!("ws://{addr}/ws/{tab_id}");
        handles.push(tokio::spawn(async move {
            let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
            let first = ws.next().await.unwrap().unwrap();
            assert!(matches!(first, Message::Text(_)));
            ws.send(Message::Text(
                json!({ "type": "snapshot", "binary": true })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            let second = ws.next().await.unwrap().unwrap();
            let Message::Binary(bytes) = second else {
                panic!("expected binary frame for {tab_id}");
            };
            let (decoded, _) = decode_frame(&bytes).unwrap();
            assert!(matches!(decoded, WireMessage::Snapshot(_)));
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    server_task.abort();
}

async fn raw_http_request(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    auth_header: Option<&str>,
    body: Option<&str>,
) -> String {
    let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let payload = body.unwrap_or("");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(auth) = auth_header {
        req.push_str(&format!("Authorization: {auth}\r\n"));
    }
    if body.is_some() {
        req.push_str("Content-Type: application/json\r\n");
    }
    req.push_str(&format!(
        "Content-Length: {}\r\n\r\n{payload}",
        payload.len()
    ));
    tcp.write_all(req.as_bytes()).await.unwrap();
    let mut resp = String::new();
    tcp.read_to_string(&mut resp).await.unwrap();
    resp
}

#[tokio::test]
async fn live_websocket_broadcasts_text_and_binary_diff_and_alert_events_on_cross_client_mutations()
{
    let tmp = tempfile::tempdir().unwrap();
    let tabs = Arc::new(Mutex::new(TabManager::new(tmp.path(), 100)));
    let (tab_id, name_id, email_id, ship_id, submit_id) = {
        let mut mgr = tabs.lock().unwrap();
        let snap = mgr
            .open_tab(Some("fixture://shop-checkout"), None, None, None, true)
            .unwrap();
        let n = snap
            .frame
            .nodes
            .iter()
            .find(|n| n.label == "Full name")
            .unwrap()
            .handle
            .unwrap();
        let e = snap
            .frame
            .nodes
            .iter()
            .find(|n| n.label == "Email")
            .unwrap()
            .handle
            .unwrap();
        let s = snap
            .frame
            .nodes
            .iter()
            .find(|n| n.role == semantic_ir::SemanticRole::Select)
            .unwrap()
            .handle
            .unwrap();
        let b = snap
            .frame
            .nodes
            .iter()
            .find(|n| n.label == "Continue to Payment")
            .unwrap()
            .handle
            .unwrap();
        (snap.tab_id, n, e, s, b)
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = DaemonState::new(Arc::clone(&tabs), format!("http://{addr}"));
    let app = build_router(state);
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // WS A: subscribed in text mode (inherits tab's alerts_subscribed=true)
    let (mut ws_text, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/{tab_id}"))
        .await
        .unwrap();
    let _init_a = ws_text.next().await.unwrap().unwrap();

    // WS B: subscribed in binary SWE1 mode
    let (mut ws_bin, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/{tab_id}?binary=true"))
            .await
            .unwrap();
    let init_b = ws_bin.next().await.unwrap().unwrap();
    assert!(matches!(init_b, Message::Binary(_)));

    // Trigger checkout form submission via HTTP POST /tabs/{tab_id}/act -> opens Verify Address modal!
    let act_body = json!({
        "batch": [
            { "op": "fill", "id": name_id, "value": "Jane Doe" },
            { "op": "fill", "id": email_id, "value": "jane@example.com" },
            { "op": "select", "id": ship_id, "value": "Express ($12)" },
            { "op": "click", "id": submit_id }
        ]
    })
    .to_string();
    let http_resp = raw_http_request(
        addr,
        "POST",
        &format!("/tabs/{tab_id}/act"),
        None,
        Some(&act_body),
    )
    .await;
    assert!(http_resp.contains("200 OK"), "HTTP act failed: {http_resp}");

    // WS A (text subscriber) MUST receive live pushed `diff` AND `alert` JSON frames!
    let mut got_text_diff = false;
    let mut got_text_alert = false;
    for _ in 0..2 {
        let msg = tokio::time::timeout(Duration::from_secs(2), ws_text.next())
            .await
            .expect("timed out waiting for text WS push")
            .unwrap()
            .unwrap();
        let Message::Text(txt) = msg else {
            panic!("expected text push frame, got {msg:?}");
        };
        let v: Value = serde_json::from_str(&txt).unwrap();
        match v["type"].as_str() {
            Some("diff") => {
                assert!(v["diff_shorthand"]
                    .as_str()
                    .unwrap()
                    .contains("Verify Address"));
                got_text_diff = true;
            }
            Some("alert") => {
                assert_eq!(v["alert"]["kind"], "modal_opened");
                assert!(v["shorthand"].as_str().unwrap().contains("Verify Address"));
                got_text_alert = true;
            }
            other => panic!("unexpected WS text event: {other:?} ({txt})"),
        }
    }
    assert!(got_text_diff && got_text_alert);

    // WS B (binary subscriber) MUST receive live pushed `SWE1` `Diff` AND `Alert` frames!
    let mut got_bin_diff = false;
    let mut got_bin_alert = false;
    for _ in 0..2 {
        let msg = tokio::time::timeout(Duration::from_secs(2), ws_bin.next())
            .await
            .expect("timed out waiting for binary WS push")
            .unwrap()
            .unwrap();
        let Message::Binary(bytes) = msg else {
            panic!("expected binary push frame, got {msg:?}");
        };
        let (decoded, consumed) = decode_frame(&bytes).unwrap();
        assert_eq!(consumed, bytes.len());
        match decoded {
            WireMessage::Diff(d) => {
                assert!(!d.ops.is_empty());
                got_bin_diff = true;
            }
            WireMessage::Alert(a) => {
                assert_eq!(a.kind, AlertKind::ModalOpened);
                assert!(a.message.contains("Verify Address"));
                got_bin_alert = true;
            }
            other => panic!("unexpected binary push: {other:?}"),
        }
    }
    assert!(got_bin_diff && got_bin_alert);

    // Trigger navigation from an MCP server client sharing the same TabManager ->
    // subscribed WS clients MUST receive `UnexpectedNavigation` alert!
    let mcp = McpServer::new(Arc::clone(&tabs), format!("http://{addr}")).with_all_tools(true);
    let _nav_reply = mcp
        .handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "tools/call",
                "params": {
                    "name": "page_navigate",
                    "arguments": { "tab_id": tab_id, "url": "fixture://github-pr" }
                }
            })
            .to_string(),
        )
        .unwrap();

    let mut saw_nav_alert = false;
    for _ in 0..2 {
        let msg = tokio::time::timeout(Duration::from_secs(2), ws_bin.next())
            .await
            .expect("timed out waiting for MCP navigation push")
            .unwrap()
            .unwrap();
        if let Message::Binary(bytes) = msg {
            let (decoded, _) = decode_frame(&bytes).unwrap();
            if let WireMessage::Alert(a) = decoded {
                if a.kind == AlertKind::UnexpectedNavigation {
                    saw_nav_alert = true;
                }
            }
        }
    }
    assert!(
        saw_nav_alert,
        "expected binary UnexpectedNavigation alert from MCP navigate"
    );

    // Also verify `ws_text` received both pushed frames (diff + alert) from the MCP navigation!
    let mut saw_text_nav_alert = false;
    for _ in 0..2 {
        let msg = tokio::time::timeout(Duration::from_secs(2), ws_text.next())
            .await
            .expect("timed out waiting for text MCP navigation push")
            .unwrap()
            .unwrap();
        if let Message::Text(txt) = msg {
            if txt.contains("unexpected_navigation") {
                saw_text_nav_alert = true;
            }
        }
    }
    assert!(
        saw_text_nav_alert,
        "expected text UnexpectedNavigation alert from MCP navigate"
    );

    // Verify WS-to-WS broadcast (no self-echo) + dynamic unsubscribe/subscribe!
    // WS C starts unsubscribed via `?subscribe=false`, then subscribes dynamically.
    let (mut ws_dyn, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/{tab_id}?subscribe=false"))
            .await
            .unwrap();
    let _init_c = ws_dyn.next().await.unwrap().unwrap();
    ws_dyn
        .send(Message::Text(
            json!({ "type": "subscribe", "enabled": true, "binary": false })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let sub_ack = ws_dyn.next().await.unwrap().unwrap();
    assert!(
        matches!(&sub_ack, Message::Text(t) if t.contains("\"subscribed\"") && t.contains("\"enabled\":true")),
        "expected subscribe ack, got {sub_ack:?}"
    );

    // WS Text sends a Navigate itself -> WS Text MUST get ONLY its direct snapshot (no duplicate
    // self-echo diff), while WS Dyn gets the broadcast diff + alert!
    ws_text
        .send(Message::Text(
            json!({ "type": "navigate", "url": "fixture://saas-dashboard", "binary": false })
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let self_reply = tokio::time::timeout(Duration::from_secs(2), ws_text.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(&self_reply, Message::Text(t) if t.contains("\"type\":\"snapshot\"") && t.contains("MetricFlow")),
        "expected direct snapshot reply on sender WS, got {self_reply:?}"
    );
    // Confirm NO self-echo arrives on `ws_text`.
    let no_echo = tokio::time::timeout(Duration::from_millis(80), ws_text.next()).await;
    assert!(
        no_echo.is_err(),
        "sender WS must not receive its own broadcast echo"
    );

    // Meanwhile `ws_dyn` MUST receive the pushed diff + navigation alert!
    let pushed = tokio::time::timeout(Duration::from_secs(2), ws_dyn.next())
        .await
        .expect("dynamic subscriber missed WS-originated mutation")
        .unwrap()
        .unwrap();
    assert!(
        matches!(&pushed, Message::Text(t) if t.contains("\"type\":\"diff\"") || t.contains("\"type\":\"alert\""))
    );
    let _pushed2 = tokio::time::timeout(Duration::from_secs(2), ws_dyn.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    // Unsubscribe WS Dyn and verify further mutations are NOT pushed to it.
    ws_dyn
        .send(Message::Text(
            json!({ "type": "unsubscribe" }).to_string().into(),
        ))
        .await
        .unwrap();
    let unsub_ack = ws_dyn.next().await.unwrap().unwrap();
    assert!(matches!(&unsub_ack, Message::Text(t) if t.contains("\"enabled\":false")));

    let _ = raw_http_request(
        addr,
        "POST",
        &format!("/tabs/{tab_id}/navigate"),
        None,
        Some(&json!({ "url": "fixture://flight-booking" }).to_string()),
    )
    .await;
    let should_timeout = tokio::time::timeout(Duration::from_millis(80), ws_dyn.next()).await;
    assert!(
        should_timeout.is_err(),
        "unsubscribed WS client must not receive pushed events"
    );

    server_task.abort();
}

#[tokio::test]
async fn binary_act_over_ws_and_unix_socket_never_hangs_on_empty_batch() {
    let tmp = tempfile::tempdir().unwrap();
    let sock_path = tmp.path().join("swe-empty-act.sock");
    let tabs = Arc::new(Mutex::new(TabManager::new(tmp.path(), 20)));
    let tab_id = {
        let mut mgr = tabs.lock().unwrap();
        mgr.open_tab(Some("fixture://shop-checkout"), None, None, None, false)
            .unwrap()
            .tab_id
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(DaemonState::new(
        Arc::clone(&tabs),
        format!("http://{addr}"),
    ));
    let http_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let sock_clone = sock_path.clone();
    let tabs_unix = Arc::clone(&tabs);
    let unix_task = tokio::spawn(async move {
        let _ = serve_unix_socket(&sock_clone, tabs_unix).await;
    });
    for _ in 0..20 {
        if sock_path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 1. WebSocket binary `act` with empty batch MUST emit a valid SWE1 frame (no hang!)
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/{tab_id}"))
        .await
        .unwrap();
    let _init = ws.next().await.unwrap().unwrap();
    ws.send(Message::Text(
        json!({ "type": "act", "batch": [], "binary": true })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    let ws_reply = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .expect("WS binary act with empty batch hung")
        .unwrap()
        .unwrap();
    let Message::Binary(ws_bytes) = ws_reply else {
        panic!("expected binary SWE1 reply, got {ws_reply:?}");
    };
    let (decoded_ws, consumed_ws) = decode_frame(&ws_bytes).unwrap();
    assert_eq!(consumed_ws, ws_bytes.len());
    assert!(matches!(
        decoded_ws,
        WireMessage::Diff(_) | WireMessage::Snapshot(_)
    ));

    // 2. Unix socket binary `act` with empty batch MUST emit a valid SWE1 frame (no hang!)
    let mut stream = UnixStream::connect(&sock_path).await.unwrap();
    let empty_cmd =
        json!({"cmd": "act", "tab_id": tab_id, "binary": true, "batch": []}).to_string() + "\n";
    stream.write_all(empty_cmd.as_bytes()).await.unwrap();
    let mut hdr = [0u8; semantic_ir::wire::HEADER_LEN];
    tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut hdr))
        .await
        .expect("Unix binary act with empty batch hung")
        .unwrap();
    let len = u32::from_be_bytes([hdr[6], hdr[7], hdr[8], hdr[9]]) as usize;
    let mut frame_bytes = Vec::with_capacity(hdr.len() + len);
    frame_bytes.extend_from_slice(&hdr);
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).await.unwrap();
    frame_bytes.extend_from_slice(&payload);
    let (decoded_unix, _) = decode_frame(&frame_bytes).unwrap();
    assert!(matches!(
        decoded_unix,
        WireMessage::Diff(_) | WireMessage::Snapshot(_)
    ));

    http_task.abort();
    unix_task.abort();
}

#[tokio::test]
async fn bearer_auth_enforces_401_on_http_and_ws_while_allowing_health_and_takeover() {
    let tmp = tempfile::tempdir().unwrap();
    let tabs = Arc::new(Mutex::new(TabManager::new(tmp.path(), 20)));
    let tab_id = {
        let mut mgr = tabs.lock().unwrap();
        mgr.open_tab(Some("fixture://shop-checkout"), None, None, None, false)
            .unwrap()
            .tab_id
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let secret = "prod-bearer-secret-999";
    let state = DaemonState::new(Arc::clone(&tabs), format!("http://{addr}"))
        .with_auth_token(Some(secret.into()));
    let app = build_router(state);
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // 1. /health stays open without auth
    let health = raw_http_request(addr, "GET", "/health", None, None).await;
    assert!(health.contains("200 OK"), "health failed: {health}");

    // 2. /tabs rejects missing or wrong token with 401
    let no_auth = raw_http_request(addr, "GET", "/tabs", None, None).await;
    assert!(
        no_auth.contains("401 Unauthorized"),
        "expected 401: {no_auth}"
    );
    let bad_auth = raw_http_request(addr, "GET", "/tabs", Some("Bearer wrong-secret"), None).await;
    assert!(
        bad_auth.contains("401 Unauthorized"),
        "expected 401: {bad_auth}"
    );

    // 3. /tabs succeeds with valid bearer token
    let ok_auth = raw_http_request(
        addr,
        "GET",
        "/tabs",
        Some(&format!("Bearer {secret}")),
        None,
    )
    .await;
    assert!(ok_auth.contains("200 OK"), "expected 200: {ok_auth}");
    assert!(ok_auth.contains("shop.example/cart"));

    // 4. WebSocket without token or wrong token is rejected with 401
    let ws_no_auth = tokio_tungstenite::connect_async(format!("ws://{addr}/ws/{tab_id}")).await;
    assert!(ws_no_auth.is_err(), "WS without auth MUST fail");
    let ws_bad_q =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/{tab_id}?token=wrong")).await;
    assert!(ws_bad_q.is_err(), "WS with wrong token MUST fail");

    // 5. WebSocket with valid Authorization: Bearer header succeeds
    let mut ws_req = format!("ws://{addr}/ws/{tab_id}")
        .into_client_request()
        .unwrap();
    ws_req
        .headers_mut()
        .insert("Authorization", format!("Bearer {secret}").parse().unwrap());
    let (mut ws_hdr, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
    assert!(matches!(
        ws_hdr.next().await.unwrap().unwrap(),
        Message::Text(_)
    ));

    // 6. WebSocket `?token=` query auth is strictly rejected (tokens must never live in URLs)
    let ws_q_res =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/{tab_id}?token={secret}")).await;
    assert!(
        ws_q_res.is_err(),
        "WS ?token= query auth MUST be rejected to avoid URL/log leakage"
    );

    // 7. Takeover start requires bearer auth, while UUID-protected /takeover/{token}* remains accessible without bearer auth!
    let tk_unauth = raw_http_request(
        addr,
        "POST",
        &format!("/tabs/{tab_id}/takeover"),
        None,
        Some("{}"),
    )
    .await;
    assert!(tk_unauth.contains("401 Unauthorized"));
    let tk_resp = raw_http_request(
        addr,
        "POST",
        &format!("/tabs/{tab_id}/takeover"),
        Some(&format!("Bearer {secret}")),
        Some("{}"),
    )
    .await;
    assert!(tk_resp.contains("200 OK"));
    let body_json: Value = serde_json::from_str(tk_resp.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    let tk = body_json["token"].as_str().unwrap();

    let tk_get = raw_http_request(addr, "GET", &format!("/takeover/{tk}"), None, None).await;
    assert!(
        tk_get.contains("200 OK"),
        "takeover GET should not need bearer auth: {tk_get}"
    );
    let form_key = extract_form_key(&tk_get);
    let tk_post = http(
        addr,
        "POST",
        &format!("/takeover/{tk}/handback"),
        &format!("key={form_key}"),
    )
    .await;
    assert!(
        tk_post.contains("200 OK"),
        "takeover handback should not need bearer auth: {tk_post}"
    );

    server_task.abort();
}

#[tokio::test]
async fn background_idle_throttler_task_throttles_unsubscribed_tabs_only() {
    let tmp = tempfile::tempdir().unwrap();
    let tabs = Arc::new(Mutex::new(TabManager::new(tmp.path(), 10)));
    let (t1, t2) = {
        let mut mgr = tabs.lock().unwrap();
        let a = mgr
            .open_tab(Some("about:blank"), None, None, None, false)
            .unwrap()
            .tab_id;
        let b = mgr
            .open_tab(Some("about:blank"), None, None, None, true)
            .unwrap()
            .tab_id;
        (a, b)
    };

    let handle = spawn_idle_throttler(
        Arc::clone(&tabs),
        Duration::from_millis(30),
        Duration::from_millis(15),
    );
    tokio::time::sleep(Duration::from_millis(120)).await;
    handle.abort();

    let list = tabs.lock().unwrap().list_tabs();
    assert_eq!(list[0].tab_id, t1);
    assert_eq!(list[0].lifecycle, TabLifecycle::BackgroundThrottled);
    assert_eq!(list[1].tab_id, t2);
    assert_eq!(list[1].lifecycle, TabLifecycle::Active);
}

#[test]
fn mcp_validates_loading_mode_handles_empty_batch_and_hibernates_tabs() {
    let tmp = tempfile::tempdir().unwrap();
    let tabs = Arc::new(Mutex::new(TabManager::new(tmp.path(), 10)));
    let mcp = McpServer::new(tabs, "http://127.0.0.1:7331").with_all_tools(true);

    // 1. Invalid loading_mode MUST return an explicit MCP error (never silently ignored).
    let bad_mode: Value = serde_json::from_str(
        &mcp.handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "tab_open",
                    "arguments": { "url": "fixture://shop-checkout", "loading_mode": "turbo" }
                }
            })
            .to_string(),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(bad_mode["result"]["isError"], true);
    assert!(bad_mode["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("invalid `loading_mode`"));

    // 2. Open valid tab and send empty `batch: []` -> clean 0/0 ok response!
    let open_reply: Value = serde_json::from_str(
        &mcp.handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "tab_open",
                    "arguments": { "url": "fixture://shop-checkout" }
                }
            })
            .to_string(),
        )
        .unwrap(),
    )
    .unwrap();
    let tab_id = extract_mcp_tab_id(open_reply["result"]["content"][0]["text"].as_str().unwrap());

    let empty_act: Value = serde_json::from_str(
        &mcp.handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "page_act",
                    "arguments": { "tab_id": tab_id, "batch": [] }
                }
            })
            .to_string(),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(empty_act["result"]["isError"].is_null());
    assert!(empty_act["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("[batch: 0/0 ok]"));

    // 3. Hibernate tab via MCP `tab_hibernate` and lazily wake on `page_snapshot`.
    let hib: Value = serde_json::from_str(
        &mcp.handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "tab_hibernate",
                    "arguments": { "tab_id": tab_id }
                }
            })
            .to_string(),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(hib["result"]["isError"].is_null());
    assert!(hib["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("\"hibernated\""));

    let woke: Value = serde_json::from_str(
        &mcp.handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "page_snapshot",
                    "arguments": { "tab_id": tab_id }
                }
            })
            .to_string(),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(woke["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Checkout — Acme Store"));

    // 4. `page_snapshot` with `include_binary_base64: true` MUST NOT double-extract or mismatch versions!
    let snap_bin: Value = serde_json::from_str(
        &mcp.handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "page_snapshot",
                    "arguments": { "tab_id": tab_id, "include_binary_base64": true }
                }
            })
            .to_string(),
        )
        .unwrap(),
    )
    .unwrap();
    let txt_part = snap_bin["result"]["content"][0]["text"].as_str().unwrap();
    let b64_line = snap_bin["result"]["content"][1]["text"].as_str().unwrap();
    let b64_str = b64_line.strip_prefix("binary_ir_base64: ").unwrap();
    let raw_bin =
        base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64_str).unwrap();
    let (wire_msg, _) = decode_frame(&raw_bin).unwrap();
    let WireMessage::Snapshot(bin_frame) = wire_msg else {
        panic!("expected Snapshot binary frame");
    };
    assert!(
        txt_part.contains(&format!("[v{}]", bin_frame.version)),
        "text shorthand version must match binary IR version v{}:\n{txt_part}",
        bin_frame.version
    );

    // 5. `page_act` with `batch: null` and a valid `action` MUST succeed cleanly!
    let name_id = bin_frame
        .nodes
        .iter()
        .find(|n| n.label == "Full name")
        .unwrap()
        .handle
        .unwrap();
    let null_batch_act: Value = serde_json::from_str(
        &mcp.handle_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "page_act",
                    "arguments": {
                        "tab_id": tab_id,
                        "batch": null,
                        "action": { "op": "fill", "id": name_id, "value": "Null Batch OK" }
                    }
                }
            })
            .to_string(),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(null_batch_act["result"]["isError"].is_null());
    assert!(null_batch_act["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Null Batch OK"));
}

#[tokio::test]
async fn binary_ws_lag_emits_snapshot_resync_and_hibernated_navigation_broadcasts() {
    let tmp = tempfile::tempdir().unwrap();
    let tabs = Arc::new(Mutex::new(TabManager::new(tmp.path(), 20)));
    let tab_id = {
        let mut mgr = tabs.lock().unwrap();
        mgr.open_tab(Some("fixture://shop-checkout"), None, None, None, true)
            .unwrap()
            .tab_id
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(DaemonState::new(
        Arc::clone(&tabs),
        format!("http://{addr}"),
    ));
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // Connect a binary subscribed WebSocket client and consume the initial snapshot.
    let (mut ws_bin, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/ws/{tab_id}?binary=true&subscribe=true"
    ))
    .await
    .unwrap();
    let init = ws_bin.next().await.unwrap().unwrap();
    assert!(matches!(init, Message::Binary(_)));

    // Burst > 256 events rapidly to force `RecvError::Lagged` on `ws_bin`!
    {
        let mut mgr = tabs.lock().unwrap();
        for i in 0..280 {
            mgr.push_alert(
                &tab_id,
                semantic_ir::SemanticAlert {
                    kind: AlertKind::ErrorBanner,
                    message: format!("burst-{i}"),
                    related_handle: None,
                },
            )
            .unwrap();
        }
    }

    // Binary subscriber MUST receive an authoritative `WireMessage::Snapshot` resync frame
    // instead of silently dropping events!
    let mut saw_resync_snapshot = false;
    for _ in 0..10 {
        let msg = tokio::time::timeout(Duration::from_secs(2), ws_bin.next())
            .await
            .expect("timed out waiting for binary lag resync")
            .unwrap()
            .unwrap();
        if let Message::Binary(bytes) = msg {
            let (decoded, _) = decode_frame(&bytes).unwrap();
            if matches!(decoded, WireMessage::Snapshot(_)) {
                saw_resync_snapshot = true;
                break;
            }
        }
    }
    assert!(
        saw_resync_snapshot,
        "lagged binary WS subscriber must receive a lossless Snapshot resync frame"
    );

    // Drain remaining buffered burst alerts cleanly until the final `burst-279` sentinel arrives
    // (avoids timing races on slower CI runners where TCP flushing pauses >40ms).
    let drain_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < drain_deadline {
        let Ok(Some(Ok(msg))) =
            tokio::time::timeout(Duration::from_millis(150), ws_bin.next()).await
        else {
            break;
        };
        if let Message::Binary(bytes) = msg {
            if let Ok((WireMessage::Alert(a), _)) = decode_frame(&bytes) {
                if a.message == "burst-279" {
                    break;
                }
            }
        }
    }

    // Hibernate `tab_id`, then navigate via HTTP -> subscribed WS MUST STILL receive Diff + UnexpectedNavigation Alert!
    let hib_resp = raw_http_request(
        addr,
        "POST",
        &format!("/tabs/{tab_id}/hibernate"),
        None,
        Some("{}"),
    )
    .await;
    assert!(hib_resp.contains("200 OK"), "hibernate failed: {hib_resp}");
    let nav_resp = raw_http_request(
        addr,
        "POST",
        &format!("/tabs/{tab_id}/navigate"),
        None,
        Some(&json!({ "url": "fixture://github-pr" }).to_string()),
    )
    .await;
    assert!(nav_resp.contains("200 OK"), "navigate failed: {nav_resp}");

    let mut saw_nav_diff = false;
    let mut saw_nav_alert = false;
    let nav_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(saw_nav_diff && saw_nav_alert) && tokio::time::Instant::now() < nav_deadline {
        let msg = tokio::time::timeout(Duration::from_secs(2), ws_bin.next())
            .await
            .expect("timed out waiting for hibernated-tab navigation broadcast")
            .unwrap()
            .unwrap();
        let Message::Binary(bytes) = msg else {
            panic!("expected binary frame, got {msg:?}");
        };
        let (decoded, _) = decode_frame(&bytes).unwrap();
        match decoded {
            WireMessage::Diff(_) => saw_nav_diff = true,
            WireMessage::Alert(a) if a.kind == AlertKind::UnexpectedNavigation => {
                saw_nav_alert = true;
            }
            WireMessage::Alert(a) if a.message.starts_with("burst-") => continue,
            other => panic!("unexpected binary frame: {other:?}"),
        }
    }
    assert!(saw_nav_diff && saw_nav_alert);

    server_task.abort();
}

#[tokio::test]
async fn auth_edge_cases_non_utf8_malformed_query_hibernate_401_and_rehydrate_429() {
    let tmp = tempfile::tempdir().unwrap();
    let tabs = Arc::new(Mutex::new(TabManager::new(tmp.path(), 1)));
    let tab_id = {
        let mut mgr = tabs.lock().unwrap();
        mgr.open_tab(Some("fixture://shop-checkout"), None, None, None, false)
            .unwrap()
            .tab_id
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // Whitespace-padded token must be trimmed cleanly!
    let state = DaemonState::new(Arc::clone(&tabs), format!("http://{addr}"))
        .with_auth_token(Some("  edge-secret-77 \n".into()));
    let app = build_router(state);
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // 1. Non-UTF-8 Authorization header bytes -> 401 cleanly (no panic)
    let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut raw_req =
        format!("GET /tabs HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer ").into_bytes();
    raw_req.extend_from_slice(&[0xff, 0xfe, 0xfd]);
    raw_req.extend_from_slice(b"\r\nConnection: close\r\n\r\n");
    tcp.write_all(&raw_req).await.unwrap();
    let mut raw_resp = String::new();
    tcp.read_to_string(&mut raw_resp).await.unwrap();
    assert!(raw_resp.contains("401 Unauthorized"), "got: {raw_resp}");

    // 2. Malformed percent-encoding in WS query token -> rejected cleanly
    let bad_pct =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws/{tab_id}?token=%ZZ")).await;
    assert!(
        bad_pct.is_err(),
        "malformed percent-encoded token must fail"
    );

    // 3. POST /tabs/{tab_id}/hibernate requires bearer auth -> 401 without token, 200 with trimmed token!
    let hib_unauth = raw_http_request(
        addr,
        "POST",
        &format!("/tabs/{tab_id}/hibernate"),
        None,
        Some("{}"),
    )
    .await;
    assert!(hib_unauth.contains("401 Unauthorized"), "got: {hib_unauth}");

    let auth = "Bearer edge-secret-77";
    let hib_ok = raw_http_request(
        addr,
        "POST",
        &format!("/tabs/{tab_id}/hibernate"),
        Some(auth),
        Some("{}"),
    )
    .await;
    assert!(hib_ok.contains("200 OK"), "got: {hib_ok}");

    // 4. Open t2 to fill max_tabs=1 -> rehydrating hibernated t1 MUST return HTTP 429!
    let open_t2 = raw_http_request(
        addr,
        "POST",
        "/tabs",
        Some(auth),
        Some(&json!({ "url": "fixture://github-pr" }).to_string()),
    )
    .await;
    assert!(open_t2.contains("201 Created"), "got: {open_t2}");

    let rehydrate_429 = raw_http_request(
        addr,
        "GET",
        &format!("/tabs/{tab_id}/snapshot"),
        Some(auth),
        None,
    )
    .await;
    assert!(
        rehydrate_429.contains("429 Too Many Requests"),
        "expected 429 on rehydration at max_tabs, got: {rehydrate_429}"
    );

    server_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_daemon_router_and_interactive_takeover_websocket_e2e() {
    use axum::{response::Html, routing::get, Router};
    use backend_chromium::{BackendMode, Config as ChromiumConfig};

    // Target interactive web app on a local HTTP port
    let app_html = r##"<!DOCTYPE html>
<html><body style="margin:0;padding:30px;background:#fff;">
  <button id="go-btn" style="position:fixed;left:30px;top:30px;width:240px;height:80px;font-size:18px;">Complete 2FA Login</button>
  <p id="login-state" style="margin-top:140px;">State: awaiting human</p>
  <script>
    document.getElementById('go-btn').addEventListener('click', () => {
      document.getElementById('login-state').textContent = 'State: human verified via WS!';
    });
  </script>
</body></html>"##;
    let site_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let site_addr = site_listener.local_addr().unwrap();
    let site_app = Router::new().route("/", get(move || async move { Html(app_html) }));
    let site_task = tokio::spawn(async move {
        let _ = axum::serve(site_listener, site_app).await;
    });

    // Start daemon with dual-backend Auto router!
    let tmp = tempfile::tempdir().unwrap();
    let tabs = Arc::new(Mutex::new(TabManager::with_router(
        tmp.path(),
        20,
        BackendMode::Auto,
        ChromiumConfig::default(),
    )));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = DaemonState::new(Arc::clone(&tabs), format!("http://{addr}"));
    let app = build_router(state);
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // 1. Open fixture:// -> routed to zero-overhead HarnessBackend!
    let open_fix = raw_http_request(
        addr,
        "POST",
        "/tabs",
        None,
        Some(&json!({ "url": "fixture://shop-checkout" }).to_string()),
    )
    .await;
    assert!(open_fix.contains("201 Created"), "got: {open_fix}");

    // 2. Open live http:// -> routed to ChromiumBackend!
    let open_live = raw_http_request(
        addr,
        "POST",
        "/tabs",
        None,
        Some(&json!({ "url": format!("http://{site_addr}/") }).to_string()),
    )
    .await;
    assert!(open_live.contains("201 Created"), "got: {open_live}");
    assert!(open_live.contains("Complete 2FA Login"), "got: {open_live}");
    let t2_id = extract_http_tab_id(&open_live);

    {
        let mgr = tabs.lock().unwrap();
        let list = mgr.list_tabs();
        assert_eq!(list[0].backend, "harness-html5ever-taffy");
        assert_eq!(list[1].backend, "chromium-cdp-zero-js");
    }

    // 3. Start Live Takeover on t2 (Chromium tab) -> GET /takeover/{token} returns interactive <canvas>!
    let tk_resp = raw_http_request(
        addr,
        "POST",
        &format!("/tabs/{t2_id}/takeover"),
        None,
        Some("{}"),
    )
    .await;
    assert!(tk_resp.contains("200 OK"), "got: {tk_resp}");
    let tk_body = tk_resp.split("\r\n\r\n").nth(1).unwrap();
    let tk_json: Value = serde_json::from_str(tk_body).unwrap();
    let token = tk_json["token"].as_str().unwrap().to_string();

    let page_resp = raw_http_request(addr, "GET", &format!("/takeover/{token}"), None, None).await;
    assert!(page_resp.contains("200 OK"));
    assert!(page_resp.contains("<canvas id=\"screen\""));
    assert!(page_resp.contains("Hand Back to Agent"));
    let ws_cookie = extract_takeover_ws_cookie(&page_resp);
    let form_key = extract_form_key(&page_resp);

    // Invalid token on /takeover/bogus/ws AND valid token WITHOUT swe_tk_ws cookie MUST fail handshake!
    let bad_ws = tokio_tungstenite::connect_async(format!("ws://{addr}/takeover/bogus/ws")).await;
    assert!(bad_ws.is_err(), "invalid takeover token must be rejected");
    let no_cookie_ws =
        tokio_tungstenite::connect_async(format!("ws://{addr}/takeover/{token}/ws")).await;
    assert!(
        no_cookie_ws.is_err(),
        "takeover WS without swe_tk_ws cookie must be rejected"
    );

    // 4. Connect interactive WebSocket to /takeover/{token}/ws with cookie -> receive init + JPEG frame!
    let mut ws = connect_takeover_ws(addr, &token, &ws_cookie).await;

    let mut got_init = false;
    let mut got_frame = false;
    for _ in 0..4 {
        let msg = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await
            .expect("timed out waiting for takeover WS init/frame")
            .unwrap()
            .unwrap();
        if let Message::Text(txt) = msg {
            let v: Value = serde_json::from_str(&txt).unwrap();
            match v["type"].as_str() {
                Some("init") => {
                    assert!(v["shorthand"]
                        .as_str()
                        .unwrap()
                        .contains("Complete 2FA Login"));
                    got_init = true;
                }
                Some("frame") => {
                    assert_eq!(v["mime_type"], "image/jpeg");
                    assert!(!v["data_base64"].as_str().unwrap().is_empty());
                    got_frame = true;
                }
                _ => {}
            }
            if got_init && got_frame {
                break;
            }
        }
    }
    assert!(
        got_init && got_frame,
        "expected init + JPEG frame on takeover WS"
    );

    // 5. Forward human click onto the fixed button at (150, 70) and request semantic refresh!
    ws.send(Message::Text(
        json!({ "type": "mouse_down", "x": 150.0, "y": 70.0, "button": "left", "click_count": 1 })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    ws.send(Message::Text(
        json!({ "type": "mouse_up", "x": 150.0, "y": 70.0, "button": "left", "click_count": 1 })
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    ws.send(Message::Text(
        json!({ "type": "refresh_semantic" }).to_string().into(),
    ))
    .await
    .unwrap();

    let mut saw_verified = false;
    for _ in 0..8 {
        let msg = tokio::time::timeout(Duration::from_secs(3), ws.next())
            .await
            .expect("timed out waiting for refreshed semantic view")
            .unwrap()
            .unwrap();
        if let Message::Text(txt) = msg {
            let v: Value = serde_json::from_str(&txt).unwrap();
            if v["type"] == "semantic"
                && v["shorthand"]
                    .as_str()
                    .unwrap_or("")
                    .contains("human verified via WS!")
            {
                saw_verified = true;
                break;
            }
        }
    }
    assert!(
        saw_verified,
        "expected human click over /takeover/ws to update live tab"
    );

    // 6. Hand back to agent via POST /takeover/{token}/handback -> restores Lean mode!
    let hb = http(
        addr,
        "POST",
        &format!("/takeover/{token}/handback"),
        &format!("key={form_key}"),
    )
    .await;
    assert!(hb.contains("200 OK"), "handback failed: {hb}");
    {
        let mgr = tabs.lock().unwrap();
        let t2 = mgr
            .list_tabs()
            .into_iter()
            .find(|t| t.tab_id == t2_id)
            .unwrap();
        assert_eq!(t2.loading_mode, semantic_ir::LoadingMode::Lean);
        assert!(!t2.takeover_active);
    }

    server_task.abort();
    site_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_multi_tab_slow_navigation_never_stalls_health_sibling_tab_or_takeover_ws() {
    use axum::{response::Html, routing::get, Router};
    use backend_chromium::{BackendMode, Config as ChromiumConfig};
    use std::time::Instant;

    let slow_site = Router::new()
        .route(
            "/fast",
            get(|| async { Html("<html><body><h1>Fast Page</h1></body></html>") }),
        )
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(1600)).await;
                Html("<html><body><h1>Slow Page Done</h1></body></html>")
            }),
        );
    let site_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let site_addr = site_listener.local_addr().unwrap();
    let site_task = tokio::spawn(async move {
        let _ = axum::serve(site_listener, slow_site).await;
    });

    let tmp = tempfile::tempdir().unwrap();
    let tabs = Arc::new(Mutex::new(TabManager::with_router(
        tmp.path(),
        20,
        BackendMode::Auto,
        ChromiumConfig::default(),
    )));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(DaemonState::new(
        Arc::clone(&tabs),
        format!("http://{addr}"),
    ));
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // Open two live Chromium tabs.
    let r1 = raw_http_request(
        addr,
        "POST",
        "/tabs",
        None,
        Some(&json!({ "url": format!("http://{site_addr}/fast") }).to_string()),
    )
    .await;
    assert!(r1.contains("201 Created"), "t1 open failed: {r1}");
    let t1_id = extract_http_tab_id(&r1);
    let r2 = raw_http_request(
        addr,
        "POST",
        "/tabs",
        None,
        Some(&json!({ "url": format!("http://{site_addr}/fast") }).to_string()),
    )
    .await;
    assert!(r2.contains("201 Created"), "t2 open failed: {r2}");
    let t2_id = extract_http_tab_id(&r2);

    // Start interactive takeover on t2 and attach WebSocket using cookie from GET /takeover/{token}.
    let tk_resp = raw_http_request(
        addr,
        "POST",
        &format!("/tabs/{t2_id}/takeover"),
        None,
        Some("{}"),
    )
    .await;
    assert!(tk_resp.contains("200 OK"));
    let tk_json: Value = serde_json::from_str(tk_resp.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    let token = tk_json["token"].as_str().unwrap().to_string();
    let tk_page = raw_http_request(addr, "GET", &format!("/takeover/{token}"), None, None).await;
    let ws_cookie = extract_takeover_ws_cookie(&tk_page);
    let mut ws = connect_takeover_ws(addr, &token, &ws_cookie).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), ws.next()).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), ws.next()).await;

    // Kick off a slow 1.6s navigation on t1.
    let slow_url = format!("http://{site_addr}/slow");
    let t1_nav = t1_id.clone();
    let nav_task = tokio::spawn(async move {
        raw_http_request(
            addr,
            "POST",
            &format!("/tabs/{t1_nav}/navigate"),
            None,
            Some(&json!({ "url": slow_url }).to_string()),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(120)).await;

    // While t1 is blocked navigating, /health, /tabs, t2 /snapshot, and t2 takeover WS MUST all stay fast!
    let t_health = Instant::now();
    let h_resp = raw_http_request(addr, "GET", "/health", None, None).await;
    assert!(h_resp.contains("200 OK"));
    assert!(
        t_health.elapsed() < Duration::from_millis(400),
        "/health stalled behind slow t1 navigation: {:?}",
        t_health.elapsed()
    );

    let t_list = Instant::now();
    let l_resp = raw_http_request(addr, "GET", "/tabs", None, None).await;
    assert!(l_resp.contains("200 OK"));
    assert!(
        t_list.elapsed() < Duration::from_millis(400),
        "/tabs stalled behind slow t1 navigation: {:?}",
        t_list.elapsed()
    );

    let t_snap = Instant::now();
    let s_resp =
        raw_http_request(addr, "GET", &format!("/tabs/{t2_id}/snapshot"), None, None).await;
    assert!(s_resp.contains("200 OK") && s_resp.contains("Fast Page"));
    assert!(
        t_snap.elapsed() < Duration::from_millis(500),
        "t2 /snapshot stalled behind slow t1 navigation: {:?}",
        t_snap.elapsed()
    );

    let t_ws = Instant::now();
    ws.send(Message::Text(
        json!({ "type": "refresh_semantic" }).to_string().into(),
    ))
    .await
    .unwrap();
    let mut got_sem = false;
    for _ in 0..5 {
        if let Ok(Some(Ok(Message::Text(txt)))) =
            tokio::time::timeout(Duration::from_millis(600), ws.next()).await
        {
            if txt.contains("\"type\":\"semantic\"") && txt.contains("Fast Page") {
                got_sem = true;
                break;
            }
        }
    }
    assert!(
        got_sem && t_ws.elapsed() < Duration::from_millis(700),
        "t2 takeover WS stalled behind slow t1 navigation ({:?})",
        t_ws.elapsed()
    );

    let nav_resp = nav_task.await.unwrap();
    assert!(nav_resp.contains("200 OK") && nav_resp.contains("Slow Page Done"));

    server_task.abort();
    site_task.abort();
}

#[test]
fn mcp_page_act_takes_controls_by_name_and_lists_candidates_when_unsure() {
    let tmp = tempfile::tempdir().unwrap();
    let tabs = Arc::new(Mutex::new(TabManager::new(tmp.path(), 10)));
    let mcp = McpServer::new(Arc::clone(&tabs), "http://127.0.0.1:7331").with_all_tools(true);
    let request = |method: &str, params: Value| -> Value {
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let reply = mcp.handle_line(&line.to_string()).unwrap();
        serde_json::from_str::<Value>(&reply).unwrap()["result"].clone()
    };
    let call = |name: &str, arguments: Value| -> String {
        let res = request("tools/call", json!({"name": name, "arguments": arguments}));
        res["content"][0]["text"].as_str().unwrap().to_string()
    };

    // Every op and role the schema offers is one the engine reads.
    let tools = request("tools/list", json!({}))["tools"].clone();
    let act = tools.as_array().unwrap().iter();
    let schema = act.clone().find(|t| t["name"] == "page_act").unwrap()["inputSchema"].clone();
    let op_schema = &schema["properties"]["batch"]["items"];
    assert_eq!(
        &schema["properties"]["action"]["properties"],
        &op_schema["properties"]
    );
    let every_field = json!({"id": 1, "value": "v", "checked": true, "key": "Tab", "url": "u",
        "x_pct": 1, "y_pct": 1, "dx_px": 1, "dy_px": 1, "dialog": "Sure?",
        "fields": [{"label": "a", "value": "b"}, {"label": "c", "checked": true}]});
    for field in every_field.as_object().unwrap().keys() {
        assert!(op_schema["properties"][field].is_object(), "{field}");
    }
    let ops = op_schema["properties"]["op"]["enum"].as_array().unwrap();
    assert_eq!(ops.len(), 9);
    for op in ops {
        let mut fields = every_field.clone();
        fields["op"] = op.clone();
        if op == "fill_form" {
            fields.as_object_mut().unwrap().remove("id");
        }
        serde_json::from_value::<action_policy::ActionOp>(fields).unwrap();
    }
    let target = &op_schema["properties"]["target"];
    let roles = target["properties"]["role"]["enum"].as_array().unwrap();
    assert_eq!(roles.len(), 7);
    for role in roles {
        let named = json!({"role": role, "label": "x", "row": {"a": "b"}, "under": "h"});
        serde_json::from_value::<action_policy::Target>(named.clone()).unwrap();
        for field in named.as_object().unwrap().keys() {
            assert!(target["properties"][field].is_object(), "{field}");
        }
    }

    let open1 = call(
        "tab_open",
        json!({"html": "<main><h2>Danger</h2><button>Save</button>\
            <h2>Profile ](\"x\")</h2><button data-action=\"set-text:out:saved\">Save</button>\
            <p id=\"out\">idle</p></main>"}),
    );
    let t1 = extract_mcp_tab_id(&open1);
    let click = |target: Value| {
        call(
            "page_act",
            json!({"tab_id": t1, "action": {"op": "click", "target": target}}),
        )
    };
    let unsure = click(json!({"role": "button", "label": "Save"}));
    assert!(
        unsure.contains("0/1 halted — 2 matches for Button \"Save\""),
        "{unsure}"
    );
    let candidates: Vec<Value> = unsure
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    assert_eq!(candidates.len(), 2, "{unsure}");
    assert!(!unsure.contains("saved"));
    let done = click(candidates[1].clone());
    assert!(done.contains("saved"), "{done}");

    let batch = json!([{"op": "scroll"}, {"op": "click", "target": {"label": "Save"}}]);
    let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params":
        {"name": "page_act", "arguments": {"tab_id": t1, "batch": batch}}});
    let reply = mcp.handle_line(&line.to_string()).unwrap();
    assert!(
        reply.contains("invalid `batch[1]`: missing field `role`"),
        "{reply}"
    );

    let both = json!({"tab_id": t1, "action": {"op": "scroll"}, "batch": []});
    let params = json!({"name": "page_act", "arguments": both});
    let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params});
    let reply = mcp.handle_line(&line.to_string()).unwrap();
    assert!(
        reply.contains("give `action` or `batch`, not both"),
        "{reply}"
    );

    // The person who approves has to see which record it is.
    let open2 = call(
        "tab_open",
        json!({"html": "<main><table><tr><th>User</th><th>Company</th><th></th></tr>\
            <tr><td>lee</td><td>Acme</td><td><button>Delete</button></td></tr></table></main>"}),
    );
    let t2 = extract_mcp_tab_id(&open2);
    let policy = action_policy::SafetyPolicy {
        require_approval_for_deletions: true,
        ..Default::default()
    };
    tabs.lock().unwrap().configure_policy(&t2, policy).unwrap();
    let gated = call(
        "page_act",
        json!({"tab_id": t2, "action": {"op": "click", "target": {"role": "button", "label": "Delete"}}}),
    );
    assert!(
        gated.contains(
            "needs approval: click destructive control \"Delete\" in row {\"Company\": \"Acme\", \"User\": \"lee\"}"
        ),
        "{gated}"
    );

    // The first line only has room for a part of a long reason.
    let open3 = call(
        "tab_open",
        json!({"html": "<select aria-label=\"Reason\"><option>Came too late</option>\
            <option>Not as described</option><option>Broken when it came</option>\
            <option>Charged twice</option></select>"}),
    );
    let t3 = extract_mcp_tab_id(&open3);
    let target = json!({"role": "select", "label": "Reason"});
    let select = json!({"op": "select", "value": "Other", "target": target});
    let refused = call("page_act", json!({"tab_id": t3, "action": select}));
    let reason = refused.lines().find(|l| l.starts_with("reason: "));
    assert!(
        reason.is_some_and(|l| l.contains("Charged twice")),
        "{refused}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_loaded_again_takes_no_approval_or_id_from_before() {
    use axum::{response::Html, routing::get, Router};
    use backend_chromium::{BackendMode, Config};

    // Shows another comment each time.
    let visits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let page = move || async move {
        let n = visits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Html(format!(
            "<!DOCTYPE html><p>comment {n}</p><p id=out>kept</p>\
             <button onclick=\"out.textContent='deleted {n}'\">Delete</button>"
        ))
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let site = tokio::spawn(async move {
        let _ = axum::serve(listener, Router::new().route("/", get(page))).await;
    });

    let tmp = tempfile::tempdir().unwrap();
    let tabs = Arc::new(Mutex::new(TabManager::with_router(
        tmp.path(),
        20,
        BackendMode::Auto,
        Config::default(),
    )));
    let mcp = McpServer::new(Arc::clone(&tabs), "http://127.0.0.1:7331").with_all_tools(true);
    let call = |name: &str, arguments: Value| -> String {
        let params = json!({"name": name, "arguments": arguments});
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params});
        let reply = mcp.handle_line(&line.to_string()).unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        let text = reply["result"]["content"][0]["text"].as_str();
        text.unwrap_or_else(|| panic!("{reply}")).to_string()
    };
    for again in ["page_navigate", "tab_hibernate"] {
        let open_txt = call("tab_open", json!({"url": url}));
        let tab = extract_mcp_tab_id(&open_txt);
        let policy = action_policy::SafetyPolicy {
            require_approval_for_deletions: true,
            ..Default::default()
        };
        tabs.lock().unwrap().configure_policy(&tab, policy).unwrap();
        let delete = json!({"op": "click", "target": {"role": "button", "label": "Delete"}});
        let asked = call("page_act", json!({"tab_id": tab, "action": delete}));
        let token = asked.split("approval_token ").nth(1).unwrap();
        let token = token.split('.').next().unwrap();
        let approved = tabs.lock().unwrap().approve_policy_token(&tab, token);
        assert!(approved.unwrap(), "{asked}");
        call(again, json!({"tab_id": tab, "url": url}));
        let reply = call(
            "page_act",
            json!({"tab_id": tab, "action": delete, "approval_token": token}),
        );
        assert!(reply.contains("needs approval"), "{again}: {reply}");
        let reply = call(
            "page_act",
            json!({"tab_id": tab, "action": {"op": "click", "id": 1}}),
        );
        assert!(reply.contains("#1 not found"), "{again}: {reply}");
    }
    site.abort();
}

/// Sends one HTTP request over a fresh connection and returns the whole reply.
async fn http(addr: std::net::SocketAddr, method: &str, path: &str, body: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let kind = if body.starts_with('{') {
        "application/json"
    } else {
        "application/x-www-form-urlencoded"
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: {kind}\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await.unwrap();
    reply
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_person_on_the_takeover_page_can_approve_what_the_policy_file_gates() {
    let tmp = tempfile::tempdir().unwrap();
    let policy = r#"{"require_approval_for_payments": true}"#;
    let mut mgr = TabManager::new(tmp.path(), 10);
    mgr.set_policy(serde_json::from_str(policy).unwrap());
    // A misspelt gate would never close.
    let typo = r#"{"require_approval_for_payment": true}"#;
    assert!(serde_json::from_str::<action_policy::SafetyPolicy>(typo).is_err());

    let tabs = Arc::new(Mutex::new(mgr));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let app = build_router(DaemonState::new(Arc::clone(&tabs), &base));
    let server = tokio::spawn(serve_http(listener, app));
    let mcp = McpServer::new(tabs, &base);
    let request = |method: &str, params: Value| -> Value {
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        serde_json::from_str::<Value>(&mcp.handle_line(&line.to_string()).unwrap()).unwrap()
            ["result"]
            .clone()
    };
    let call = |name: &str, arguments: Value| -> String {
        let res = request("tools/call", json!({"name": name, "arguments": arguments}));
        res["content"][0]["text"].as_str().unwrap().to_string()
    };

    let tools = request("tools/list", json!({}))["tools"].clone();
    let names: Vec<&str> = tools
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "tab_open",
            "tab_close",
            "page_snapshot",
            "page_act",
            "run",
            "takeover_start"
        ]
    );
    assert!(call("tab_list", json!({})).contains("--tools all"));
    for gone in ["policy_approve", "policy_configure"] {
        assert!(call(gone, json!({"tab_id": "t1"})).contains("unknown tool"));
    }

    // Also with a profile, whose own policy has no gates.
    let open_pay = call(
        "tab_open",
        json!({"profile": "work", "html": "<p id=\"out\">open</p>\
            <button data-action=\"set-text:out:paid\">Pay $9 &lt;b&gt;</button>"}),
    );
    let t1 = extract_mcp_tab_id(&open_pay);
    let pay = |token: &str| {
        let target = json!({"role": "button", "label": "Pay $9 <b>"});
        let act = json!({"tab_id": t1, "action": {"op": "click", "target": target}, "approval_token": token});
        call("page_act", act)
    };
    let ask = || {
        let asked = pay("none");
        let at = asked.find("approval_token apr_").expect(&asked) + "approval_token ".len();
        asked[at..].split('.').next().unwrap().to_string()
    };
    let token = ask();
    assert!(!pay(&token).contains("paid"), "nobody approved it");

    let page = call("takeover_start", json!({"tab_id": t1}));
    let takeover = page.split("Token: ").nth(1).unwrap().trim().to_string();
    let view = http(addr, "GET", &format!("/takeover/{takeover}"), "").await;
    assert!(
        view.contains("Pay $9 &lt;b&gt;") && !view.contains("Pay $9 <b>"),
        "{view}"
    );
    let answer = format!("/takeover/{takeover}/approvals/{token}");
    assert!(view.contains(&answer));

    assert!(http(
        addr,
        "POST",
        &format!("/takeover/wrong/approvals/{token}"),
        "key=x&answer=approve"
    )
    .await
    .contains(" 400 "));
    // The agent knows the address and the token, but not what is hidden in the page.
    let open = call(
        "tab_open",
        json!({"url": format!("http://{addr}/%74akeover/{takeover}")}),
    );
    assert!(open.contains("for a person"), "{open}");
    assert!(view.to_lowercase().contains("x-frame-options: deny"));
    let forged = http(addr, "POST", &answer, "answer=approve").await;
    assert!(!forged.contains(" 303 "), "{forged}");
    let key = view.split("name=\"key\" value=\"").nth(1).unwrap();
    let key = key.split('"').next().unwrap();
    assert!(
        http(addr, "POST", &answer, &format!("key={key}&answer=deny"))
            .await
            .contains(" 303 ")
    );
    assert!(!pay(&token).contains("paid"));

    let token = ask();
    let answer = format!("/takeover/{takeover}/approvals/{token}");
    assert!(
        http(addr, "POST", &answer, &format!("key={key}&answer=approve"))
            .await
            .contains(" 303 ")
    );
    assert!(pay(&token).contains("paid"));
    assert!(!http(addr, "GET", &format!("/takeover/{takeover}"), "")
        .await
        .contains("/approvals/"));
    server.abort();
}

#[tokio::test]
async fn security_hardening_host_origin_cswsh_takeover_headers_and_policy_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let mut mgr = TabManager::new(tmp.path(), 20);
    mgr.set_policy(action_policy::SafetyPolicy {
        require_approval_for_payments: true,
        ..Default::default()
    });
    let snap = mgr
        .open_tab(Some("fixture://shop-checkout"), None, None, None, false)
        .unwrap();
    let tab_id = snap.tab_id;
    let img_handle = snap
        .frame
        .nodes
        .iter()
        .find(|n| n.role == semantic_ir::SemanticRole::Image)
        .unwrap()
        .handle
        .unwrap();
    let tabs = Arc::new(Mutex::new(mgr));

    // 1. Policy locked WITHOUT admin_token: `/policy` and `/policy/approve` MUST return 403!
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(
        DaemonState::new(Arc::clone(&tabs), format!("http://{addr}"))
            .with_auth_token(Some("agent-tok".into())),
    );
    let server = tokio::spawn(serve_http(listener, app));

    // DNS rebinding Host header -> 403 Forbidden on both /health and /tabs!
    let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    tcp.write_all(b"GET /health HTTP/1.1\r\nHost: evil.attacker:7331\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut rebind_resp = String::new();
    tcp.read_to_string(&mut rebind_resp).await.unwrap();
    assert!(
        rebind_resp.contains("403 Forbidden"),
        "DNS rebinding Host must be 403: {rebind_resp}"
    );

    // Cross-origin Origin header -> 403 Forbidden on /tabs and /ws/{id}!
    let mut tcp2 = tokio::net::TcpStream::connect(addr).await.unwrap();
    let xorig_req = format!(
        "GET /tabs HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer agent-tok\r\nConnection: close\r\n\r\n"
    );
    tcp2.write_all(xorig_req.as_bytes()).await.unwrap();
    let mut xorig_resp = String::new();
    tcp2.read_to_string(&mut xorig_resp).await.unwrap();
    assert!(
        xorig_resp.contains("403 Forbidden"),
        "cross-origin GET /tabs must be 403: {xorig_resp}"
    );

    let mut ws_xorig = format!("ws://{addr}/ws/{tab_id}")
        .into_client_request()
        .unwrap();
    ws_xorig
        .headers_mut()
        .insert("Authorization", "Bearer agent-tok".parse().unwrap());
    ws_xorig
        .headers_mut()
        .insert("Origin", "https://evil.example".parse().unwrap());
    assert!(
        tokio_tungstenite::connect_async(ws_xorig).await.is_err(),
        "cross-origin WS /ws/{tab_id} must be rejected"
    );

    // Takeover WS without Origin header MUST be rejected (C3)
    let tk_start_resp = raw_http_request(
        addr,
        "POST",
        &format!("/tabs/{tab_id}/takeover"),
        Some("Bearer agent-tok"),
        Some("{}"),
    )
    .await;
    let tk_json: Value =
        serde_json::from_str(tk_start_resp.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    let tk_tok = tk_json["token"].as_str().unwrap();
    let tk_page = raw_http_request(addr, "GET", &format!("/takeover/{tk_tok}"), None, None).await;
    let tk_cookie = extract_takeover_ws_cookie(&tk_page);
    let mut tk_no_origin = format!("ws://{addr}/takeover/{tk_tok}/ws")
        .into_client_request()
        .unwrap();
    tk_no_origin
        .headers_mut()
        .insert("Cookie", tk_cookie.parse().unwrap());
    assert!(
        tokio_tungstenite::connect_async(tk_no_origin)
            .await
            .is_err(),
        "takeover WS without Origin header must be rejected"
    );

    // Locked operator --policy refuses /tabs/{id}/policy and /tabs/{id}/policy/approve with 403!
    let relax = raw_http_request(
        addr,
        "POST",
        &format!("/tabs/{tab_id}/policy"),
        Some("Bearer agent-tok"),
        Some("{}"),
    )
    .await;
    assert!(
        relax.contains("403 Forbidden"),
        "policy locked without admin token must 403: {relax}"
    );
    let self_apr = raw_http_request(
        addr,
        "POST",
        &format!("/tabs/{tab_id}/policy/approve"),
        Some("Bearer agent-tok"),
        Some(r#"{"token":"apr_fake"}"#),
    )
    .await;
    assert!(
        self_apr.contains("403 Forbidden"),
        "policy approve locked without admin token must 403: {self_apr}"
    );

    // Peek response sets X-Content-Type-Options: nosniff!
    let mut tcp_peek = tokio::net::TcpStream::connect(addr).await.unwrap();
    let peek_req = format!(
        "GET /tabs/{tab_id}/peek/{img_handle} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer agent-tok\r\nConnection: close\r\n\r\n"
    );
    tcp_peek.write_all(peek_req.as_bytes()).await.unwrap();
    let mut peek_bytes = Vec::new();
    tcp_peek.read_to_end(&mut peek_bytes).await.unwrap();
    let peek_head = String::from_utf8_lossy(&peek_bytes);
    assert!(
        peek_head
            .to_lowercase()
            .contains("x-content-type-options: nosniff"),
        "peek must set nosniff: {peek_head}"
    );

    // Takeover page sets full security headers + HttpOnly SameSite=Strict cookie; cross-site handback rejected!
    let tk_resp = raw_http_request(
        addr,
        "POST",
        &format!("/tabs/{tab_id}/takeover"),
        Some("Bearer agent-tok"),
        Some("{}"),
    )
    .await;
    let tk_json: Value = serde_json::from_str(tk_resp.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    let token = tk_json["token"].as_str().unwrap();
    let page = raw_http_request(addr, "GET", &format!("/takeover/{token}"), None, None).await;
    let lower = page.to_lowercase();
    for expected_hdr in [
        "x-frame-options: deny",
        "content-security-policy:",
        "referrer-policy: no-referrer",
        "cache-control: no-store",
        "x-content-type-options: nosniff",
        "httponly",
        "samesite=strict",
    ] {
        assert!(
            lower.contains(expected_hdr),
            "missing header `{expected_hdr}` in:\n{page}"
        );
    }
    let form_key = extract_form_key(&page);
    let mut tcp3 = tokio::net::TcpStream::connect(addr).await.unwrap();
    let body = format!("key={form_key}");
    let xsite_hb = format!(
        "POST /takeover/{token}/handback HTTP/1.1\r\nHost: {addr}\r\nSec-Fetch-Site: cross-site\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    tcp3.write_all(xsite_hb.as_bytes()).await.unwrap();
    let mut xsite_resp = String::new();
    tcp3.read_to_string(&mut xsite_resp).await.unwrap();
    assert!(
        xsite_resp.contains("403 Forbidden"),
        "cross-site handback must 403: {xsite_resp}"
    );
    server.abort();

    // 2. With separate `--admin-token`: wrong admin token returns 403, valid X-SWE-Admin-Token returns 200!
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let app2 = build_router(
        DaemonState::new(Arc::clone(&tabs), format!("http://{addr2}"))
            .with_auth_token(Some("agent-tok".into()))
            .with_admin_token(Some("op-admin-999".into())),
    );
    let server2 = tokio::spawn(serve_http(listener2, app2));

    async fn send_admin_policy(
        addr: std::net::SocketAddr,
        tab_id: &str,
        admin_hdr: Option<&str>,
    ) -> String {
        let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let body = "{}";
        let mut req = format!(
            "POST /tabs/{tab_id}/policy HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer agent-tok\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        if let Some(tok) = admin_hdr {
            req.push_str(&format!("X-SWE-Admin-Token: {tok}\r\n"));
        }
        req.push_str(&format!("\r\n{body}"));
        tcp.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        tcp.read_to_string(&mut resp).await.unwrap();
        resp
    }
    assert!(send_admin_policy(addr2, &tab_id, None)
        .await
        .contains("403 Forbidden"));
    assert!(send_admin_policy(addr2, &tab_id, Some("wrong"))
        .await
        .contains("403 Forbidden"));
    assert!(send_admin_policy(addr2, &tab_id, Some("op-admin-999"))
        .await
        .contains("200 OK"));
    server2.abort();
}

#[tokio::test]
async fn security_hardening_unix_socket_perms_non_socket_refusal_auth_and_line_cap() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. bind_unix_socket MUST refuse to unlink a pre-existing regular file!
    let victim = tmp.path().join("important.txt");
    std::fs::write(&victim, "keep-me").unwrap();
    let err = bind_unix_socket(&victim).expect_err("must refuse regular file");
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep-me");

    // 2. Socket permissions are 0600, auth token is enforced, and >2 MiB lines are rejected!
    let sock_path = tmp.path().join("auth.sock");
    let listener = bind_unix_socket(&sock_path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "unix socket must be owner-only 0600");
    }

    let tabs = Arc::new(Mutex::new(TabManager::new(tmp.path(), 10)));
    let task = tokio::spawn(async move {
        let _ = serve_unix_listener(listener, tabs, Some("unix-secret-42".into())).await;
    });

    let mut stream = UnixStream::connect(&sock_path).await.unwrap();
    stream
        .write_all(b"{\"cmd\":\"list_tabs\"}\n")
        .await
        .unwrap();
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while stream.read_exact(&mut byte).await.is_ok() {
        line.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
    }
    assert!(
        String::from_utf8_lossy(&line).contains("unauthorized"),
        "missing auth_token must fail: {}",
        String::from_utf8_lossy(&line)
    );

    stream
        .write_all(b"{\"cmd\":\"list_tabs\",\"auth_token\":\"unix-secret-42\"}\n")
        .await
        .unwrap();
    line.clear();
    while stream.read_exact(&mut byte).await.is_ok() {
        line.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
    }
    assert_eq!(String::from_utf8_lossy(&line).trim(), "[]");

    // Oversized line (> 2 MiB) returns error and closes stream cleanly without OOM!
    let mut big = vec![b'a'; 2 * 1024 * 1024 + 128];
    big.push(b'\n');
    let _ = stream.write_all(&big).await;
    let mut err_reply = String::new();
    let _ = stream.read_to_string(&mut err_reply).await;
    assert!(
        err_reply.contains("exceeds 2 MiB"),
        "expected 2 MiB line cap error, got: {err_reply}"
    );
    task.abort();
}

#[test]
fn security_hardening_password_redacted_and_load_html_invalidates_approvals() {
    let tmp = tempfile::tempdir().unwrap();
    let mut mgr = TabManager::new(tmp.path(), 10);
    let html = r#"<!DOCTYPE html><html><body>
      <label for="pw">Password</label>
      <input id="pw" type="password" value="SuperSecretLengthTestPassword999">
      <button>Delete Workspace</button>
    </body></html>"#;
    let snap = mgr
        .open_tab(
            Some("https://app.example/account"),
            Some(html),
            None,
            None,
            false,
        )
        .unwrap();
    assert!(
        !snap.shorthand.contains("SuperSecret"),
        "password plaintext leaked:\n{}",
        snap.shorthand
    );
    assert!(
        snap.shorthand.contains("val=\"[redacted]\""),
        "expected fixed [redacted] marker without length leak:\n{}",
        snap.shorthand
    );

    // Approving a deletion token then calling load_html MUST invalidate that token!
    mgr.configure_policy(
        &snap.tab_id,
        action_policy::SafetyPolicy {
            require_approval_for_deletions: true,
            ..Default::default()
        },
    )
    .unwrap();
    let del_id = snap
        .frame
        .nodes
        .iter()
        .find(|n| n.label == "Delete Workspace")
        .unwrap()
        .handle
        .unwrap();
    let res = mgr
        .act(
            &snap.tab_id,
            &[action_policy::ActionOp::Click { id: del_id }],
            None,
        )
        .unwrap();
    let tok = match res.halt {
        Some(action_policy::BatchHalt::ApprovalRequired { pending }) => pending.token,
        other => panic!("expected ApprovalRequired, got {other:?}"),
    };
    assert!(mgr.approve_policy_token(&snap.tab_id, &tok).unwrap());
    mgr.load_html(&snap.tab_id, "https://app.example/account", html)
        .unwrap();
    let del_id2 = mgr
        .snapshot(&snap.tab_id)
        .unwrap()
        .frame
        .nodes
        .iter()
        .find(|n| n.label == "Delete Workspace")
        .unwrap()
        .handle
        .unwrap();
    let res2 = mgr
        .act(
            &snap.tab_id,
            &[action_policy::ActionOp::Click { id: del_id2 }],
            Some(&tok),
        )
        .unwrap();
    assert!(
        matches!(
            res2.halt,
            Some(action_policy::BatchHalt::ApprovalRequired { .. })
        ),
        "load_html must invalidate previously approved tokens, got: {:?}",
        res2.halt
    );
}

#[tokio::test]
async fn wave1_inline_html_under_allowed_domains_hibernation_policy_recheck_and_takeover_hardening()
{
    let tmp = tempfile::tempdir().unwrap();
    let mut mgr = TabManager::new(tmp.path(), 10);

    // 1. Inline HTML with omitted url MUST be blocked when allowed_domains is active (C5).
    let strict = action_policy::SafetyPolicy {
        allowed_domains: vec!["bank.example".into()],
        ..Default::default()
    };
    mgr.set_policy(strict);
    let err = mgr
        .open_tab(None, Some("<h1>Injected</h1>"), None, None, false)
        .expect_err("inline HTML must not bypass allowed_domains");
    assert!(
        err.to_string().contains("allowed_domains"),
        "expected allowed_domains refusal, got: {err}"
    );

    // 2. Hibernated tab wake MUST re-check updated tab policy before navigating/loading (M9).
    let mut mgr2 = TabManager::new(tmp.path(), 10);
    let snap = mgr2
        .open_tab(
            Some("https://old.example/page"),
            Some("<h1>Old</h1>"),
            None,
            None,
            false,
        )
        .unwrap();
    mgr2.hibernate_tab(&snap.tab_id).unwrap();
    let tighter = action_policy::SafetyPolicy {
        blocked_domains: vec!["old.example".into()],
        ..Default::default()
    };
    mgr2.configure_policy(&snap.tab_id, tighter).unwrap();
    let wake_err = mgr2
        .snapshot(&snap.tab_id)
        .expect_err("hibernated tab must re-check blocked_domains on wake");
    assert!(
        wake_err.to_string().contains("blocked"),
        "expected blocked policy error on wake, got: {wake_err}"
    );

    // 3. Non-Chromium takeover fallback uses strict `sandbox=""` (not allow-forms), and invalid
    //    `answer_approval` values return 400 Bad Request (M2).
    let tabs = Arc::new(Mutex::new(TabManager::new(tmp.path(), 10)));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(DaemonState::new(
        Arc::clone(&tabs),
        format!("http://{addr}"),
    ));
    let server = tokio::spawn(serve_http(listener, app));

    let opened = tabs
        .lock()
        .unwrap()
        .open_tab(
            Some("https://app.example/pay"),
            Some("<button>Delete Account</button>"),
            None,
            None,
            false,
        )
        .unwrap();
    let tk = tabs
        .lock()
        .unwrap()
        .start_takeover(&opened.tab_id, &format!("http://{addr}"))
        .unwrap();
    let page = raw_http_request(addr, "GET", &format!("/takeover/{}", tk.token), None, None).await;
    assert!(
        page.contains(r#"<iframe sandbox="" srcdoc="#),
        "fallback takeover iframe must use empty sandbox attribute"
    );
    assert!(
        !page.contains(r#"sandbox="allow-forms""#),
        "fallback takeover iframe must not enable allow-forms"
    );
    let form_key = extract_form_key(&page);
    let body = format!("key={form_key}&answer=maybe");
    let mut tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "POST /takeover/{}/approvals/apr_dummy HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        tk.token,
        body.len()
    );
    tcp.write_all(req.as_bytes()).await.unwrap();
    let mut resp = String::new();
    tcp.read_to_string(&mut resp).await.unwrap();
    assert!(
        resp.contains("400 Bad Request"),
        "invalid answer_approval value must return 400, got: {resp}"
    );
    server.abort();
}
