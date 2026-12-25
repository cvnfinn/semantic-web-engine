//! `run`: a task done once is saved, replayed, and continued from the step where it stopped. Real
//! Chrome on a small site that counts every write it gets.

use axum::{extract::State, response::Html, routing::get, routing::post, Router};
use backend_chromium::{BackendMode, Config};
use daemon::{build_router, serve_http, DaemonState, McpServer, TabManager};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// `CHANGE` is what is different from the day the task was recorded.
const PAGE: &str = r#"<!DOCTYPE html><title>Bills</title><main id="app"></main><script>
const CHANGE = '__CHANGE__', WRITES = '__WRITES__', id = location.pathname.split('/')[2], app = document.getElementById('app');
const el = (tag, props = {}, ...kids) => { const e = Object.assign(document.createElement(tag), props); e.append(...kids); return e };
const wait = ms => new Promise(r => setTimeout(r, ms));
const send = what => fetch('/write', { method: 'POST', body: what }).then(r => r.text());
const show = (...kids) => app.replaceChildren(...kids);
function details() {
  const amount = el('input'), pin = el('input', { type: 'password' });
  const reason = el('select', {}, el('option', { textContent: 'Late' }), el('option', { textContent: 'Broken' }));
  const save = el('button', { textContent: CHANGE == 'rename' ? 'Store' : 'Save' });
  save.onclick = async () => {
    if (CHANGE == 'confirm' && !confirm('Save ' + id + '?')) return;
    await send(['save', id, amount.value, reason.value, pin.value].join(' '));
    if (CHANGE == 'late') await wait(4000);
    if (CHANGE == 'stuck') return;
    review(amount.value);
  };
  show(el('h1', { textContent: 'Bill ' + id }), el('label', {}, 'Amount', amount), el('label', {}, 'Reason', reason),
    el('label', {}, 'PIN', pin), save, el('button', { textContent: 'Odd', onclick: () => send('odd') }));
  if (CHANGE == 'banner') {
    const over = el('div', { style: 'position:fixed;inset:0;background:#fff' });
    over.setAttribute('role', 'dialog');
    over.append(el('p', { textContent: 'We have news' }), el('button', { textContent: 'Dismiss', onclick: () => over.remove() }));
    app.append(over);
  }
  if (CHANGE == 'clamp') amount.oninput = () => setTimeout(() => amount.value = '7', 60);
  if (CHANGE == 'reset') pin.onfocus = () => amount.value = '7';
}
async function review(amount) {
  const submit = el('button', { textContent: CHANGE == 'pay' ? 'Pay now' : 'Submit' });
  submit.onclick = async () => {
    show(el('p', { textContent: 'Submitting' }));
    await send('submit ' + id);
    await wait(300);
    show(el('h1', { textContent: 'Bill submitted' }), el('p', { textContent: 'Reference ' + id }));
  };
  show(el('h1', { textContent: 'Check' }), el('p', { textContent: `Credit $${CHANGE == 'wrong' ? '999' : amount} on ${id}` }),
    ...(CHANGE == 'stale' ? [el('p', { textContent: 'Bill submitted' })] : []), submit);
}
function list() {
  const row = no => {
    const status = el('td', { textContent: WRITES.includes('credit ' + no) ? 'Credited' : 'Open' });
    const act = el('button', { textContent: 'Credit', onclick: async () => { await send('credit ' + no); status.textContent = 'Credited' } });
    return el('tr', {}, el('td', { textContent: no }), status, el('td', {}, act));
  };
  const head = el('tr', {}, ...['Bill', 'Status', 'Do'].map(t => el('th', { textContent: t })));
  show(el('h1', { textContent: 'All bills' }), el('table', {}, head, row('B-20'), row('B-21'), row('B-22')));
}
if (id == 'list') list();
else if (location.pathname.endsWith('/leave')) location.href = `http://localhost:${location.port}/bills/x`;
else details();
</script>"#;

#[derive(Clone, Default)]
struct Site {
    change: Arc<Mutex<String>>,
    writes: Arc<Mutex<Vec<String>>>,
}

struct Desk {
    site: Site,
    base: String,
    tabs: Arc<Mutex<TabManager>>,
    mcp: McpServer,
    server: String,
    dir: tempfile::TempDir,
}

impl Desk {
    async fn new() -> Self {
        let site = Site::default();
        let app = Router::new()
            .route(
                "/bills/{*rest}",
                get(|State(s): State<Site>| async move {
                    let page = PAGE.replace("__CHANGE__", &s.change.lock().unwrap());
                    Html(page.replace("__WRITES__", &s.writes.lock().unwrap().join(";")))
                }),
            )
            .route(
                "/write",
                post(|State(s): State<Site>, body: String| async move {
                    s.writes.lock().unwrap().push(body);
                }),
            )
            .with_state(site.clone());
        let listen = || tokio::net::TcpListener::bind("127.0.0.1:0");
        let listener = listen().await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let site_name = base.replace("http://", "").replace(['.', ':'], "_");
        std::env::set_var(format!("SWE_SECRET_{site_name}__PIN"), "804417");

        let dir = tempfile::tempdir().unwrap();
        let tabs = Self::engine(&dir);
        let listener = listen().await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        let app = build_router(DaemonState::new(Arc::clone(&tabs), &server));
        tokio::spawn(serve_http(listener, app));
        let mcp = McpServer::new(Arc::clone(&tabs), &server);
        Self {
            site,
            base,
            tabs,
            mcp,
            server,
            dir,
        }
    }

    fn engine(dir: &tempfile::TempDir) -> Arc<Mutex<TabManager>> {
        let config = Config::default();
        let mut mgr = TabManager::with_router(dir.path(), 20, BackendMode::Auto, config);
        mgr.set_flows_dir(dir.path().join("flows"));
        Arc::new(Mutex::new(mgr))
    }

    fn call(&self, tool: &str, arguments: Value) -> String {
        let params = json!({"name": tool, "arguments": arguments});
        let line = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params});
        let reply = self.mcp.handle_line(&line.to_string()).unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .into()
    }

    /// The reply of `run`, or `{"refused": why}`.
    fn run(&self, arguments: Value) -> Value {
        let said = self.call("run", arguments);
        serde_json::from_str(&said).unwrap_or_else(|_| json!({ "refused": said }))
    }

    fn act(&self, tab: &str, batch: Value) -> String {
        self.call("page_act", json!({"tab_id": tab, "batch": batch}))
    }

    fn open(&self, id: &str) -> String {
        let said = self.call(
            "tab_open",
            json!({"url": format!("{}/bills/{id}", self.base)}),
        );
        said.lines().next().unwrap().replace("tab_id: ", "")
    }

    fn wait_for(&self, tab: &str, text: &str) {
        let mut page = String::new();
        for _ in 0..50 {
            page = self.call("page_snapshot", json!({"tab_id": tab}));
            if page.contains(text) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("no {text:?} in {page}");
    }

    /// Does the task by hand on bill B-10 and saves it as `credit`.
    fn record(&self) -> Value {
        self.site.change.lock().unwrap().clear();
        let tab = self.open("B-10");
        self.act(&tab, steps("12.50"));
        self.wait_for(&tab, "Bill submitted");
        let saved = self.run(json!({"save": "credit", "tab_id": tab,
            "params": {"bill": "B-10", "amount": "12.50", "reason": "Broken"}}));
        self.site.writes.lock().unwrap().clear();
        saved
    }

    fn replay(&self, change: &str, id: &str) -> Value {
        *self.site.change.lock().unwrap() = change.into();
        self.run(
            json!({"name": "credit", "args": {"bill": id, "amount": "3.40", "reason": "Broken"}}),
        )
    }

    fn writes(&self) -> Vec<String> {
        std::mem::take(&mut *self.site.writes.lock().unwrap())
    }

    fn flow(&self) -> Value {
        let file = self.dir.path().join("flows/credit.json");
        serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
    }
}

fn steps(amount: &str) -> Value {
    let field = |role: &str, label: &str| json!({"role": role, "label": label});
    json!([
        {"op": "fill", "target": field("input", "Amount"), "value": amount},
        {"op": "select", "target": field("select", "Reason"), "value": "Broken"},
        {"op": "fill", "target": field("input", "PIN"), "value": "804417"},
        {"op": "click", "target": field("button", "Save")},
        {"op": "click", "target": field("button", "Submit")},
    ])
}

fn both(id: &str) -> Vec<String> {
    vec![
        format!("save {id} 3.40 Broken 804417"),
        format!("submit {id}"),
    ]
}

fn refused(reply: &Value, why: &str) {
    let said = reply["refused"].as_str().unwrap_or_default();
    assert!(said.contains(why), "want `{why}`, got {reply}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_task_runs_for_another_record_and_its_repairs_last() {
    let desk = Desk::new().await;
    let saved = desk.record();
    let flow = desk.flow();
    assert_eq!(flow["origin"], json!(desk.base), "{saved}");
    assert_eq!(
        flow["params"],
        json!({"bill": {}, "amount": {}, "reason": {}, "pin": {"secret": true}})
    );
    let button = |label: &str| json!({"role": "button", "label": label});
    assert_eq!(
        flow["steps"],
        json!([
            {"op": "navigate", "url": format!("{}/bills/{{{{bill}}}}", desk.base), "expect": "Bill {{bill}}"},
            {"op": "fill", "target": {"role": "input", "label": "Amount"}, "value": "{{amount}}"},
            {"op": "select", "target": {"role": "select", "label": "Reason"}, "value": "{{reason}}"},
            {"op": "fill", "target": {"role": "input", "label": "PIN"}, "value": "{{pin}}"},
            {"op": "click", "target": button("Save"), "commit": true, "expect": "Check", "readback": ["{{bill}}"]},
            {"op": "click", "target": button("Submit"), "commit": true, "expect": "Bill submitted",
                "readback": ["{{amount}}", "{{bill}}"]},
        ])
    );

    let tabs = || desk.tabs.lock().unwrap().list_tabs().len();
    let open = tabs();
    let done = desk.replay("", "B-100");
    assert_eq!(
        (&done["done"], desk.writes()),
        (&json!(true), both("B-100")),
        "{done}"
    );
    assert_eq!(tabs(), open, "a finished run leaves no tab");

    // Another name for the button: the patch is stored once its result was seen.
    let stop = desk.replay("rename", "B-2");
    assert_eq!(
        (&stop["stopped_at"], &stop["of"]),
        (&json!(5), &json!(6)),
        "{stop}"
    );
    assert_eq!(stop["step_state"], "not_sent");
    assert_eq!(stop["done"], json!([1, 2, 3, 4]));
    assert!(stop["page"].as_str().unwrap().contains("Store"));
    let patch = json!({"target": {"label": "Store"}, "expect": "Check"});
    let next = desk.run(json!({"run_id": stop["run_id"], "from": 5, "patch": patch}));
    assert_eq!(
        (&next["done"], desk.writes()),
        (&json!(true), both("B-2")),
        "{next}"
    );
    assert_eq!(desk.flow()["steps"][4]["target"], button("Store"));
    assert_eq!(desk.replay("rename", "B-3")["done"], true);
    assert_eq!(desk.writes(), both("B-3"));

    // A result that comes late: it is waited for and never sent again.
    desk.record();
    let mut flow = desk.flow();
    flow["steps"][4]["wait_s"] = json!(1);
    let file = desk.dir.path().join("flows/credit.json");
    std::fs::write(&file, flow.to_string()).unwrap();
    let stop = desk.replay("late", "B-4");
    assert_eq!(stop["step_state"], "sent_unconfirmed", "{stop}");
    let next = desk.run(json!({"run_id": stop["run_id"], "from": 5, "patch": {"wait_s": 8}}));
    assert_eq!(
        (&next["done"], desk.writes()),
        (&json!(true), both("B-4")),
        "{next}"
    );
    assert_eq!(desk.replay("late", "B-5")["done"], true);
    assert_eq!(desk.writes(), both("B-5"));

    // A banner that is dismissed becomes a step that is left out when there is none.
    desk.record();
    let stop = desk.replay("banner", "B-6");
    assert_eq!(stop["stopped_at"], 2, "{stop}");
    let next = desk.run(json!({"run_id": stop["run_id"], "from": 2, "dismiss": button("Dismiss")}));
    assert_eq!(
        (&next["done"], desk.writes()),
        (&json!(true), both("B-6")),
        "{next}"
    );
    for (change, id) in [("banner", "B-7"), ("", "B-8")] {
        let done = desk.replay(change, id);
        assert_eq!(
            (&done["done"], desk.writes()),
            (&json!(true), both(id)),
            "{done}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_is_sent_once_and_only_a_person_can_say_that_it_failed() {
    let desk = Desk::new().await;
    desk.record();
    let mut flow = desk.flow();
    flow["steps"][4]["wait_s"] = json!(1);
    std::fs::write(desk.dir.path().join("flows/credit.json"), flow.to_string()).unwrap();
    let sent = vec!["save B-1 3.40 Broken 804417".to_string()];

    let stop = desk.replay("stuck", "B-1");
    let again = json!({"run_id": stop["run_id"], "from": 5});
    assert_eq!(stop["step_state"], "sent_unconfirmed", "{stop}");
    refused(&desk.run(again.clone()), "not be sent again");
    refused(
        &desk.run(json!({"run_id": stop["run_id"], "from": 6})),
        "has not happened",
    );
    // Text that was there before the click proves nothing.
    let old = json!({"run_id": stop["run_id"], "from": 5, "patch": {"expect": "Bill B-1"}});
    refused(&desk.run(old), "before");
    refused(&desk.replay("", "B-1"), "already sent");
    assert_eq!(desk.writes(), sent);

    // A crash after the click: what is on disk still knows.
    let after = Desk {
        tabs: Desk::engine(&desk.dir),
        ..desk
    };
    let after = Desk {
        mcp: McpServer::new(Arc::clone(&after.tabs), &after.server),
        ..after
    };
    let lost = after.run(again.clone());
    refused(&lost, "tab_lost");
    refused(&lost, "cannot start again");
    refused(&after.replay("", "B-1"), "already sent");
    assert_eq!(after.writes(), Vec::<String>::new());

    // A person looks at the tab and says that it did not happen.
    let stop = after.replay("stuck", "B-2");
    let start = after.call("takeover_start", json!({"tab_id": stop["tab_id"]}));
    let token = start.split("Token: ").nth(1).unwrap().trim().to_string();
    let again = json!({"run_id": stop["run_id"], "from": 5});
    let mut mgr = after.tabs.lock().unwrap();
    let view = mgr.render_takeover_view(&token).unwrap();
    assert!(
        view.contains(&format!("/takeover/{token}/run")),
        "asks the person"
    );
    drop(mgr);
    TabManager::answer_run_concurrent(&after.tabs, &token, false).unwrap();
    let stop = after.run(again);
    assert_eq!(stop["step_state"], "sent_unconfirmed", "{stop}");
    assert_eq!(after.writes().len(), 2, "sent again once");
    TabManager::answer_run_concurrent(&after.tabs, &token, true).unwrap();
    let stop = after.run(json!({"run_id": stop["run_id"], "from": 5}));
    assert_eq!(
        (&stop["stopped_at"], &stop["step_state"]),
        (&json!(6), &json!("not_sent")),
        "{stop}"
    );

    // A tab that is lost before anything was sent.
    let stop = after.replay("rename", "B-3");
    after.call("tab_close", json!({"tab_id": stop["tab_id"]}));
    let lost = after.run(json!({"run_id": stop["run_id"], "from": 5}));
    refused(&lost, "tab_lost");
    refused(&lost, "can start again");
    assert_eq!(after.replay("", "B-3")["done"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_stops_before_a_write_that_would_be_wrong() {
    let desk = Desk::new().await;
    desk.record();
    let at = |stop: &Value, step: u32, why: &str| {
        let said = stop["reason"].as_str().unwrap_or_default();
        assert!(
            stop["stopped_at"] == step && said.contains(why),
            "want `{why}`, got {stop}"
        );
        assert_eq!(stop["step_state"], "not_sent", "{stop}");
    };
    at(&desk.replay("reset", "B-1"), 5, "Amount");
    assert_eq!(desk.writes(), Vec::<String>::new());
    at(&desk.replay("wrong", "B-2"), 6, "3.40");
    at(&desk.replay("stale", "B-3"), 6, "already on the page");
    assert_eq!(desk.writes().len(), 2, "only the two first writes");

    // The page asks something that was not asked before.
    let stop = desk.replay("confirm", "B-4");
    assert!(
        stop["reason"].as_str().unwrap().contains("Save B-4?"),
        "{stop}"
    );

    let stop = desk.replay("rename", "B-5");
    let id = stop["run_id"].clone();
    let from = |n: u32| json!({"run_id": id, "from": n});
    refused(&desk.run(from(4)), "step 5");
    refused(&desk.run(from(6)), "has not happened");
    let odd = json!({"run_id": id, "from": 5, "patch": {"value": "1"}});
    refused(&desk.run(odd), "unknown field");
    // What was typed is gone when the page is loaded again.
    let tab = stop["tab_id"].as_str().unwrap().to_string();
    desk.act(
        &tab,
        json!([{"op": "navigate", "url": format!("{}/bills/B-5", desk.base)}]),
    );
    refused(&desk.run(from(5)), "loaded again");

    let stop = desk.replay("rename", "B-6");
    let file = desk.dir.path().join("flows/credit.json");
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, text + "\n").unwrap();
    refused(
        &desk.run(json!({"run_id": stop["run_id"], "from": 5})),
        "file changed",
    );

    // Another site than the one the task was saved on.
    let mut flow = desk.flow();
    flow["steps"][0]["url"] = json!(format!("{}/bills/leave", desk.base));
    flow["steps"][0].as_object_mut().unwrap().remove("expect");
    std::fs::write(&file, flow.to_string()).unwrap();
    let stop = desk.replay("", "B-7");
    assert!(
        stop["reason"].as_str().unwrap().contains("allowed_domains"),
        "{stop}"
    );
    refused(
        &desk.run(json!({"name": "credit", "args": {"bill": "../x"}})),
        "missing",
    );
    assert_eq!(desk.writes(), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn only_what_can_be_told_apart_is_saved_and_secrets_never_are() {
    let desk = Desk::new().await;
    let save = |tab: &str, params: Value| {
        desk.run(json!({"save": "credit", "tab_id": tab, "params": params}))
    };
    let tab = desk.open("B-10");
    desk.act(&tab, steps("12.50"));
    refused(
        &save(&tab, json!({"bill": "B-10", "reason": "Broken"})),
        "Amount",
    );
    refused(
        &save(
            &tab,
            json!({"bill": "B-10", "amount": "12.50", "reason": "Broken", "x": "B-10"}),
        ),
        "same value",
    );
    refused(
        &save(
            &tab,
            json!({"bill": "B-10", "amount": "12.50", "reason": "Broken", "x": "zz"}),
        ),
        "`x`",
    );
    let odd = desk.run(json!({"save": "../credit", "tab_id": tab}));
    refused(&odd, "name");
    assert!(
        !desk.dir.path().join("flows").exists() && !desk.dir.path().join("credit.json").exists()
    );

    let tab = desk.open("B-11");
    let odd = json!({"role": "button", "label": "Odd"});
    desk.act(&tab, json!([{"op": "click", "target": odd}]));
    refused(&save(&tab, json!({"bill": "B-11"})), "nothing new");
    let kept = desk.run(
        json!({"save": "credit", "tab_id": tab, "params": {"bill": "B-11"}, "repeatable": [2]}),
    );
    assert_eq!(kept["steps"][1]["repeatable"], true, "{kept}");
    let tab = desk.open("B-12");
    desk.act(&tab, json!([{"op": "click_at", "x_pct": 99, "y_pct": 99}]));
    refused(&save(&tab, json!({"bill": "B-12"})), "place");

    // A person did a part: it stays a part for a person.
    let tab = desk.open("B-13");
    let start = desk.call("takeover_start", json!({"tab_id": tab}));
    let token = start.split("Token: ").nth(1).unwrap().trim();
    TabManager::answer_run_concurrent(&desk.tabs, token, true).unwrap_err();
    {
        let mut mgr = desk.tabs.lock().unwrap();
        let shown = mgr.snapshot(&tab).unwrap().frame;
        let save = shown.nodes.iter().find(|n| n.label == "Save").unwrap();
        let (x, y) = save.rect_px.center();
        let hand = mgr.takeover_bridge_for_token(token).unwrap().1.unwrap();
        for kind in ["mouse_down", "mouse_up"] {
            let event = json!({"type": kind, "x": x, "y": y, "button": "left", "click_count": 1});
            hand.send_input(serde_json::from_value(event).unwrap())
                .unwrap();
        }
        std::thread::sleep(Duration::from_millis(500));
        mgr.end_takeover_by_token(token).unwrap();
    }
    let submit = json!([{"op": "click", "target": {"role": "button", "label": "Submit"}}]);
    desk.act(&tab, submit);
    let kept = save(&tab, json!({"bill": "B-13"}));
    let ops: Vec<&Value> = kept["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| &s["op"])
        .collect();
    assert_eq!(ops, ["navigate", "handoff", "click"], "{kept}");
    desk.writes();
    let stop = desk.run(json!({"name": "credit", "args": {"bill": "B-14"}}));
    assert_eq!(stop["stopped_at"], 2, "{stop}");
    assert!(stop["reason"].as_str().unwrap().contains("takeover_start"));
    desk.act(
        stop["tab_id"].as_str().unwrap(),
        json!([{"op": "click", "target": {"role": "button", "label": "Save"}}]),
    );
    let done = desk.run(json!({"run_id": stop["run_id"], "from": 2}));
    assert_eq!(done["done"], true, "{done}");

    // The value of a secret shows up nowhere.
    desk.record();
    let mut flow = desk.flow();
    flow["steps"][4]["target"]["label"] = json!("Gone");
    flow["steps"][3]["target"]["label"] = json!("Amount");
    std::fs::write(desk.dir.path().join("flows/credit.json"), flow.to_string()).unwrap();
    let stop = desk.replay("", "B-15");
    assert!(
        stop["page"].as_str().unwrap().contains("<secret:pin>"),
        "{stop}"
    );
    let page = desk.call("page_snapshot", json!({"tab_id": stop["tab_id"]}));
    assert!(
        page.contains("<secret:pin>")
            && !page.contains("804417")
            && !stop.to_string().contains("804417")
    );
    let mut files = String::new();
    for dir in ["flows", "runs"] {
        for file in std::fs::read_dir(desk.dir.path().join(dir)).unwrap() {
            files += &std::fs::read_to_string(file.unwrap().path()).unwrap();
        }
    }
    assert!(files.contains("B-15") && !files.contains("804417"));

    // A stopped run is not left open for ever.
    let mut mgr = desk.tabs.lock().unwrap();
    let is_open = |mgr: &TabManager| {
        mgr.list_tabs()
            .iter()
            .any(|t| json!(t.tab_id) == stop["tab_id"])
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    mgr.close_idle_runs((now + Duration::from_secs(14 * 60)).as_millis() as u64);
    assert!(is_open(&mgr));
    let others = mgr.list_tabs().len();
    mgr.close_idle_runs((now + Duration::from_secs(16 * 60)).as_millis() as u64);
    assert!(!is_open(&mgr) && mgr.list_tabs().len() < others);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_waits_for_the_approval_of_a_person() {
    let desk = Desk::new().await;
    desk.record();
    // `Submit order` is a payment for the policy, `Submit` is not.
    let policy = json!({"require_approval_for_payments": true});
    let policy = serde_json::from_value(policy).unwrap();
    desk.tabs.lock().unwrap().set_policy(policy);
    let mut flow = desk.flow();
    flow["steps"][5]["target"]["label"] = json!("Pay now");
    std::fs::write(desk.dir.path().join("flows/credit.json"), flow.to_string()).unwrap();
    let stop = desk.replay("pay", "B-1");
    let go = json!({"run_id": stop["run_id"], "from": 6, "approval_token": stop["approval_token"]});
    assert_eq!(stop["step_state"], "not_sent", "{stop}");
    assert_eq!(
        desk.run(go.clone())["step_state"],
        "not_sent",
        "nobody approved it"
    );
    assert_eq!(desk.writes().len(), 1);

    let start = desk.call("takeover_start", json!({"tab_id": stop["tab_id"]}));
    let page = start.split("Token: ").nth(1).unwrap().trim();
    let token = stop["approval_token"].as_str().unwrap();
    TabManager::answer_approval_concurrent(&desk.tabs, page, token, true).unwrap();
    let done = desk.run(go);
    assert_eq!(
        (&done["done"], desk.writes()),
        (&json!(true), vec!["submit B-1".into()]),
        "{done}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_done_by_hand_or_late_is_not_done_again() {
    let desk = Desk::new().await;
    desk.record();
    let save = |label: &str| json!([{"op": "click", "target": {"role": "button", "label": label}}]);

    // A text that was on the page all along is no sign that a step was done by hand.
    let stop = desk.replay("rename", "B-1");
    let skip = json!({"run_id": stop["run_id"], "from": 6, "patch": {"expect": "Bill B-1"}});
    refused(&desk.run(skip), "has not happened");
    assert_eq!(desk.flow()["steps"][4]["expect"], "Check");

    // A wrong guess is not stored when the step is then done by hand, and that step counts as sent.
    let id = stop["run_id"].clone();
    let guess = json!({"run_id": id, "from": 5, "patch": {"target": {"label": "Sumbit"}}});
    assert_eq!(desk.run(guess)["step_state"], "not_sent");
    desk.act(stop["tab_id"].as_str().unwrap(), save("Store"));
    desk.site.change.lock().unwrap().clear();
    let done = desk.run(json!({"run_id": id, "from": 6}));
    assert_eq!(
        (&done["done"], desk.writes()),
        (&json!(true), both("B-1")),
        "{done}"
    );
    assert_eq!(desk.flow()["steps"][4]["target"]["label"], "Save");

    let mut flow = desk.flow();
    flow["steps"][5]["target"]["label"] = json!("Gone");
    std::fs::write(desk.dir.path().join("flows/credit.json"), flow.to_string()).unwrap();
    let stop = desk.replay("rename", "B-2");
    desk.act(stop["tab_id"].as_str().unwrap(), save("Store"));
    let stop = desk.run(json!({"run_id": stop["run_id"], "from": 6}));
    assert_eq!(stop["stopped_at"], 6, "{stop}");
    desk.call("tab_close", json!({"tab_id": stop["tab_id"]}));
    refused(
        &desk.run(json!({"run_id": stop["run_id"], "from": 6})),
        "cannot start again",
    );
    refused(&desk.replay("", "B-2"), "already sent");
    desk.writes();

    // The result comes after a person has said that it did not happen.
    flow["steps"][5]["target"]["label"] = json!("Submit");
    flow["steps"][4]["wait_s"] = json!(1);
    std::fs::write(desk.dir.path().join("flows/credit.json"), flow.to_string()).unwrap();
    let stop = desk.replay("late", "B-3");
    assert_eq!(stop["step_state"], "sent_unconfirmed", "{stop}");
    let start = desk.call("takeover_start", json!({"tab_id": stop["tab_id"]}));
    let token = start.split("Token: ").nth(1).unwrap().trim();
    TabManager::answer_run_concurrent(&desk.tabs, token, false).unwrap();
    desk.wait_for(stop["tab_id"].as_str().unwrap(), "Check");
    let done = desk.run(json!({"run_id": stop["run_id"], "from": 5}));
    assert_eq!(
        (&done["done"], desk.writes()),
        (&json!(true), both("B-3")),
        "{done}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_task_does_not_run_twice_at_once() {
    let desk = Desk::new().await;
    desk.record();
    *desk.site.change.lock().unwrap() = String::new();
    let args =
        json!({"name": "credit", "args": {"bill": "B-1", "amount": "3.40", "reason": "Broken"}});
    let replies: Vec<Value> = std::thread::scope(|scope| {
        let one = || desk.run(args.clone());
        let runs = [scope.spawn(one), scope.spawn(one)];
        runs.map(|run| run.join().unwrap()).to_vec()
    });
    let done = replies.iter().filter(|r| r["done"] == true).count();
    assert_eq!((done, desk.writes()), (1, both("B-1")), "{replies:?}");
    let other = replies.iter().find(|r| r["done"] != true).unwrap();
    refused(other, "not finished");
    // One after the other is what the caller asks for.
    assert_eq!(desk.run(args)["done"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_row_that_changes_its_status_confirms_the_click_in_it() {
    let desk = Desk::new().await;
    let tab = desk.open("list");
    let row = |bill: &str| json!({"role": "button", "label": "Credit", "row": {"Bill": bill}});
    desk.act(&tab, json!([{"op": "click", "target": row("B-20")}]));
    desk.wait_for(&tab, "Credited");
    let saved = desk.run(json!({"save": "credit", "tab_id": tab, "params": {"bill": "B-20"}}));
    assert_eq!(saved["steps"][1]["expect"], "Credited", "{saved}");
    let done = desk.run(json!({"name": "credit", "args": {"bill": "B-21"}}));
    assert_eq!(
        (&done["done"], desk.writes()),
        (
            &json!(true),
            vec!["credit B-20".into(), "credit B-21".into()]
        ),
        "{done}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_secret_stays_on_its_site_and_in_its_field() {
    let desk = Desk::new().await;
    desk.record();
    let stop = desk.replay("rename", "B-1");
    let id = &stop["run_id"];
    for more in [
        json!({"patch": {"target": {"label": "{{pin}}"}}}),
        json!({"patch": {"expect": "{{pin}}"}}),
        json!({"dismiss": {"role": "button", "label": "{{pin}}"}}),
    ] {
        let mut ask = json!({"run_id": id, "from": 5});
        ask.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        refused(&desk.run(ask), "secret");
    }
    let file = desk.dir.path().join("flows/credit.json");
    let mut flow = desk.flow();
    let good = flow.clone();
    flow["steps"][3]["target"]["label"] = json!("Pin code");
    std::fs::write(&file, flow.to_string()).unwrap();
    let stop = desk.replay("", "B-2");
    let ask =
        json!({"run_id": stop["run_id"], "from": 4, "patch": {"target": {"label": "Amount"}}});
    refused(&desk.run(ask), "secret");

    // Another port is another site: strict origin allowlisting blocks step 1 before loading the wrong port.
    let mut flow = good.clone();
    flow["origin"] = json!("http://127.0.0.1:1");
    std::fs::write(&file, flow.to_string()).unwrap();
    refused(&desk.replay("", "B-3"), "SWE_SECRET_127_0_0_1_1__PIN");
    std::env::set_var("SWE_SECRET_127_0_0_1_1__PIN", "804417");
    let stop = desk.replay("", "B-3");
    assert!(
        stop["stopped_at"] == 1 && stop["reason"].as_str().unwrap().contains("allowed_domains"),
        "{stop}"
    );

    // The page changes what was typed right after it was typed.
    std::fs::write(&file, good.to_string()).unwrap();
    let stop = desk.replay("clamp", "B-4");
    let at = stop["stopped_at"].as_u64().unwrap();
    assert!(
        at <= 5 && stop["reason"].as_str().unwrap().contains("Amount"),
        "{stop}"
    );
    assert_eq!(desk.writes(), Vec::<String>::new());
}
