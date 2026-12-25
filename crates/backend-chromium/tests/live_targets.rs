//! Ops addressed by `target` on real pages. Every page says in `#out` what was done to it.

use action_policy::{execute_batch, ActionOp, BatchHalt, SafetyPolicy};
use axum::{extract::State, response::Html, routing::get, Router};
use backend_chromium::{ChromiumBackend, Config, Pool};
use backend_trait::{EngineBackend, LeanLoaderPolicy};
use diff_engine::SettleDiffEngine;
use extractor::SemanticExtractor;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;

/// Serves `page` at `/` and `frame` at `/frame`. `/slow` takes a moment.
async fn serve(page: String, frame: String) -> u16 {
    let app = Router::new()
        .route(
            "/",
            get(|State(s): State<[String; 2]>| async move { Html(s[0].clone()) }),
        )
        .route(
            "/frame",
            get(|State(s): State<[String; 2]>| async move { Html(s[1].clone()) }),
        )
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(900)).await;
                "Net 30"
            }),
        )
        // The head of the answer comes at once and the body never ends.
        .route(
            "/endless",
            get(|| async {
                axum::body::Body::from_stream(futures_util::stream::pending::<
                    Result<Vec<u8>, std::io::Error>,
                >())
            }),
        )
        .with_state([page, frame]);
    let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await });
    port
}

/// Runs `ops` on the page and returns what `#out` says after them, and why they stopped if they did.
/// Deletions need an approval, which is given once. If the approved step is refused, it is repeated.
async fn outcome(pool: &Pool, body: &str, frame: &str, ops: &str) -> String {
    // `127.0.0.1` is another site than `localhost`, so Chrome gives it its own process.
    let other = serve(String::new(), format!("<!DOCTYPE html>{frame}")).await;
    let body = body.replace("CROSS", &format!("http://127.0.0.1:{other}/frame"));
    let page = format!("<!DOCTYPE html><title>t</title><p id=out>none</p>{body}");
    let port = serve(page, format!("<!DOCTYPE html>{frame}")).await;
    let mut backend = ChromiumBackend::open_tab(pool, None, LeanLoaderPolicy::default()).unwrap();
    backend
        .navigate(&format!("http://localhost:{port}/"))
        .unwrap();
    let mut extractor = SemanticExtractor::default();
    let mut diff_engine = SettleDiffEngine::default();
    let mut policy = SafetyPolicy {
        require_approval_for_deletions: true,
        ..Default::default()
    };
    let ops: Vec<ActionOp> = serde_json::from_str(ops).unwrap();
    let started = Instant::now();
    let mut run = |policy: &mut SafetyPolicy, token: Option<&str>| {
        execute_batch(
            &mut backend,
            &mut extractor,
            &mut diff_engine,
            policy,
            &ops,
            token,
            100,
        )
        .unwrap()
        .halt
    };
    let mut halt = run(&mut policy, None);
    if let Some(BatchHalt::ApprovalRequired { pending }) = &halt {
        let token = pending.token.clone();
        assert!(policy.approve_token(&token));
        halt = run(&mut policy, Some(&token));
        if let Some(BatchHalt::BackendError { .. }) = &halt {
            halt = run(&mut policy, Some(&token));
        }
    }
    // Chrome answers late or not at all, instead of within some milliseconds.
    if started.elapsed() > Duration::from_secs(4) {
        return format!("took {:?}, {halt:?}", started.elapsed());
    }
    let boxes = backend.layout_frame().unwrap().boxes;
    let is_out = |i: usize| boxes[i].id_attr.as_deref() == Some("out");
    let said = boxes.iter().filter(|b| b.parent.is_some_and(is_out));
    // The page of another site has an `#out` of its own.
    let said = said
        .map(|b| b.text.as_str())
        .rfind(|t| *t != "none")
        .unwrap_or("none");
    match halt {
        None => said.to_string(),
        Some(BatchHalt::TargetNotUnique { matches, .. }) => format!("{matches} matches, {said}"),
        Some(BatchHalt::TargetKeptChanging { .. }) => format!("kept changing, {said}"),
        Some(BatchHalt::ApprovalRequired { .. }) => format!("asks again, {said}"),
        Some(BatchHalt::BackendError { message }) if message.contains("not found in active") => {
            format!("gone, {said}")
        }
        Some(BatchHalt::BackendError { message }) => {
            // Leaves out the `#id` in front.
            let reason = message.split_once(": ").map_or(message.as_str(), |m| m.1);
            format!("{reason}, {said}")
        }
        Some(halt) => format!("{halt:?}, {said}"),
    }
}

/// `(name, page, target of a click or whole op or list of ops, what #out says)`
async fn check(cases: &[(&str, &str, &str, &str)]) {
    let tmp = tempfile::tempdir().unwrap();
    let pool = Pool::new(Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    });
    let mut wrong = Vec::new();
    for (name, page, op, want) in cases {
        let (page, frame) = page.split_once("@@FRAME@@").unwrap_or((page, ""));
        // `b(x)` is a button's way to say x.
        let js = "<script>const say = t => (window.out ?? parent.out).textContent = t</script>";
        let ops = if op.starts_with('[') {
            op.to_string()
        } else if op.contains("\"op\"") {
            format!("[{op}]")
        } else {
            format!("[{}]", click(op))
        };
        let got = outcome(&pool, &format!("{js}{page}"), &format!("{js}{frame}"), &ops).await;
        if got != *want {
            wrong.push(format!("{name}: want `{want}`, got `{got}`"));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

fn click(target: &str) -> String {
    format!("{{\"op\":\"click\",\"target\":{{{target}}}}}")
}

const SAVE: &str = r#""role":"button","label":"Save""#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn look_alikes_are_counted_wherever_they_are() {
    check(&[
        (
            "left of a page scrolled sideways",
            "<div style='width:2000px;display:flex;justify-content:space-between'><button onclick=say('left')>Save</button><button onclick=say('right')>Save</button></div><script>scrollTo(720,0)</script>",
            SAVE,
            "2 matches, none",
        ),
        (
            "above, where body is the scroller",
            "<style>html{height:100%;overflow:hidden}body{height:100%;overflow-y:auto}</style><button onclick=say('top')>Save</button><div style='height:3000px'></div><button onclick=say('end')>Save</button><script>onload=()=>document.body.scrollTop=9999</script>",
            SAVE,
            "2 matches, none",
        ),
        (
            "beside, in a frame that scrolls sideways",
            "<iframe src=/frame style='width:300px;height:200px'></iframe>@@FRAME@@<div style='width:2000px;display:flex;justify-content:space-between'><button onclick=say('left')>Save</button><button onclick=say('right')>Save</button></div>",
            SAVE,
            "2 matches, none",
        ),
        (
            "in a section Chrome has not laid out yet",
            "<style>section{content-visibility:auto;contain-intrinsic-size:800px;height:750px}</style><section><button onclick=say('s0')>Save</button></section><section></section><section></section><section></section><section></section><section></section><section></section><section></section><section><button onclick=say('s8')>Save</button></section>",
            SAVE,
            "2 matches, none",
        ),
        (
            "in a heading",
            "<h2>Plan <button onclick=say('plan')>Cancel</button></h2><p>x</p><button onclick=say('order')>Cancel</button>",
            r#""role":"button","label":"Cancel""#,
            "2 matches, none",
        ),
        (
            "in cards that are buttons",
            "<h1>Board</h1><button onclick=say('board')>Save</button><div role=button tabindex=0><h3>A</h3><button onclick=say('a')>Save</button></div><div role=button tabindex=0><h3>B</h3><button onclick=say('b')>Save</button></div>",
            SAVE,
            "3 matches, none",
        ),
        (
            "in cards that are links",
            "<button onclick=say('all')>Save</button><a href='#a' style='display:block'><h3>Chair</h3><button onclick=say('chair')>Save</button></a>",
            SAVE,
            "2 matches, none",
        ),
        (
            "with a name for screen readers only",
            "<style>.sr-only{position:absolute;width:1px;height:1px;margin:-1px;overflow:hidden;clip:rect(0,0,0,0);white-space:nowrap}</style><button onclick=say('kim')>Save</button><button onclick=say('lee')><span class=sr-only>Save</span><svg width=16 height=16><circle cx=8 cy=8 r=6 /></svg></button>",
            SAVE,
            "2 matches, none",
        ),
        (
            "but a button in a button is one",
            "<span role=button><button onclick=say('saved')>Save</button></span>",
            SAVE,
            "saved",
        ),
        (
            "a button in a link is that link",
            "<a href='#shop' onclick=say('opened')><button>Save</button></a>",
            r#""role":"link","label":"Save""#,
            "opened",
        ),
        (
            "a button in a link is no button",
            "<a href='#shop' onclick=say('opened')><button>Save</button></a>",
            SAVE,
            "0 matches, none",
        ),
        (
            "a button and a button in a link",
            "<a href='#shop' onclick=say('opened')><button>Save</button></a><button onclick=say('saved')>Save</button>",
            SAVE,
            "saved",
        ),
        (
            "but not one that is cut off for good",
            "<div style='height:300px;overflow-y:auto'><div style='height:900px'>x</div><div style='height:60px;overflow:hidden'><p style='height:200px'>Summary</p><button onclick=say('cut')>Save</button></div><button onclick=say('seen')>Save</button></div>",
            SAVE,
            "seen",
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn controls_and_headings_are_found_wherever_they_are() {
    let under = |heading: &str| format!(r#"{SAVE},"under":"{heading}""#);
    let page = "<header><h1>Files</h1></header><main><div><button onclick=say('all')>Save</button></div><section><h2>Recent</h2><p>None</p><button onclick=say('recent')>Save</button></section></main><footer><h2>Company</h2><a href=/jobs>Jobs</a></footer>";
    // Bootstrap: `.card-header` and `.card-body`.
    let card = |name: &str, items: &str| {
        format!("<div><div><h2>{name}</h2></div><div><button onclick=say('all-of-{name}')>Save</button>{items}</div></div>")
    };
    let item = |name: &str| format!("<div><h3>{name}</h3><button>Open</button></div>");
    let cards = card("June", &item("Lamp")) + &card("July", &(item("Desk") + &item("Chair")));
    check(&[
        ("toolbar above the only section", page, &under("Files"), "all"),
        ("in the only section", page, &under("Recent"), "recent"),
        ("under the title of its card", &cards, &under("June"), "all-of-June"),
        ("above the only item of its card", &cards, &under("Lamp"), "0 matches, none"),
        (
            "far right in a frame",
            "<iframe src=/frame style='width:300px;height:200px'></iframe>@@FRAME@@<div style='width:2000px;display:flex;justify-content:space-between'><button>Save</button><button onclick=say('published')>Publish</button></div>",
            r#""role":"button","label":"Publish""#,
            "published",
        ),
        (
            "in a frame whose body has been scrolled past",
            "<iframe id=f src=/frame style='width:600px;height:400px'></iframe><script>f.onload=()=>f.contentWindow.scrollTo(0,9999)</script>@@FRAME@@<style>html,body{height:100%;margin:0}</style><div style='height:1300px'>Terms</div><button onclick=say('paid')>Pay now</button>",
            r#""role":"button","label":"Pay now""#,
            "paid",
        ),
        (
            "in a section Chrome has not laid out yet",
            "<style>section{content-visibility:auto;contain-intrinsic-size:800px;height:750px}</style><section><h2>S0</h2><button onclick=say('s0')>Save</button></section><section></section><section></section><section></section><section></section><section></section><section></section><section></section><section><h2>S8</h2><button onclick=say('s8')>Save</button></section>",
            r#""role":"button","label":"Save","under":"S8""#,
            "s8",
        ),
        (
            "heading above, where body is the scroller",
            "<style>html{height:100%;overflow:hidden}body{height:100%;overflow-y:auto}</style><h2>Profile</h2><div style='height:3000px'></div><button onclick=say('saved')>Save</button>",
            r#""role":"button","label":"Save","under":"Profile""#,
            "saved",
        ),
        (
            "accordion heading",
            "<h2><button onclick=say('billing')>Billing</button></h2>",
            r#""role":"button","label":"Billing""#,
            "billing",
        ),
        (
            "result title",
            "<h3><a href='#x' onclick=say('first')>First result</a></h3>",
            r#""role":"link","label":"First result""#,
            "first",
        ),
        (
            "under a heading inside a link",
            "<a href='#a'><h3>Chair</h3></a><button onclick=say('chair')>Add</button><a href='#b'><h3>Desk</h3></a><button onclick=say('desk')>Add</button>",
            r#""role":"button","label":"Add","under":"Desk""#,
            "desk",
        ),
        (
            "above the heading of its card",
            "<ul><li><button onclick=say('ann')>Remove</button><h3>Ann</h3></li><li><button onclick=say('kim')>Remove</button><h3>Kim</h3></li><li><button onclick=say('lee')>Remove</button><h3>Lee</h3></li></ul>",
            r#""role":"button","label":"Remove","under":"Kim""#,
            "kim",
        ),
        (
            "above the heading of the first card",
            "<h1>Team</h1><ul><li><button onclick=say('ann')>Remove</button><h3>Ann</h3></li><li><button onclick=say('kim')>Remove</button><h3>Kim</h3></li></ul>",
            r#""role":"button","label":"Remove","under":"Ann""#,
            "ann",
        ),
        (
            "after the last field of a section",
            "<form><h2>Profile</h2><input><button type=button onclick=say('profile')>Save</button><h2>Billing</h2><input><button type=button onclick=say('billing')>Save</button></form>",
            r#""role":"button","label":"Save","under":"Profile""#,
            "profile",
        ),
        (
            "half cut off at the end of its scroller",
            "<div style='margin-top:50px;height:200px;overflow-y:auto'><div style='height:190px'>x</div><button style='display:block;height:40px' onclick=say('saved')>Save</button><div style='height:900px'></div></div><div style='height:200px'>below</div>",
            SAVE,
            "saved",
        ),
        (
            "under a sticky table header",
            "<style>th{position:sticky;top:0;height:60px;background:#fff;z-index:2}td{height:40px;padding:0}</style><table><tr><th>Invoice</th><th></th></tr><script>for(let i=0;i<100;i++)document.write(`<tr><td>INV-${i}</td><td><button onclick=say('INV-${i}')>Credit</button></td></tr>`)</script></table><script>onload=()=>{const r=document.querySelectorAll('tr')[24].getBoundingClientRect();scrollTo(0,r.top)}</script>",
            r#""role":"button","label":"Credit","row":{"Invoice":"INV-23"}"#,
            "INV-23",
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rows_are_read_the_way_the_table_shows_them() {
    let credit = |row: &str| format!(r#""role":"button","label":"Credit","row":{{{row}}}"#);
    let (inv2, inv1, nuts) = (
        credit(r#""Invoice":"INV-2""#),
        credit(r#""Invoice":"INV-1""#),
        credit(r#""Invoice":"INV-1","Item":"Nuts""#),
    );
    let two_sections = "<table><tr><th>Invoice</th><th>Supplier</th><th></th></tr><tr><td>7</td><td>Acme</td><td><button onclick=say('invoice7')>Credit</button></td></tr><tr><th>Note</th><th>Supplier</th><th></th></tr><tr><td>9</td><td>Acme</td><td><button onclick=say('note9')>Credit</button></td></tr></table>";
    let sticky = "<style>table{width:900px;table-layout:fixed;border-spacing:0}td:first-child,th:first-child{position:sticky;left:0;background:#fff;z-index:1;width:200px}td:nth-child(2),th:nth-child(2){width:90px}</style><div id=box style='width:640px;overflow-x:auto'><table><tr><th>From</th><th>To</th><th>Note</th><th></th></tr><tr><td>A</td><td>B</td><td>x</td><td><button onclick=say('A-B')>Credit</button></td></tr><tr><td>C</td><td>D</td><td>x</td><td><button onclick=say('C-D')>Credit</button></td></tr></table></div><script>onload=()=>box.scrollLeft=150</script>";
    let rowspan = "<table><tr><th>Invoice</th><th>Item</th><th></th></tr><tr><td rowspan=2>INV-1</td><td>Bolts</td><td><button onclick=say('bolts')>Credit</button></td></tr><tr><td>Nuts</td><td><button onclick=say('nuts')>Credit</button></td></tr></table>";
    let grid = |name: &str, id: &str| {
        format!("<div role=treegrid><div role=row><span role=columnheader>{name}</span><span role=columnheader>Act</span></div><div role=row><span role=gridcell>{id}</span><span role=gridcell><button onclick=say('{name}{id}')>Credit</button></span></div></div>")
    };
    let grids = grid("Order", "41") + &grid("Customer", "42");
    let wide = "<table><thead><tr><th>Invoice</th><th>Supplier</th><th colspan=2>Actions</th></tr></thead><tbody><tr><td>7</td><td>Acme</td><td><button>Edit</button></td><td><button onclick=say('invoice7')>Credit</button></td></tr><tr><th>Note</th><th>Supplier</th><th colspan=2>Actions</th></tr><tr><td>9</td><td>Acme</td><td><button>Edit</button></td><td><button onclick=say('note9')>Credit</button></td></tr></tbody></table>";
    let tall = |key: &str, id: &str| {
        format!("<tr><th rowspan=2>{key}</th><th colspan=2>Sum</th><th rowspan=2></th></tr><tr><th>Net</th><th>Gross</th></tr><tr><td>{id}</td><td>1</td><td>2</td><td><button onclick=say('{key}{id}')>Credit</button></td></tr>")
    };
    let tall = format!(
        "<table>{}{}</table>",
        tall("Invoice", "7"),
        tall("Note", "9")
    );
    let user = |name: &str| {
        format!("<tr><td><input type=checkbox aria-label='Select {name}'></td><td>{name}</td><td><button onclick=say('{name}')>Credit</button></td></tr>")
    };
    let users = format!("<table><thead><tr><th colspan=2>User</th><th></th></tr></thead><tbody>{}{}</tbody></table>", user("Ann"), user("Kim"));
    check(&[
        ("wide header of another section", wide, &credit(r#""Invoice":"9""#), "0 matches, none"),
        ("wide header of the same section", wide, &credit(r#""Note":"9""#), "note9"),
        ("header of another section, two lines", &tall, &credit(r#""Invoice":"9""#), "0 matches, none"),
        ("header of the same section, two lines", &tall, &credit(r#""Note":"9""#), "Note9"),
        ("header over a checkbox and the name", &users, &credit(r#""User":"Kim""#), "Kim"),
        (
            "wide table",
            "<table style='min-width:1600px'><tr><th>Invoice</th><th style='width:1400px'>Notes</th><th></th></tr><tr><td>INV-1</td><td>x</td><td><button onclick=say('INV-1')>Credit</button></td></tr><tr><td>INV-2</td><td>x</td><td><button onclick=say('INV-2')>Credit</button></td></tr></table>",
            &inv2,
            "INV-2",
        ),
        ("header of another section", two_sections, &credit(r#""Invoice":"9""#), "0 matches, none"),
        ("header of the same section", two_sections, &credit(r#""Note":"9""#), "note9"),
        ("header of another grid", &grids, &credit(r#""Order":"42""#), "0 matches, none"),
        ("header of the same grid", &grids, &credit(r#""Customer":"42""#), "Customer42"),
        ("column under a sticky one", sticky, &credit(r#""To":"C""#), "0 matches, none"),
        ("sticky column", sticky, &credit(r#""From":"C""#), "C-D"),
        ("rowspan", rowspan, &inv1, "2 matches, none"),
        ("rowspan and item", rowspan, &nuts, "nuts"),
        (
            "rowspan in the middle, header not exactly over the rows",
            "<table><thead style='position:relative;left:5px'><tr><th>Invoice</th><th>Supplier</th><th></th></tr></thead><tr><td>INV-1</td><td rowspan=2>Acme</td><td><button onclick=say('INV-1')>Credit</button></td></tr><tr><td>INV-2</td><td><button onclick=say('INV-2')>Credit</button></td></tr></table>",
            r#""role":"button","label":"Credit","row":{"Invoice":"INV-2","Supplier":"Acme"}"#,
            "INV-2",
        ),
        (
            "group rows",
            "<table><tr><th>Invoice</th><th>Supplier</th><th></th></tr><tr><th colspan=3>Overdue</th></tr><tr><td>INV-1</td><td>Acme</td><td><button onclick=say('INV-1')>Credit</button></td></tr><tr><th colspan=3>Paid</th></tr><tr><td>INV-2</td><td>Acme</td><td><button onclick=say('INV-2')>Credit</button></td></tr></table>",
            &inv2,
            "INV-2",
        ),
        (
            "empty td in the header",
            "<table><thead><tr><th>Invoice</th><th>Supplier</th><td></td></tr></thead><tr><td>INV-2</td><td>Acme</td><td><button onclick=say('INV-2')>Credit</button></td></tr></table>",
            &inv2,
            "INV-2",
        ),
        (
            "value in a label",
            "<table><tr><th>Invoice</th><th></th></tr><tr><td><label><input type=checkbox> INV-2</label></td><td><button onclick=say('INV-2')>Credit</button></td></tr></table>",
            &inv2,
            "INV-2",
        ),
        (
            "value in a label for another cell",
            "<table><tr><th></th><th>Invoice</th><th></th></tr><tr><td><input id=c type=checkbox></td><td><label for=c>INV-2</label></td><td><button onclick=say('INV-2')>Credit</button></td></tr></table>",
            &inv2,
            "INV-2",
        ),
        (
            "value in a button",
            "<table><tr><th>Invoice</th><th></th></tr><tr><td><button>INV-2</button></td><td><button onclick=say('INV-2')>Credit</button></td></tr></table>",
            &inv2,
            "INV-2",
        ),
        (
            "row header with a button",
            "<table><tr><th>Invoice</th><th></th></tr><tr><th scope=row>INV-2 <button>Copy</button></th><td><button onclick=say('INV-2')>Credit</button></td></tr></table>",
            &inv2,
            "INV-2",
        ),
        (
            "value in a linked heading",
            "<table><tr><th>Invoice</th><th></th></tr><tr><td><h3><a href='#x'>INV-2</a></h3></td><td><button onclick=say('INV-2')>Credit</button></td></tr></table>",
            &inv2,
            "INV-2",
        ),
        (
            "value made of two texts",
            "<table><tr><th>Invoice</th><th></th></tr><tr><td id=c></td><td><button onclick=say('INV-2')>Credit</button></td></tr></table><script>c.append('INV-','2')</script>",
            &inv2,
            "INV-2",
        ),
        (
            "buttons in a table of their own",
            "<table><tr><th>Invoice</th><th></th></tr><tr><td>INV-1</td><td><table><tr><td><button onclick=say('INV-1')>Credit</button></td></tr></table></td></tr><tr><td>INV-2</td><td><table><tr><td><button onclick=say('INV-2')>Credit</button></td></tr></table></td></tr></table>",
            &inv2,
            "INV-2",
        ),
        (
            "rows without a box",
            "<style>[role=table]{display:grid;grid-template-columns:200px 200px}[role=row]{display:contents}</style><div role=table><div role=row><span role=columnheader>Invoice</span><span role=columnheader></span></div><div role=row><span role=cell>INV-1</span><span role=cell><button onclick=say('INV-1')>Credit</button></span></div><div role=row><span role=cell>INV-2</span><span role=cell><button onclick=say('INV-2')>Credit</button></span></div></div>",
            &inv2,
            "INV-2",
        ),
    ])
    .await;
}

/// Draws a table the way grid libraries do: each cell has a place of its own, and pinned columns
/// are a part of their own. A line is its number and its cells. A cell is its HTML, or its column
/// and its HTML if the page has the cells in another order.
const GRID: &str = "<script>
const cells = (kind, all) => all.map((c, i) => Array.isArray(c) ? c : [i, c]).map(([x, html]) => `<div role=${kind} style='position:absolute;left:${x * 100}px;width:100px;height:40px'>${html}</div>`).join('');
const line = (y, kind, all) => `<div role=row style='position:absolute;width:100%;height:40px;transform:translateY(${y * 40}px)'>${cells(kind, all)}</div>`;
const part = (width, head, lines) => `<div role=rowgroup style='position:relative;width:${width}px;height:200px'>${line(0, 'columnheader', head)}${lines.map(([y, ...all]) => line(y, 'gridcell', all)).join('')}</div>`;
const grid = (...parts) => document.write(`<div role=grid style='display:flex'>${parts.join('')}</div>`);
const b = t => `<button onclick=\"say('${t}')\">Credit</button>`;
</script>";

/// Tables as component libraries lay them out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rows_of_grids_and_scrolled_tables_are_read_as_they_look() {
    let credit = |row: &str| format!(r#""role":"button","label":"Credit","row":{{{row}}}"#);
    let grid = |parts: &str| format!("{GRID}<script>grid({parts})</script>");
    let row = |cells: &[&str], says: &str| {
        let cells: String = cells.iter().map(|c| format!("<td>{c}</td>")).collect();
        format!("<tr>{cells}<td><button onclick=say('{says}')>Credit</button></td></tr>")
    };
    let head = "<tr><th>Invoice</th><th>Supplier</th><th></th></tr>";
    let two = [
        row(&["INV-1", "Acme"], "INV-1"),
        row(&["INV-2", "Bolt"], "INV-2"),
    ]
    .concat();
    let acme = credit(r#""Supplier":"Acme""#);
    let inv2 = credit(r#""Invoice":"INV-2""#);
    let nuts = credit(r#""Item":"Nuts""#);
    // AG Grid: a pinned column lies exactly over another one, which is scrolled under it.
    let pinned = format!("{GRID}<style>[role=rowgroup]{{flex:none}}</style><script>
        const names = ['Ann', 'Kim', 'Lee'], others = ['Kim', 'Lee', 'Ann'];
        const side = (id, x, html) => `<div style='width:${{x}}px;overflow:hidden;flex:none' id=${{id}}>${{html}}</div>`;
        const group = (head, lines, w) => `<div role=rowgroup style='position:relative;width:${{w}}px;height:${{lines.length ? 160 : 40}}px'>${{head.length ? line(0, 'columnheader', head) : ''}}${{lines.map((l, i) => line(i, 'gridcell', l)).join('')}}</div>`;
        const both = (...parts) => `<div style='display:flex'>${{parts.join('')}}</div>`;
        document.write(`<div role=grid style='width:300px'>` + both(side('', 100, group(['Owner'], [], 100)), side('hc', 200, group(['Reviewer', 'Task', 'State', 'Time'], [], 400))) + both(side('', 100, group([], names.map(n => [n]), 100)), `<div id=box style='width:200px;overflow-x:auto;flex:none'>${{group([], names.map((n, i) => [others[i], b(n), 'Open', '2 h']), 400)}}</div>`) + '</div>');
        box.onscroll = () => hc.scrollLeft = box.scrollLeft; onload = () => box.scrollLeft = 100;
        </script>");
    let owner = credit(r#""Owner":"Kim""#);
    // Ant Design with `scroll={{ x, y }}` and `fixed`: the first row only measures.
    let line = |kind: &str, all: [&str; 4]| {
        let fixed = ["left", "", "", "right"];
        let cell = |k: usize| {
            format!(
                "<{kind} style='height:40px;background:#fff;{}'>{}</{kind}>",
                if fixed[k].is_empty() {
                    String::new()
                } else {
                    format!("position:sticky;{}:0", fixed[k])
                },
                all[k]
            )
        };
        format!("<tr>{}</tr>", (0..4).map(cell).collect::<String>())
    };
    let columns = "<table style='table-layout:fixed;width:800px;border-spacing:0'>";
    let flat = "style='padding:0;border:0;height:0'";
    let measure = format!("<tr aria-hidden=true style='height:0;font-size:0'><td {flat}><div style='height:0;overflow:hidden'>&nbsp;</div></td><td {flat}></td><td {flat}></td><td {flat}></td></tr>");
    let ant = format!("<div style='width:500px'><div style='overflow:hidden' id=h>{columns}<thead>{}</thead></table></div><div style='overflow:auto;max-height:200px' onscroll='h.scrollLeft=this.scrollLeft'>{columns}<tbody>{measure}{}{}</tbody></table></div></div>",
        line("th", ["Name", "City", "Phone", ""]),
        line("td", ["Ann", "Paris", "1", "<button onclick=say('Ann')>Credit</button>"]),
        line("td", ["Kim", "", "2", "<button onclick=say('Kim')>Credit</button>"]));
    let tasks = |second: &str, foot: &str| {
        format!("<table><thead><tr><th>Task</th><th>Assignee</th><th></th></tr></thead><tbody>{}{}</tbody>{foot}</table>", row(&["1", "Ann"], "1"), row(&["2", second], "2"))
    };
    // MUI `<Select>`.
    let mui = "<div><div tabindex=0 role=combobox aria-expanded=false aria-haspopup=listbox>Kim</div><input aria-hidden=true tabindex=-1 value=kim style='opacity:0;position:absolute;width:10px;pointer-events:none'></div>";
    let icon = "<span role=img aria-label=Paid title=Paid><svg width=16 height=16><circle cx=8 cy=8 r=6 /></svg></span>";
    let nobody = credit(r#""Assignee":"""#);
    // AG Grid with floating filters, and none for the second column.
    let filters = format!("{GRID}<div role=grid style='width:400px'><div role=rowgroup style='position:relative;height:80px'><script>document.write(line(0, 'columnheader', ['Task', 'Assignee', '']) + line(1, 'gridcell', ['<input aria-label=\"Task Filter Input\" style=\"width:40px\"><button aria-label=\"Open Filter Menu\">v</button>', '', '']))</script></div><div role=rowgroup style='position:relative;height:120px'><script>document.write(line(0, 'gridcell', ['1', 'Ann', b(1)]) + line(1, 'gridcell', ['2', '', b(2)]))</script></div></div>");
    // AG Grid with column groups: a header without a group reaches up into the line above.
    let groups = "<style>.r{position:relative;height:40px}.r>*{position:absolute;top:0;height:40px;width:100px}.f{display:flex}.g{flex:none}.r>.t{top:-40px;height:80px}</style><div role=grid><script>
        const row = (kind, all) => `<div role=row class=r>${all.map(([x, t, w, c]) => `<div role=${kind} class='${c || ''}' style='left:${x}px;width:${w || 100}px'>${t}</div>`).join('')}</div>`;
        const part = (w, rows) => `<div role=rowgroup class=g style=width:${w}px>${rows}</div>`;
        const H = 'columnheader', C = 'gridcell', names = ['Kim', 'Ann'], medals = [[3, 1, 0, 4], [1, 0, 1, 2]];
        document.write(`<div class=f>${part(200, row(H, [[0, ''], [100, '']]) + row(H, [[0, '', 100, 't'], [100, 'Athlete', 100, 't']]))}${part(400, row(H, [[0, 'Medals', 300], [300, 'All']]) + row(H, [[0, 'Gold'], [100, 'Silver'], [200, 'Bronze'], [300, 'Total']]))}</div>`);
        document.write(`<div class=f>${part(200, names.map(n => row(C, [[0, `<button onclick=say('${n}')>Credit</button>`], [100, n]])).join(''))}${part(400, medals.map(m => row(C, m.map((v, i) => [i * 100, v]))).join(''))}</div>`);
        </script></div>";
    // Which of the two columns came first was up to chance.
    check(
        &[(
            "pinned column exactly over another",
            &pinned[..],
            &owner[..],
            "Kim",
        ); 5],
    )
    .await;
    check(&[
        ("fixed header and columns", &ant, &credit(r#""Name":"Kim""#), "Kim"),
        ("empty cell, with a row that only measures", &ant, &credit(r#""City":"""#), "Kim"),
        ("empty cell, with an empty foot", &tasks("", "<tfoot><tr><td></td><td></td><td></td></tr></tfoot>"), &nobody, "2"),
        ("empty cell, with a row of filters", &filters, &nobody, "2"),
        ("a list is not empty", &tasks(mui, ""), &nobody, "0 matches, none"),
        ("an icon with a name is not empty", &tasks(icon, ""), &nobody, "0 matches, none"),
        ("column alone in its group", groups, &credit(r#""Total":"2""#), "Ann"),
        ("pinned column beside groups", groups, &credit(r#""Athlete":"Ann""#), "Ann"),
        ("no column by the name of its group", groups, &credit(r#""Medals":"1""#), "0 matches, none"),
        (
            "lines in another order than on screen",
            &grid("part(300,['Invoice','Assignee',''],[[2,'INV-2','Lee',b('INV-2')],[3,'INV-3','Kim',''],[1,'INV-1','',b('INV-1')]])"),
            &credit(r#""Assignee":"Kim""#),
            "0 matches, none",
        ),
        (
            "columns in another order than their headers",
            &grid("part(300,['Buyer','Seller',''],[[1,[1,'Bob'],[0,'Ann'],b('Ann to Bob')],[2,[1,'Kim'],[0,'Lee'],b('Lee to Kim')],[3,[1,'Lee'],[0,'Kim'],b('Kim to Lee')]])"),
            &credit(r#""Seller":"Kim""#),
            "Lee to Kim",
        ),
        (
            "pinned column",
            &grid("part(100,['Name'],[[1,'Ann'],[2,'Kim']]),part(200,['Team',''],[[1,'Red',b('Ann')],[2,'Red',b('Kim')]])"),
            &credit(r#""Name":"Kim""#),
            "Kim",
        ),
        (
            "pinned column, header exactly over a row",
            &grid("part(100,['Name'],[[0,'Ann'],[1,'Kim']]),part(200,['Team',''],[[0,'Red',b('Ann')],[1,'Red',b('Kim')]])"),
            &credit(r#""Name":"Kim","Team":"Red""#),
            "Kim",
        ),
        (
            "as many pinned columns as others",
            &grid("part(200,['Buyer','Menu'],[[1,'Ann',b('Ann to Bob')],[2,'Kim',b('Kim to Lee')],[3,'Lee',b('Lee to Kim')]]),part(200,['Seller','Amount'],[[1,'Bob','10'],[2,'Lee','20'],[3,'Kim','30']])"),
            &credit(r#""Seller":"Kim""#),
            "Lee to Kim",
        ),
        (
            "group row that stays while others scroll",
            &format!("<style>td{{height:40px;padding:0;width:200px}}.g td{{position:sticky;top:0;background:#eee}}</style><div id=box style='height:120px;overflow-y:auto'><table>{head}<tr class=g><td colspan=3>June</td></tr>{two}{}{}</table></div><script>onload=()=>box.scrollTop=130</script>", row(&["INV-3", "Cole"], "INV-3"), row(&["INV-4", "Acme"], "INV-4")),
            &acme,
            "2 matches, none",
        ),
        (
            "header that stays below rows that are scrolled out of sight",
            &format!("<style>table{{border-spacing:0}}td,th{{height:40px;padding:0;width:200px}}thead{{position:sticky;top:0;background:#eee}}</style><div id=box style='height:160px;overflow-y:auto'><table><thead>{head}</thead>{}{}{}{}</table></div><script>onload=()=>box.scrollTop=80</script>", row(&["INV-1", "Acme"], "INV-1"), row(&["INV-2", "Bolt"], "INV-2"), row(&["INV-3", "Cole"], "INV-3"), row(&["INV-4", "Dahl"], "INV-4").repeat(3)),
            &acme,
            "INV-1",
        ),
        (
            "header that stays exactly over a row",
            &format!("<style>table{{border-spacing:0}}td,th{{height:40px;padding:0;width:200px}}thead{{position:sticky;top:0;background:#eee}}</style><div id=box style='height:160px;overflow-y:auto'><table><thead>{head}</thead>{two}{}{}</table></div><script>onload=()=>box.scrollTop=40</script>", row(&["INV-3", "Cole"], "INV-3"), row(&["INV-4", "Acme"], "INV-4")),
            &acme,
            "2 matches, none",
        ),
        (
            "column that stays, header over two others",
            "<style>table{width:900px;table-layout:fixed;border-spacing:0}td:first-child,th:first-child{position:sticky;left:0;background:#fff;z-index:1;width:200px}td:nth-child(2),th:nth-child(2){width:90px}</style><div id=box style='width:640px;overflow-x:auto'><table><tr><th>From</th><th>To</th><th>Note</th><th colspan=2>Act</th></tr><tr><td>A</td><td>B</td><td>x</td><td>e</td><td><button onclick=say('A-B')>Credit</button></td></tr><tr><td>C</td><td>D</td><td>x</td><td>e</td><td><button onclick=say('C-D')>Credit</button></td></tr></table></div><script>onload=()=>box.scrollLeft=150</script>",
            &credit(r#""To":"C""#),
            "0 matches, none",
        ),
        (
            "subtotals that look like a header",
            &format!("<table><thead><tr><th>Invoice</th><th>Supplier</th><th>Amount</th><th></th></tr></thead>{}<tr><th colspan=2>Subtotal June</th><th>10</th><th></th></tr>{}</table>", row(&["INV-1", "Acme", "10"], "INV-1"), row(&["INV-2", "Acme", "7"], "INV-2")),
            &acme,
            "2 matches, none",
        ),
        (
            "filter button beside the name of a column",
            &format!("<table><tr><th>Invoice <button aria-label=Filter>v</button></th><th>Supplier</th><th></th></tr>{two}</table>"),
            &inv2,
            "INV-2",
        ),
        (
            "row of filters under the names",
            &format!("<table><thead>{head}<tr><th><input placeholder=Search value=INV></th><th><button>All</button></th><th><button>Clear</button></th></tr></thead>{two}</table>"),
            &credit(r#""Invoice":"INV-2","Supplier":"Bolt""#),
            "INV-2",
        ),
        (
            "search field that holds what the row says",
            &format!("<table>{head}<tr><td><input value=INV-2></td><td><input></td><td></td></tr>{two}</table>"),
            &inv2,
            "INV-2",
        ),
        (
            "group rows and no names",
            &format!("<table><tr><th colspan=3>June</th></tr>{two}</table>"),
            &credit(r#""1":"INV-2""#),
            "INV-2",
        ),
        (
            "section with fewer columns",
            &format!("<table>{head}{two}<tr><th>Payment</th><th></th></tr>{}</table>", row(&["P-1"], "P-1")),
            &credit(r#""Payment":"P-1""#),
            "P-1",
        ),
        (
            "header in a table of its own",
            &format!("<style>table{{table-layout:fixed;width:400px}}</style><div><table>{head}</table></div><div style='height:50px;overflow-y:auto'><table>{two}</table></div>"),
            &inv2,
            "INV-2",
        ),
        (
            // The first click scrolls sideways, and the page moves the header along by script.
            "header that a script moves",
            "<style>[role=row]{display:flex;width:900px}[role=row]>*{flex:none;width:200px}[role=row]>:nth-child(2){width:500px}</style><div role=grid style='width:300px'><div style='overflow:hidden'><div role=row id=head><div role=columnheader>Invoice</div><div role=columnheader>Notes</div><div role=columnheader></div></div></div><div id=box style='overflow:auto'><div role=row><div role=gridcell>INV-1</div><div role=gridcell>x</div><div role=gridcell><button onclick=say('INV-1')>Credit</button></div></div><div role=row><div role=gridcell>INV-2</div><div role=gridcell>x</div><div role=gridcell><button onclick=say('INV-2')>Credit</button></div></div></div></div><script>box.onscroll=()=>head.style.transform=`translateX(${-box.scrollLeft}px)`</script>",
            &format!("[{0},{0}]", click(&inv2)),
            "INV-2",
        ),
        (
            "row that is a checkbox",
            &format!("<table>{head}{two}</table>").replace("<tr><td>", "<tr role=checkbox aria-checked=false><td>"),
            &inv2,
            "INV-2",
        ),
        (
            "row that is a button",
            &format!("<table>{head}{two}</table>").replace("<tr><td>", "<tr role=button tabindex=0><td>"),
            &inv2,
            "INV-2",
        ),
        (
            // Chrome says of all rows in it that they are where the section is.
            "each row in a part of its own, in a section not laid out yet",
            &format!("<style>section{{content-visibility:auto;contain-intrinsic-size:800px;height:750px}}</style><section><table>{head}{two}</table></section><section></section><section></section><section></section><section></section><section></section><section><table><thead>{head}</thead><tbody>{}</tbody><tbody>{}</tbody></table></section>", row(&["INV-8", "Acme"], "INV-8"), row(&["INV-9", "Cole"], "INV-9")),
            &acme,
            "2 matches, none",
        ),
        (
            "value in a list",
            &format!("<table>{head}{}{}</table>", row(&["INV-1", "<select><option>Bolt<option selected>Acme</select>"], "INV-1"), row(&["INV-2", "Acme"], "INV-2")),
            &acme,
            "2 matches, none",
        ),
        (
            "value in a field",
            &format!("<table>{head}{}{}</table>", row(&["INV-1", "<input value=Acme>"], "INV-1"), row(&["INV-2", "Acme"], "INV-2")),
            &acme,
            "2 matches, none",
        ),
        (
            "nothing but fields",
            &format!("<table><tr><th>Item</th><th></th></tr>{}{}</table>", row(&["<input value=Bolts>"], "bolts"), row(&["<input value=Nuts>"], "nuts")),
            &nuts,
            "nuts",
        ),
        (
            "fields that get other values as the mouse arrives",
            "<table><tr><th>Item</th><th></th></tr><tr><td><input id=f1 value=Bolts></td><td><button onclick=say('first='+f1.value)>Credit</button></td></tr><tr><td><input id=f2 value=Nuts></td><td><button onclick=say('second='+f2.value)>Credit</button></td></tr></table><script>addEventListener('mousemove',()=>{f1.value='Nuts';f2.value='Bolts'},{once:true})</script>",
            &nuts,
            "first=Nuts",
        ),
        (
            "lists that get another choice as the mouse arrives",
            "<table><tr><th>Item</th><th></th></tr><tr><td><select id=f1><option>Bolts<option>Nuts</select></td><td><button onclick=say('first='+f1.value)>Credit</button></td></tr><tr><td><select id=f2><option>Nuts<option>Bolts</select></td><td><button onclick=say('second='+f2.value)>Credit</button></td></tr></table><script>addEventListener('mousemove',()=>{f1.selectedIndex=1;f2.selectedIndex=1},{once:true})</script>",
            &nuts,
            "first=Nuts",
        ),
    ])
    .await;
}

/// What the page map says of a page.
async fn labels(pool: &Pool, page: &str) -> Vec<String> {
    let (page, frame) = page.split_once("@@FRAME@@").unwrap_or((page, ""));
    let other = serve(String::new(), format!("<!DOCTYPE html>{frame}")).await;
    let page = page.replace("CROSS", &format!("http://127.0.0.1:{other}/frame"));
    let port = serve(format!("<!DOCTYPE html>{page}"), String::new()).await;
    let mut backend = ChromiumBackend::open_tab(pool, None, LeanLoaderPolicy::default()).unwrap();
    let url = format!("http://localhost:{port}/");
    backend.navigate(&url).unwrap();
    let raw = backend.layout_frame().unwrap();
    let frame = SemanticExtractor::default().extract(&raw, 0);
    let labels = frame.nodes.into_iter().map(|n| n.label);
    labels.filter(|label| !label.is_empty()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_map_shows_what_is_drawn() {
    let tmp = tempfile::tempdir().unwrap();
    let pool = Pool::new(Config {
        data_dir: tmp.path().to_path_buf(),
        ..Default::default()
    });
    let panel = |style: &str, name: &str| {
        format!("<section style='content-visibility:auto;padding:20px'><div style='{style}'><h3>Plan {name}</h3><button>Cancel {name}</button></div></section>")
    };
    let panels = panel("", "A") + &panel("display:none", "B") + &panel("display:none", "C");
    assert_eq!(labels(&pool, &panels).await, ["Plan A", "Cancel A"]);

    let row = "<div role=row style='display:contents'><span role=cell>INV-1</span><span role=cell><button>Edit</button></span></div>";
    let table =
        format!("<div role=table style='display:grid;color:#6b7280;opacity:.3'>{row}</div>");
    assert_eq!(labels(&pool, &table).await, ["INV-1", "Edit"]);

    // Chrome does not say what is behind a frame of another site.
    let direct = "<iframe src=CROSS></iframe>";
    let nested = "<iframe srcdoc='<iframe src=CROSS></iframe>'></iframe>";
    let dark = "linear-gradient(#141e30,#243b55)";
    let mut wrong = Vec::new();
    for (name, behind, frame, color, is_seen) in [
        ("white on white", "#fff", direct, "#fff", false),
        ("dark on dark", "#111", direct, "#111", false),
        ("dark on dark, nested", "#111", nested, "#111", false),
        ("white on dark, nested", "#111", nested, "#fff", true),
        ("white on a dark gradient", dark, direct, "#fff", true),
        (
            "black on a light gradient",
            "linear-gradient(#fff,#eee)",
            direct,
            "#000",
            true,
        ),
    ] {
        let page = format!("<div style='background:{behind}'>{frame}</div>@@FRAME@@<p style='color:{color}'>Words</p>");
        let got = labels(&pool, &page).await;
        if got.contains(&"Words".to_string()) != is_seen {
            wrong.push(format!("{name}: {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Each of these is one plain, visible control, so nothing may keep it from being used.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_kind_of_visible_control_can_be_clicked() {
    let accept = r#"{"op":"check","checked":true,"target":{"role":"input","label":"Accept"}}"#;
    let cover = "<style>label{position:relative;padding-left:30px}input,span{position:absolute;left:0;top:0;width:20px;height:20px;margin:0}span{border:1px solid}</style>";
    let cover = format!(
        "{cover}<label><input type=checkbox onchange=say(this.checked)><span></span>Accept</label>"
    );
    let slotted = |button: &str, light: &str| {
        format!("<my-b><template shadowrootmode=open>{button}</template>{light}</my-b><script>document.querySelector('my-b').shadowRoot.querySelector('button').onclick=()=>say('saved')</script>")
    };
    check(&[
        (
            "icon from a font",
            "<style>i::before{content:'\\2716';font-size:24px}</style><button aria-label=Save onclick=say('saved')><i></i></button>",
            SAVE,
            "saved",
        ),
        (
            "link stretched over its card",
            "<style>div{position:relative;width:300px;height:200px}a::after{content:'';position:absolute;inset:0}</style><div><a href='#x' onclick=say('opened')>Open</a></div>",
            r#""role":"link","label":"Open""#,
            "opened",
        ),
        (
            "link over two lines",
            "<div style='width:300px;font:16px monospace'>xxxxxxxxxxxxxxxxxxxxxx <a href='#x' onclick=say('opened')>terms of service</a> yyyyyyyyyyyyyyyyyyy</div>",
            r#""role":"link","label":"terms of service""#,
            "opened",
        ),
        (
            "button around text of the page",
            &slotted("<button><slot></slot></button>", "Save"),
            SAVE,
            "saved",
        ),
        (
            "button around an element of the page",
            &slotted("<button><slot></slot></button>", "<span>Save</span>"),
            SAVE,
            "saved",
        ),
        ("checkbox drawn by its label", &cover, accept, "true"),
        (
            "icon whose title goes away under the mouse",
            "<button title=Save onclick=say('saved') onmouseenter=this.removeAttribute('title')><svg width=20 height=20></svg></button>",
            SAVE,
            "saved",
        ),
        (
            "on a right-to-left page",
            "<script>document.dir='rtl'</script><div style='width:4000px;height:10px'></div><button onclick=say('saved')>Save</button>",
            SAVE,
            "saved",
        ),
        (
            "on a page that scrolls smoothly",
            "<style>html{scroll-behavior:smooth}</style><div style='height:9000px'></div><button onclick=say('saved')>Save</button><div style='height:3000px'></div>",
            SAVE,
            "saved",
        ),
        (
            "taller than the window",
            "<div style='height:500px'></div><button style='display:block;height:2000px;width:200px' onclick=say('saved')>Save</button><div style='height:3000px'></div>",
            SAVE,
            "saved",
        ),
        (
            "in a cell that cuts off its text, under a sticky header",
            "<style>th{position:sticky;top:0;height:60px;background:#fff;z-index:2}td{height:40px;padding:0;overflow:hidden}</style><table><tr><th>Id</th><th></th></tr><tr><td>1</td><td><button onclick=say('saved')>Save</button></td></tr><tr><td style='height:3000px'></td></tr></table><script>onload=()=>scrollTo(0,document.querySelector('button').getBoundingClientRect().top-10)</script>",
            SAVE,
            "saved",
        ),
        (
            "in a small scroller",
            "<div style='height:100px;overflow-y:auto'><div style='height:90px'>x</div><button style='display:block;height:30px' onclick=say('saved')>Save</button><div style='height:900px'></div></div>",
            SAVE,
            "saved",
        ),
        (
            "under a sticky column",
            "<style>table{width:2000px;table-layout:fixed}th,td{padding:0}th{position:sticky;left:0;background:#fff;z-index:1;width:150px;height:40px}</style><div id=box style='width:640px;overflow-x:auto'><table><tr><th scope=row>lee</th><td></td><td><button onclick=say('saved')>Save</button></td><td></td></tr></table></div><script>onload=()=>box.scrollLeft=document.querySelector('button').offsetLeft-60</script>",
            SAVE,
            "saved",
        ),
    ])
    .await;
}

/// `CROSS` in a page becomes the address of its frame on another site.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn controls_in_frames_are_clicked_where_they_are() {
    // On another site a page cannot write to `parent.out`, so it writes to its own.
    let inner = "@@FRAME@@<body style='margin:0'><button style='display:block;height:60px' onclick=say('keep')>Keep</button><button style='display:block;height:60px' onclick=say('delete')>Discard</button>";
    let cross = format!("{inner}<p id=out>none</p>");
    let page = |frame: &str, inner: &str| format!("{frame}{inner}");
    let bills = |style: &str| {
        let row = |id: &str| {
            format!("<tr><td>{id}</td><td><button onclick=say('{id}')>Pay</button></td></tr>")
        };
        format!("@@FRAME@@<style>{style}</style><h2>Bills</h2><table><tr><th>Bill</th><th></th></tr>{}{}</table><p id=out>none</p>", row("B-1"), row("B-2"))
    };
    let pay = r#""role":"button","label":"Pay","row":{"Bill":"B-2"},"under":"Bills""#;
    let discard = r#""role":"button","label":"Discard""#;
    let keep = r#""role":"button","label":"Keep""#;
    check(&[
        ("same site", &page("<iframe src=/frame style='border:3px solid;width:400px;height:200px'></iframe>", inner), discard, "delete"),
        ("same site, scrolled", &page("<div style='height:2000px'></div><iframe src=/frame style='width:400px;height:70px'></iframe><div style='height:2000px'></div>", inner), discard, "delete"),
        ("same site, scaled", &page("<iframe src=/frame style='width:400px;height:200px;transform:scale(.5)'></iframe>", inner), discard, "delete"),
        ("other site", &page("<iframe src=CROSS style='width:400px;height:200px'></iframe>", &cross), discard, "delete"),
        ("other site, thick border", &page("<iframe src=CROSS style='border:40px solid;width:400px;height:200px'></iframe>", &cross), keep, "keep"),
        ("other site, padding", &page("<iframe src=CROSS style='padding:40px;width:400px;height:200px'></iframe>", &cross), discard, "delete"),
        ("other site, scrolled", &page("<div style='height:2000px'></div><iframe src=CROSS style='width:400px;height:170px'></iframe><div style='height:2000px'></div>", &cross), discard, "delete"),
        ("other site, scaled", &page("<iframe src=CROSS style='width:400px;height:200px;transform:scale(.5)'></iframe>", &cross), discard, "delete"),
        ("same site, by row and heading", &page("<iframe src=/frame style='width:400px;height:200px'></iframe>", &bills("").replace("<p id=out>none</p>", "")), pay, "B-2"),
        ("other site, by row and heading", &page("<iframe src=CROSS style='width:400px;height:200px'></iframe>", &bills("")), pay, "B-2"),
        ("other site, light text on the dark page behind it", &page("<body style='background:#111'><iframe src=CROSS style='width:400px;height:200px'></iframe>", &bills("body{color:#fff}")), pay, "B-2"),
        (
            "other site, covered",
            &page("<iframe src=CROSS style='width:400px;height:200px'></iframe><div onclick=say('cover') style='position:fixed;inset:0;z-index:5'></div>", &cross),
            discard,
            "kept changing, none",
        ),
        (
            "other site, moves as the mouse arrives",
            &page("<div id=gap></div><iframe src=CROSS style='width:400px;height:200px'></iframe><script>addEventListener('mouseover',()=>gap.style.height='60px',{once:true})</script>", &cross),
            keep,
            "keep",
        ),
    ])
    .await;
}

/// Something else must never get the click or the text, and what was found must be read again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_but_the_named_control_is_used() {
    let fill = |label: &str, row: &str| {
        format!(
            r#"{{"op":"fill","value":"500","target":{{"role":"input","label":"{label}"{row}}}}}"#
        )
    };
    let rows = |field: &str, event: &str| {
        format!("<table><tr><th>User</th><th></th></tr><tr><td>lee</td><td>{field}</td></tr><tr><td>kim</td><td>{field}</td></tr></table><script>const cells=[...document.querySelectorAll('td:first-child')];const tell=e=>say(cells[e.closest('tr').rowIndex-1].textContent+'='+e.value);addEventListener('{event}',()=>{{cells[0].textContent='kim';cells[1].textContent='lee'}},{{once:true}})</script>")
    };
    let limit = "<input aria-label=Limit oninput=tell(this)>";
    let tier = "<select aria-label=Tier onchange=tell(this)><option>Red<option>Green</select>";
    let lee = r#","row":{"User":"lee"}"#;
    let select = format!(
        r#"{{"op":"select","value":"Green","target":{{"role":"select","label":"Tier"{lee}}}}}"#
    );
    let press = format!(
        r#"{{"op":"key_press","key":"Enter","target":{{"role":"button","label":"Go"{lee}}}}}"#
    );
    let go = "<button value=went onclick=tell(this)>Go</button>";
    let slot = "<my-b><template shadowrootmode=open><button style='width:300px;height:40px;text-align:left'><slot></slot></button></template>Save</my-b><script>const b=document.querySelector('my-b');b.shadowRoot.querySelector('button').onclick=()=>say(b.textContent);addEventListener('mousemove',()=>b.textContent='Drop',{once:true})</script>";
    let named = "<p><b id=n1>Alpha</b> <button id=d1 aria-labelledby='d1 n1' onclick=say(n1.textContent)>Drop</button></p><p><b id=n2>Beta</b> <button id=d2 aria-labelledby='d2 n2' onclick=say(n2.textContent)>Drop</button></p><script>addEventListener('mousemove',()=>{n1.textContent='Beta';n2.textContent='Alpha'},{once:true})</script>";
    let rebuilt = "<div id=r></div><script>const d=()=>r.innerHTML='<button onclick=say(\"saved\")>Save</button>';d();addEventListener('mousemove',()=>{d();setTimeout(()=>{for(let i=0;i<60;i++)new ArrayBuffer(5e7)})},{once:true})</script>";
    let focus = "<input aria-label=From oninput=say('from='+value)><input id=to aria-label=To oninput=say('to='+value)><script>document.querySelector('input').onfocus=()=>to.focus()</script>";
    check(&[
        (
            "transparent cover",
            "<button onclick=say('saved')>Save</button><div onclick=say('cover') style='position:fixed;inset:0;z-index:5'></div>",
            SAVE,
            "kept changing, none",
        ),
        ("text of the page in a button changes", slot, SAVE, "0 matches, none"),
        ("value that names the control changes", "<input type=button value=Save onclick=say(value)><script>addEventListener('mousemove',()=>document.querySelector('input').value='Drop',{once:true})</script>", SAVE, "0 matches, none"),
        ("element that names the control changes", named, r#""role":"button","label":"Drop Alpha""#, "Alpha"),
        ("control is replaced and its old node freed", rebuilt, SAVE, "saved"),
        (
            "field moves away from the mouse",
            "<div id=gap style='height:30px'></div><input aria-label=From oninput=say('from='+value) style='display:block;height:30px'><input aria-label=To oninput=say('to='+value) style='display:block;height:30px'><script>addEventListener('mousemove',()=>gap.style.height='0px')</script>",
            &fill("From", ""),
            "from=500",
        ),
        (
            "field under another one",
            "<input aria-label=Amount oninput=say('amount='+value) style='position:absolute;left:0;top:50px;width:200px'><input oninput=say('other='+value) style='position:absolute;left:0;top:50px;width:200px;opacity:.01'>",
            &fill("Amount", ""),
            "amount=500",
        ),
        ("field that gives the focus away", focus, &fill("From", ""), "something else took the focus, so nothing was typed, none"),
        ("rows swap under the mouse, fill", &rows(limit, "mousemove"), &fill("Limit", lee), "lee=500"),
        ("rows swap on focus, fill", &rows(limit, "focusin"), &fill("Limit", lee), "lee=500"),
        ("rows swap on focus, select", &rows(tier, "focusin"), &select, "lee=Green"),
        ("rows swap on focus, key", &rows(go, "focusin"), &press, "lee=went"),
    ])
    .await;
}

/// Filling must keep working on every kind of field.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_kind_of_field_can_be_filled() {
    let fill = r#"{"op":"fill","value":"500","target":{"role":"input","label":"Amount"}}"#;
    let cross = "<iframe src=CROSS></iframe>@@FRAME@@<input aria-label=Amount oninput=say(value)><p id=out>none</p>";
    check(&[
        ("text", "<input aria-label=Amount oninput=say(value)>", fill, "500"),
        ("number", "<input type=number aria-label=Amount oninput=say(value)>", fill, "500"),
        ("textarea", "<textarea aria-label=Amount oninput=say(value)></textarea>", fill, "500"),
        ("editable text", "<div contenteditable role=textbox aria-label=Amount style='width:200px;height:20px' oninput=say(textContent)></div>", fill, "500"),
        ("read by its value", "<input aria-label=Amount value=7 oninput=say(value)>", fill, "500"),
        ("label drawn over the field", "<style>div{position:relative}label{position:absolute;left:8px;top:2px;width:150px}</style><div><input id=a style='width:200px' oninput=say(value)><label for=a>Amount</label></div>", fill, "500"),
        ("other text drawn over the field", "<style>div{position:relative}span{position:absolute;left:8px;top:2px;width:150px}</style><div><input aria-label=Amount style='width:200px' oninput=say(value)><span>Amount</span></div>", fill, "500"),
        ("in a web component", "<my-f><template shadowrootmode=open><input aria-label=Amount></template></my-f><script>document.querySelector('my-f').shadowRoot.querySelector('input').oninput=e=>say(e.target.value)</script>", fill, "500"),
        ("in a frame", "<iframe src=/frame></iframe>@@FRAME@@<input aria-label=Amount oninput=say(value)>", fill, "500"),
        ("in a frame of another site", cross, fill, "500"),
    ])
    .await;
}

/// The same op by `target` and by the `#id` of the page map.
fn both(
    name: &str,
    page: &str,
    ops: impl Fn(&str) -> String,
    target: &str,
    want: &str,
) -> [Case; 2] {
    let case = |how: &str, at: &str| {
        let name = format!("{name}, by {how}");
        (name, page.to_string(), ops(at), want.to_string())
    };
    let target = format!("\"target\":{{{target}}}");
    [case("target", &target), case("id", "\"id\":1")]
}

type Case = (String, String, String, String);

async fn check_all(cases: Vec<Case>) {
    let cases = cases.iter();
    let cases = cases.map(|(name, page, op, want)| (&name[..], &page[..], &op[..], &want[..]));
    check(&cases.collect::<Vec<_>>()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_click_reaches_the_control_and_nothing_in_front_of_it() {
    let click_at = |at: &str| format!(r#"{{"op":"click",{at}}}"#);
    let save = |before: &str| format!("[{before},{}]", click(SAVE));
    let users = "<table><tr><th>User</th><th></th></tr><tr><td>lee</td><td><button>Offboard</button></td></tr><tr><td>kim</td><td><button>Offboard</button></td></tr></table><script>const cells=[...document.querySelectorAll('td:first-child')];document.querySelectorAll('button').forEach((b,i)=>b.onclick=()=>say(cells[i].textContent));";
    let lee = r#""role":"button","label":"Offboard","row":{"User":"lee"}"#;
    let message = "<input aria-label=Phone onblur=\"m.style.height='40px'\"><div id=m></div><button onclick=say('submitted')>Save</button>";
    let phone = r#""role":"input","label":"Phone""#;
    let long = "Quarterly report on open invoices and late payments in Europe";
    let mut cases = Vec::new();
    cases.extend(both(
        "link with a hidden tooltip",
        "<a href='#e' style='position:relative' onclick=say('edit')>Edit<span style='position:absolute;top:26px;left:0;width:200px;visibility:hidden'>Edit this invoice</span></a><br><br><a href='#d' onclick=say('delete')>Delete</a>",
        click_at,
        r#""role":"link","label":"Edit""#,
        "edit",
    ));
    cases.extend(both(
        "leaving a field moves the button",
        message,
        |at| {
            format!(
                r#"[{{"op":"fill","value":"5",{at}}},{{"op":"click",{}}}]"#,
                if at.contains("id") {
                    "\"id\":2".into()
                } else {
                    format!("\"target\":{{{SAVE}}}")
                }
            )
        },
        phone,
        "submitted",
    ));
    cases.extend(both(
        "list that closes as the mouse goes down",
        "<button onmousedown=\"say('picked');this.remove()\">Berlin</button>",
        click_at,
        r#""role":"button","label":"Berlin""#,
        "picked",
    ));
    let one = |name: &str, page: &str, ops: &str, want: &str| {
        (
            name.to_string(),
            page.to_string(),
            ops.to_string(),
            want.to_string(),
        )
    };
    cases.push(one(
        "rows swap as the mouse goes down",
        &format!("{users}addEventListener('mousedown',()=>{{cells[0].textContent='kim';cells[1].textContent='lee'}},{{once:true}})</script>"),
        lee,
        "it changed as the mouse went down, so it was not clicked, none",
    ));
    cases.push(one(
        "card with a button in its middle",
        "<div role=button tabindex=0 aria-label='Invoice 7' onclick=say('opened') style='width:300px;height:100px;position:relative'>Invoice 7<button onclick=\"event.stopPropagation();say('deleted')\" style='position:absolute;left:120px;top:30px;width:60px;height:40px'>Drop</button></div>",
        r#""role":"button","label":"Invoice 7""#,
        "opened",
    ));
    cases.push(one(
        "tab with a small button before its link",
        "<div role=tablist><div role=tab style='display:flex;width:200px'><button style='width:24px;padding:0' onclick=say('grip')>+</button><a href='#s' style='flex:1' onclick=say('opened')>Sheet2</a></div></div>",
        r#""role":"tab","label":"+ Sheet2""#,
        "opened",
    ));
    cases.push(one(
        "tab with a close button",
        "<div role=tablist><div role=tab aria-label=Log onclick=say('opened') style='width:80px;height:30px'>Log <button onclick=\"event.stopPropagation();say('closed')\" style='width:40px'>x</button></div></div>",
        r#""role":"tab","label":"Log""#,
        "opened",
    ));
    cases.push(one(
        "wrapper that its field fills",
        "<div role=button aria-label='Choose date' onclick=say('opened') style='width:200px'><input readonly value='Dec 1' style='box-sizing:border-box;width:200px;height:40px'></div>",
        r#""role":"button","label":"Choose date""#,
        "opened",
    ));
    cases.push(one(
        "link cut off by its cell",
        &format!("<style>td{{max-width:120px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}}</style><table><tr><td>1</td><td><a href='#x' onclick=say('opened')>{long}</a></td><td>40</td></tr></table>"),
        &format!(r#""role":"link","label":"{long}""#),
        "opened",
    ));
    cases.push(one(
        "link cut off, right to left",
        &format!("<style>td{{max-width:120px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}}</style><table dir=rtl><tr><td>1</td><td><a href='#x' onclick=say('opened')>{long}</a></td><td>40</td></tr></table>"),
        &format!(r#""role":"link","label":"{long}""#),
        "opened",
    ));
    cases.extend(both(
        "link around blocks",
        "<a href='#x' onclick=say('opened')><div style='height:60px'>Invoice</div><p style='height:60px;margin:20px'>seven</p></a>",
        click_at,
        r#""role":"link","label":"Invoice seven""#,
        "opened",
    ));
    cases.push(one(
        "hidden choice that its label shows as a button",
        "<style>input{position:absolute;clip:rect(0,0,0,0);pointer-events:none}label{position:relative;display:inline-block;padding:6px 12px;border:1px solid}</style><div style='display:inline-flex'><input type=radio name=o id=a checked><label for=a>Day</label><input type=radio name=o id=b onchange=say('week')><label for=b>Week</label></div>",
        r#"{"op":"check","checked":true,"target":{"role":"input","label":"Week"}}"#,
        "week",
    ));

    // Dialogs and drawers that take a moment to come in.
    for (name, ms, ease, width) in [
        ("Ant Design", 300, "cubic-bezier(.23,1,.32,1)", 378),
        ("Bootstrap", 300, "ease-in-out", 400),
        ("shadcn", 500, "ease-in-out", 384),
    ] {
        let buttons = ["Edit", "Copy", "Save", "Move", "Drop"];
        let buttons = buttons
            .map(|b| format!("<button onclick=say('{b}')>{b}</button>"))
            .concat();
        cases.push(one(
            &format!("in a drawer coming in, {name}"),
            &format!("<style>aside{{position:fixed;top:0;right:0;bottom:0;width:{width}px;background:#fff;visibility:hidden;transform:translateX(100%);transition:transform {ms}ms {ease}}}.show{{visibility:visible;transform:none}}aside button{{width:40px;height:40px;padding:0}}</style><button onclick=\"d.className='show'\">Open</button><aside id=d>{buttons}</aside>"),
            &save(&click(r#""role":"button","label":"Open""#)),
            "Save",
        ));
    }
    cases.push(one(
        "under a panel that opens",
        &format!("<style>#p{{height:0;transition:height .35s ease}}td{{height:24px;padding:0}}</style><a href='#f' onclick=\"p.style.height='300px'\">Filters</a><div id=p></div>{users}</script>"),
        &format!("[{},{}]", click(r#""role":"link","label":"Filters""#), click(lee)),
        "lee",
    ));
    cases.push(one(
        "behind a dialog that fades out",
        "<button onclick=say('saved')>Save</button><div id=d style='position:fixed;inset:0;background:#fff;transition:opacity .3s' ontransitionend=this.remove()><button onclick=\"d.style.opacity=0\">Close</button></div>",
        &save(&click(r#""role":"button","label":"Close""#)),
        "saved",
    ));
    cases.push(one(
        "in a dialog that is loaded first",
        "<button onclick=\"setTimeout(()=>d.innerHTML='<button onclick=say(1)>Save</button>',300)\">Open</button><div id=d></div>",
        &save(&click(r#""role":"button","label":"Open""#)),
        "1",
    ));
    cases.push(one(
        "after another window was opened",
        "<button onclick=\"window.open('/frame')\">Open</button><button onclick=say('saved')>Save</button>",
        &save(&click(r#""role":"button","label":"Open""#)),
        "saved",
    ));
    cases.push(one(
        "left on a page with a closed panel at its right",
        "<style>body{margin:0;overflow-x:hidden}nav{position:sticky;top:0}aside{position:absolute;top:0;right:-400px;width:400px;height:100%}</style><nav><button onclick=say('home')>Home</button></nav><div style='height:2000px'>top</div><div style='text-align:right'><button onclick=say('saved')>Save</button></div><div style='height:2000px'></div><aside>Filters</aside>",
        &format!(r#"[{},{{"op":"click","id":1}}]"#, click(SAVE)),
        "home",
    ));
    check_all(cases).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_click_lands_on_the_control_whatever_is_in_it_or_moves_it() {
    // Says `t`, and nothing around it hears of the click.
    let on =
        |t: &str| format!("onclick=\"event.stopPropagation();event.preventDefault();say('{t}')\"");
    let button = |label: &str| click(&format!(r#""role":"button","label":"{label}""#));
    let fill = |label: &str| {
        format!(r#"{{"op":"fill","value":"5","target":{{"role":"input","label":"{label}"}}}}"#)
    };
    let long = "How the new accounting rules for small companies in Europe change the way that invoices have to be sent and stored from next year on";
    let title = |css: &str| {
        format!("<h3 style='margin:0;font:18px/24px sans-serif;overflow:hidden;{css}'><a href='#x' {}>{long}</a></h3><p>By Ann Lee, 5 min</p>", on("opened"))
    };
    let clamp = |lines: u32| {
        title(&format!("width:220px;display:-webkit-box;-webkit-line-clamp:{lines};-webkit-box-orient:vertical"))
    };
    let title_link = click(&format!(r#""role":"link","label":"{long}""#));
    // Leaving a field shows a line of text under it, so all below moves down.
    let form = |n: usize, after: &str| {
        let field = |i| {
            format!("<div class=f><label>Field {i}<br><input onblur=\"this.closest('.f').classList.add('bad')\"></label><div class=e>This field is not valid</div></div>")
        };
        let fields: String = (1..=n).map(field).collect();
        format!("<style>body{{margin:0;font:16px sans-serif}}#out{{margin:0;height:50px}}.f{{height:88px}}.e{{display:none;height:44px}}.bad .e{{display:block}}.bad.f{{height:132px}}</style>{fields}<button {} style='height:40px'>Save</button>{after}", on("saved"))
    };
    let save_form = format!("[{},{}]", fill("Field 7"), button("Save"));
    let tall = "<div style='height:900px'></div>";
    let footer = "<footer style='position:fixed;left:0;right:0;bottom:0;height:86px;background:#eee'><a href='#help'>Help</a></footer><div style='height:900px'></div>";
    // The rows stay and get other texts, as in React without a key for each record.
    let rooms = |label: &str| {
        format!("<input aria-label=Filter onblur=draw(value)><table><thead><tr><th>Room</th><th></th></tr></thead><tbody id=b></tbody></table><script>function draw(q){{const all=['1','2','5','15'].filter(n=>n.includes(q));while(b.rows.length>all.length)b.deleteRow(-1);all.forEach((n,i)=>{{const r=b.rows[i]??b.insertRow();if(!r.cells.length)r.innerHTML='<td></td><td><button>Book</button></td>';r.cells[0].textContent=n;const x=r.cells[1].firstChild;{label}x.onclick=()=>say(n)}})}}draw('')</script>")
    };
    let cases = [
        (
            "card with a button over its upper part",
            format!("<div role=button tabindex=0 {} style='width:300px'><button aria-label='Play preview' {} style='display:block;width:100%;height:170px'></button><div style='padding:12px'>Lesson 3: Loops, 12 min</div></div>", on("lesson"), on("preview")),
            button("Lesson 3: Loops, 12 min"),
            "lesson",
        ),
        (
            "row that is a button, with a link in it",
            format!("<div role=button tabindex=0 aria-label='Open invoice 7' {} style='display:flex;width:600px;height:48px'><a href='#acme' {} style='flex:1'>Acme Corporation</a><span style='width:120px'>$ 40.00</span></div>", on("invoice"), on("customer")),
            button("Open invoice 7"),
            "invoice",
        ),
        (
            "card with a link at its top and a button in its middle",
            format!("<div role=button tabindex=0 aria-label='Card 12' {} style='width:260px;height:120px;display:flex;flex-direction:column;align-items:center;justify-content:space-between'><a href='#acme' {} style='display:block;width:100%;height:30px'>Project Acme</a><button {}>Assign me</button><span>Fix the login page</span></div>", on("card"), on("project"), on("assign")),
            button("Card 12"),
            "card",
        ),
        ("title cut off after one line", clamp(1), title_link.clone(), "opened"),
        ("title cut off after two lines", clamp(2), title_link.clone(), "opened"),
        ("title cut off by its height", title("width:220px;max-height:48px"), title_link, "opened"),
        ("button that moves out of the window", form(8, tall), save_form.clone(), "saved"),
        ("button that moves under a footer", form(7, footer), save_form, "saved"),
        (
            "choice on mousedown that loads something",
            "<ul id=l role=menu><li role=menuitem onmousedown=\"l.remove();fetch('/slow').then(r=>r.text()).then(say)\">Acme Inc</li></ul>".into(),
            click(r#""role":"menu_item","label":"Acme Inc""#),
            "Net 30",
        ),
        (
            "choice that the button of its menu shows then",
            "<button onclick='m.hidden=false' id=b>Choose a city</button><div id=m hidden><button onmousedown=\"b.textContent='Paris';m.remove();say('paris')\">Paris</button></div>".into(),
            format!("[{},{}]", button("Choose a city"), button("Paris")),
            "paris",
        ),
        (
            "row that moves as the list is sorted again",
            format!("<table><thead><tr><th>Task</th><th>Priority</th><th></th></tr></thead><tbody id=b><tr><td>T-1</td><td><input aria-label=Priority value=1 onblur='b.append(this.closest(\"tr\"))'></td><td><button {}>Done</button></td></tr><tr><td>T-2</td><td>2</td><td><button>Done</button></td></tr></tbody></table>", on("done")),
            format!("[{},{}]", fill("Priority"), click(r#""role":"button","label":"Done","row":{"Task":"T-1"}"#)),
            "the page took it out as the mouse went down, so it may not have been clicked, none",
        ),
        (
            "row that goes away once its field is left",
            format!("<table><tr><th>Item</th><th>Amount</th><th></th></tr><tr><td>Bolts</td><td><input aria-label=Amount value=1 onblur='closest(\"tr\").remove()'></td><td><button {}>Save</button></td></tr><tr><td>Nuts</td><td>7</td><td><button>Save</button></td></tr></table>", on("saved")),
            format!("[{},{}]", fill("Amount"), click(r#""role":"button","label":"Save","row":{"Item":"Bolts"}"#)),
            "the page took it out as the mouse went down, so it may not have been clicked, none",
        ),
        (
            "row with an icon from a font that moves as the list is sorted again",
            format!("<style>i::before{{content:'v';font-size:20px}}</style><table><thead><tr><th>Task</th><th>Priority</th><th></th></tr></thead><tbody id=b><tr><td>T-1</td><td><input aria-label=Priority value=1 onblur='b.append(this.closest(\"tr\"))'></td><td><button aria-label=Done {}><i></i></button></td></tr><tr><td>T-2</td><td>2</td><td><button aria-label=Done><i></i></button></td></tr></tbody></table>", on("done")),
            format!("[{},{}]", fill("Priority"), click(r#""role":"button","label":"Done","row":{"Task":"T-1"}"#)),
            "the page took it out as the mouse went down, so it may not have been clicked, none",
        ),
        (
            "button that loses its drawn surface while it is pressed",
            format!("<style>button{{position:relative;width:120px;height:40px}}button::before{{content:'';position:absolute;inset:0;background:#eee}}button:active::before{{content:none}}</style><button {}>Save</button>", on("saved")),
            button("Save"),
            "saved",
        ),
        (
            "menu button that gets another icon",
            "<button aria-label=Menu aria-expanded=false onmousedown=\"innerHTML='<svg width=20 height=20></svg>';setAttribute('aria-expanded',ariaExpanded=='false');say('open='+ariaExpanded)\"><svg width=20 height=20></svg></button>".into(),
            format!("[{0},{0}]", button("Menu")),
            "open=false",
        ),
        (
            "row that shows another record once the filter is left",
            rooms(""),
            format!("[{},{}]", fill("Filter"), click(r#""role":"button","label":"Book","row":{"Room":"15"}"#)),
            "the page took it out as the mouse went down, so it may not have been clicked, none",
        ),
        (
            "button that names another record once the filter is left",
            rooms("x.textContent='Book '+n;"),
            format!("[{},{}]", fill("Filter"), button("Book 15")),
            "the page took it out as the mouse went down, so it may not have been clicked, none",
        ),
        (
            "field that hides its hint when it gets the focus",
            "<label for=q>Due date</label> <input id=q readonly placeholder='Pick a day' onfocus=\"placeholder=''\" onblur=\"placeholder='Pick a day'\" onclick=say('open')>".into(),
            click(r#""role":"input","label":"Due date""#),
            "open",
        ),
        (
            "menu that opens in the cell that names the row",
            "<table><tr><th>No</th><th>State</th></tr><tr><td>A-1 <button aria-label=Actions onmousedown=\"m.innerHTML='<button onclick=say(1)>Void</button>'\">...</button><span id=m></span></td><td>Open</td></tr><tr><td>A-2 <button aria-label=Actions>...</button></td><td>Paid</td></tr></table>".into(),
            format!("[{},{}]", click(r#""role":"button","label":"Actions","row":{"No":"A-1"}"#), button("Void")),
            "1",
        ),
        (
            "heading that gets a badge when a field is left",
            format!("<h2>Invoice 7<span id=b></span></h2><input aria-label=Phone onblur=\"b.innerHTML='<i>Unsaved</i>'\"><button {}>Save</button>", on("saved")),
            format!("[{},{}]", fill("Phone"), click(r#""role":"button","label":"Save","under":"Invoice 7""#)),
            "saved",
        ),
        (
            "titles that swap as the mouse goes down",
            "<button title='Call lee' onclick=say(title)><svg width=20 height=20></svg></button><button title='Call kim' onclick=say(title)><svg width=20 height=20></svg></button><script>const b=[...document.querySelectorAll('button')];addEventListener('mousedown',()=>{b[0].title='Call kim';b[1].title='Call lee'},{once:true})</script>".into(),
            button("Call lee"),
            "it changed as the mouse went down, so it was not clicked, none",
        ),
        (
            "sheet over the lower half of the window",
            format!("<style>body{{margin:0}}</style>{tall}{tall}{tall}<button {} style='height:33px'>Discard</button>{tall}{tall}<div style='position:fixed;left:0;right:0;bottom:0;height:50vh;background:#fff'><button {} style='display:block;width:100%;height:48px'>Accept all cookies</button></div>", on("dropped"), on("accepted")),
            button("Discard"),
            "dropped",
        ),
        (
            "field that is replaced when it gets the focus",
            "<div id=f><label>Name <input onfocus=\"f.innerHTML='<label>Name <input id=n oninput=say(value)></label>';n.focus()\"></label></div>".into(),
            fill("Name"),
            "5",
        ),
        (
            "form that hides while it looks something up",
            format!("<form id=f><input aria-label=Zip onblur=\"f.hidden=true;fetch('/slow').then(()=>f.hidden=false)\"><button type=button {}>Next</button></form>", on("next")),
            format!("[{},{}]", fill("Zip"), button("Next")),
            "the page took it out as the mouse went down, so it may not have been clicked, none",
        ),
        (
            "list that opens over its own button",
            "<div style='height:100px'></div><button onmousedown=\"m.hidden=false;say('opened')\">Status</button><div id=m hidden style='position:absolute;left:0;top:120px;width:200px;height:120px;background:#fff'>Open<br>Closed</div>".into(),
            button("Status"),
            "opened",
        ),
        (
            "tab with a link and a close icon",
            format!("<style>li{{float:left;list-style:none;border:1px solid;font:12px sans-serif}}li *{{float:left}}li a{{padding:.5em 1em}}li span{{margin:.4em .2em 0 0;width:16px;height:16px;overflow:hidden}}</style><ul role=tablist><li role=tab aria-labelledby=t><a id=t href='#t' {}>Proin dolor</a> <span {}>Remove</span></ul>", on("opened"), on("closed")),
            click(r#""role":"tab","label":"Proin dolor""#),
            "opened",
        ),
        (
            "menu item with a link and a badge",
            format!("<ul role=menu style='width:220px'><li role=menuitem style='display:flex'><a href='#inbox' {} style='flex:1;padding:10px'>Inbox</a><span style='padding:10px'>3</span></ul>", on("inbox")),
            click(r#""role":"menu_item","label":"Inbox 3""#),
            "inbox",
        ),
        (
            "menu item with a link and an open submenu of one entry",
            format!("<style>ul{{list-style:none;margin:0;padding:0;width:200px}}a{{display:block;padding:11px;line-height:1}}</style><ul role=menubar><li role=menuitem aria-haspopup=true aria-expanded=true aria-label=Reports><a href='#r' {}>Reports</a><ul role=menu><li role=menuitem><a href='#s' {}>Sales</a></li></ul></li></ul>", on("closed"), on("sales")),
            click(r#""role":"menu_item","label":"Reports""#),
            "kept changing, none",
        ),
        (
            "tab whose close button is wider than its name",
            format!("<style>button{{border:0;padding:0;height:30px}}</style><div role=tablist><div role=tab aria-label=b.rs style='display:inline-flex'><button {} style='width:26px'>b.rs</button><button aria-label='Close b.rs' {} style='width:30px'>x</button></div></div>", on("opened"), on("closed")),
            click(r#""role":"tab","label":"b.rs""#),
            "kept changing, none",
        ),
        (
            "tab that is chosen as the mouse goes down and gets another icon",
            "<div role=tablist><button role=tab aria-label=Sent aria-selected=false onmousedown=\"innerHTML='<svg width=20 height=20></svg>';setAttribute('aria-selected',true);say('sent')\"><svg width=20 height=20></svg></button></div>".into(),
            click(r#""role":"tab","label":"Sent""#),
            "sent",
        ),
        (
            "button that is switched on as the mouse goes down and gets another icon",
            "<button role=button aria-label=Mute aria-pressed=false onmousedown=\"innerHTML='<svg width=20 height=20></svg>';setAttribute('aria-pressed',true);say('on')\"><svg width=20 height=20></svg></button>".into(),
            click(r#""role":"button","label":"Mute""#),
            "on",
        ),
        (
            "switch that is switched on as the mouse goes down and gets another icon",
            "<button role=switch aria-label=Mute aria-checked=false onmousedown=\"innerHTML='<svg width=20 height=20></svg>';setAttribute('aria-checked',true);say('on')\"><svg width=20 height=20></svg></button>".into(),
            click(r#""role":"switch","label":"Mute""#),
            "on",
        ),
        (
            "filter that is switched on as the mouse goes down and gets a check icon",
            "<button aria-pressed=false onmousedown=\"const on=ariaPressed=='false';setAttribute('aria-pressed',on);on?insertAdjacentHTML('afterbegin','<svg width=18 height=18></svg>'):firstChild.remove();say('on='+on)\"><span>M</span></button>".into(),
            button("M"),
            "on=true",
        ),
        (
            "button that acts and gets an icon as the mouse goes down",
            "<script>let n=0</script><button onmousedown=\"insertAdjacentHTML('afterbegin','<svg width=18 height=18></svg>');say(++n)\"><span>+</span></button>".into(),
            button("+"),
            "1",
        ),
        (
            "empty cell that gets a name as the mouse goes down",
            format!("<table><tr><th>Task</th><th>Assignee</th><th></th></tr><tr><td>T-2</td><td id=c></td><td><button {} onmousedown=\"c.textContent='Kim'\">Claim</button></td></tr></table>", on("claimed")),
            click(r#""role":"button","label":"Claim","row":{"Assignee":""}"#),
            "it changed as the mouse went down, so it was not clicked, none",
        ),
        (
            "list that uses its first row again when it is filtered",
            format!("<input aria-label=Search onblur=\"u.textContent='kim';k.remove()\"><table><tr><th>User</th><th></th></tr><tr><td id=u>lee</td><td><button {0}>Edit</button></td></tr><tr id=k><td>kim</td><td><button {0}>Edit</button></td></tr></table>", on("edited")),
            format!("[{},{}]", fill("Search"), click(r#""role":"button","label":"Edit","row":{"User":"kim"}"#)),
            "the page took it out as the mouse went down, so it may not have been clicked, none",
        ),
        (
            "menu over the whole window whose button a message moves",
            "<div id=p><input aria-label=Email onblur='e.hidden=false'><p id=e hidden>Not valid</p><button aria-expanded=false onmousedown=\"setAttribute('aria-expanded',true);p.setAttribute('aria-hidden',true);m.hidden=false\">Actions</button></div><div id=m role=menu hidden style='position:fixed;inset:0'><div role=menuitem style='margin-top:200px' onclick=say('archived')>Archive</div></div>".into(),
            format!("[{},{},{}]", fill("Email"), button("Actions"), click(r#""role":"menu_item","label":"Archive""#)),
            "archived",
        ),
        (
            "row named by the number that was just typed into it",
            format!("<table><tr><th>Item</th><th>Qty</th><th></th></tr><tr><td>Bolts</td><td><input aria-label=Amount type=number value=1 onblur=\"setAttribute('value',value)\"></td><td><button {}>Save</button></td></tr><tr><td>Nuts</td><td>7</td><td><button>Save</button></td></tr></table>", on("saved")),
            format!("[{},{}]", fill("Amount"), click(r#""role":"button","label":"Save","row":{"Qty":"5"}"#)),
            "saved",
        ),
    ];
    let cases = cases.into_iter();
    check_all(
        cases
            .map(|(name, page, ops, want)| (name.into(), page, ops, want.into()))
            .collect(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_select_takes_exactly_the_option_that_was_asked_for() {
    let select = |value: &'static str| {
        move |at: &str| format!(r#"{{"op":"select","value":"{value}",{at}}}"#)
    };
    let mut cases = Vec::new();
    // Every `change` adds what is selected then.
    let days: String = (1..=31).map(|d| format!("<option>{d}")).collect();
    for (options, asked, want) in [
        ("<option>10<option selected>25<option>50<option>100", "10", "10"),
        (&days, "22", "22"),
        ("<option>Boston<option>New York City<option>New York", "New York", "New York"),
        ("<option value=5>Ann Lee<option value=7>Smith, John<option value=9>Smith, John", "9", "9"),
        (
            "<option value=5>Ann Lee<option value=7>Smith, John<option value=9>Smith, John",
            "Smith, John",
            "2 options say `Smith, John`, give one of their values: `7`, `9`, none",
        ),
        ("<option value=2>1<option value=1>2", "2", "1"),
        // Vue and Svelte, `:value="person"`.
        ("<option>Ann Lee<option>Smith, John<option>Smith, John</select><script>document.querySelectorAll('option').forEach(o=>o.value={})</script>", "Smith, John", "2 options say `Smith, John`, give one of their values: `[object Object]`, `[object Object]`, none"),
        // Knockout, `options: people, optionsText: 'name'`.
        ("<option value=''>Ann Lee<option value=''>Smith, John<option value=''>Smith, John", "Smith, John", "2 options say `Smith, John`, give one of their values: ``, ``, none"),
        ("<option>Rome<option>New&nbsp; York", "New York", "New\u{a0} York"),
        ("<option>🇩🇪 Germany<option>🇩🇰 Denmark<option>🇫🇷 France", "🇫🇷 France", "🇫🇷 France"),
        ("<option>Draft<option>Paid<option>Partially paid", "Partially paid", "Partially paid"),
        ("<option>Basic<option>Pro</select><script>document.querySelector('select').selectedIndex=-1</script>", "Basic", "Basic"),
        ("<optgroup label=EU><option>Rome<option>Paris</optgroup><optgroup label=US><option>Paris, TX</optgroup>", "Paris, TX", "Paris, TX"),
        ("<option>Australia<option>United States", "US", "it has no enabled option `US`, none"),
        (
            "<option>Pick up at the store<option>Standard Shipping (5-7 business days) - $5.99<option>Express Shipping (1-2 business days) - $14.99",
            "Express Shipping (1-2 business days) - $…",
            "Express Shipping (1-2 business days) - $14.99",
        ),
        ("<option>One day<option>More than a week", "More…", "it has no enabled option `More…`, none"),
        (
            "<option value=7>Parcel to the European Union, uninsured, 7 days<option value=2>Parcel to the European Union, uninsured, 2 days",
            "Parcel to the European Union, uninsured,…",
            "2 options say `Parcel to the European Union, uninsured,…`, give one of their values: `7`, `2`, none",
        ),
        ("<option>Red<option hidden>Blue", "Blue", "it has that option, but does not show it, none"),
        ("<option>Red<option style=display:none>Teal", "Teal", "it has that option, but does not show it, none"),
    ] {
        cases.extend(both(
            &format!("select {asked}"),
            &format!("<select aria-label=Size onchange=\"say((out.textContent+' '+value).replace('none ',''))\">{options}</select>"),
            select(asked),
            r#""role":"select","label":"Size""#,
            want,
        ));
    }
    for (name, style, script) in [
        (
            "cut to one line",
            "appearance:none;height:20px;width:90px",
            "",
        ),
        ("too narrow for a scroll bar", "width:26px", ""),
        ("too narrow, right to left", "width:26px", " dir=rtl"),
        (
            "made taller by the page",
            "",
            " onmousedown=\"if(options.length>2)size=3\" onblur=\"size=0\"",
        ),
        ("a list box already", "", " size=4"),
        ("a list of several", "", " multiple"),
        ("put back by the page", "", " oninput=\"selectedIndex=0\""),
        (
            "changed once the server agrees",
            "",
            " oninput=\"const v=value;value='Red';setTimeout(()=>{value=v;say(v)},100)\"",
        ),
    ] {
        let want = if name.starts_with("put back") {
            "`Blue` was clicked, but is not selected, Red"
        } else {
            "Blue"
        };
        cases.extend(both(
            &format!("select in {name}"),
            &format!("<select aria-label=Size style='{style}' onchange=say(value){script}><option>Red<option>Green<option>Blue</select>"),
            select("Blue"),
            r#""role":"select","label":"Size""#,
            want,
        ));
    }
    check_all(cases).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_select_works_wherever_the_page_has_it() {
    let select = |value: &'static str| {
        move |at: &str| format!(r#"{{"op":"select","value":"{value}",{at}}}"#)
    };
    let of = |attributes: &str, options: &str| {
        format!("<select aria-label=Size {attributes}>{options}</select>")
    };
    let (rgb, says) = (
        "<option>Red<option>Green<option>Blue",
        "onchange=say(value)",
    );
    let all = "onchange=\"say([...selectedOptions].map(o=>o.value).join())\"";
    // The countries that are chosen often come first and again in the whole list.
    let countries = of(says, "<option value=DE>Germany<option value=FR>France<option disabled>-----<option value=AT>Austria<option value=DE>Germany<option value=FR>France");
    let mut cases = Vec::new();
    for (name, page, value, want) in [
        ("in its label", format!("<label>Size <select {says}>{rgb}</select></label>"), "Blue", "Blue"),
        ("in its label with a hint", format!("<label><span>Size</span><select {says}>{rgb}</select></label>"), "Blue", "Blue"),
        (
            "that its page opens and closes",
            of("onfocus='size=3' onblur='size=1' onchange='size=1;blur()'", rgb)
                + "<script>const s=document.querySelector('select');setInterval(()=>say(s.value+' '+s.size),5)</script>",
            "Blue",
            "Blue 1",
        ),
        ("whose options are loaded when it gets the focus", of(&format!("{says} onfocus='innerHTML=t.innerHTML'"), rgb) + &format!("<template id=t>{rgb}</template>"), "Blue", "Blue"),
        ("of several, one of the chosen", of(&format!("multiple {all}"), "<option selected>Red<option selected>Green<option>Blue"), "Red", "Red"),
        ("of several, the only chosen", of(&format!("multiple {all}"), "<option selected>Red<option>Green<option>Blue"), "Red", "none"),
        ("that has the option twice", countries.clone(), "France", "FR"),
        ("that has the option twice, by its value", countries, "FR", "FR"),
        ("where options differ by case", of(says, "<option>kbps<option>Mbps<option>MBps<option>GBps"), "MBps", "MBps"),
        ("with an empty value", of("onchange=say('['+value+']')", "<option value=''>--<option selected>AL<option>AK"), "", "[]"),
        ("in a row that a click opens", format!("<table onclick=\"if(!/^(A|BUTTON|INPUT|SELECT)$/.test(event.target.tagName))say('opened')\"><tr><td>INV-7<td>{}</table>", of(says, rgb)), "Blue", "Blue"),
        ("in a row that a click opens, not on a whole pixel", format!("<table style='position:absolute;top:80.75px' onclick=\"if(!/^(A|BUTTON|INPUT|SELECT)$/.test(event.target.tagName))say('opened')\"><tr><td>INV-7<td>{}</table>", of(says, rgb)), "Blue", "Blue"),
        // Bootstrap 5, `.input-group > .form-select`.
        ("in a row that a click opens, with a position", format!("<table onclick=\"if(!/^(A|BUTTON|INPUT|SELECT)$/.test(event.target.tagName))say('opened')\"><tr><td>INV-7<td>{}</table>", of(&format!("{says} style=position:relative"), rgb)), "Blue", "Blue"),
        ("in a row that a click opens, with round ends", format!("<style>select{{appearance:none;border:1px solid;border-radius:20px;padding:8px 40px 8px 20px;height:40px;width:200px}}</style><table onclick=\"if(!/^(A|BUTTON|INPUT|SELECT)$/.test(event.target.tagName))say('opened')\"><tr><td>INV-7<td>{}</table>", of(says, rgb)), "Green", "Green"),
        ("in a row that a click opens, partly scrolled out of sight", format!("<div style='height:60px;overflow:auto'><table onclick=\"if(!/^(A|BUTTON|INPUT|SELECT)$/.test(event.target.tagName))say('opened')\"><tr><td>INV-7<td>{}<tr style='height:200px'></table></div><script>document.querySelector('div').scrollTop=8</script>", of(says, rgb)), "Blue", "Blue"),
        ("in a row that a click opens, its upper half under a bar", format!("<div style='position:fixed;top:0;left:0;right:0;height:130px;background:#eee;z-index:2'>Bar</div><table style='margin-top:60px' onclick=\"if(!/^(A|BUTTON|INPUT|SELECT)$/.test(event.target.tagName))say('opened')\"><tr><td>INV-7<td>{}</table>", of(&format!("{says} size=6 style=height:120px;font-size:15px"), "<option>Red<option>Green<option>Grey<option>Pink<option>Cyan<option>Blue")), "Blue", "Blue"),
        ("with round corners", format!("<style>select{{display:block;width:200px;padding:6px 36px 6px 12px;border:1px solid;border-radius:6px;appearance:none}}</style><div onclick=\"out.textContent+=' click '+event.target.tagName\">{}</div>", of(says, rgb)), "Blue", "Blue click SELECT"),
        ("that goes to another page", of("onchange=\"location='/frame'\"", rgb) + "@@FRAME@@<p id=out>there</p>", "Blue", "there"),
        ("above a bar", format!("<div style='position:fixed;bottom:44px;left:0'>{}</div><footer style='position:fixed;bottom:0;left:0;right:0;height:40px;background:#eee'>Total</footer>", of(says, rgb)), "Blue", "Blue"),
    ] {
        cases.extend(both(
            &format!("select {name}"),
            &page,
            select(value),
            r#""role":"select","label":"Size""#,
            want,
        ));
    }
    // The options begin less than a pixel below the upper edge.
    cases.push((
        "select in a row that a click opens, close to its options".into(),
        format!("<style>body{{margin:0;font:14px/1.5 sans-serif}}div{{position:absolute;left:20px;top:30px;padding:9px;display:flex}}select{{position:relative;height:30px}}</style><div onclick=\"if(!/^(BUTTON|SELECT)$/.test(event.target.tagName))say('opened')\"><button>Go</button>{}</div>", of(says, "<option>New<option>Open<option>Paid<option>Done")),
        format!("[{}]", select("Paid")(r#""target":{"role":"select","label":"Size"}"#)),
        "Paid".into(),
    ));
    // DataTables. The options are not part of the name.
    let entries = "<label>Show <select onchange=say(value)><option>10<option>25<option>50</select> entries</label>";
    let show = r#""role":"select","label":"Show entries""#;
    cases.extend(both(
        "select in the middle of its label",
        entries,
        select("25"),
        show,
        "25",
    ));
    cases.extend(both(
        "select that was clicked before",
        entries,
        |at| format!(r#"[{{"op":"click",{at}}},{}]"#, select("25")(at)),
        show,
        "25",
    ));
    // As the possible targets name it, with its own choice among the cells of its row.
    let menu = |user: &str| {
        format!("<tr><td>{user}</td><td><select aria-label=Role onchange=\"say(this.closest('tr').cells[0].textContent+' '+value)\"><option>Admin<option selected>Member</select></td></tr>")
    };
    let users = format!(
        "<table><tr><th>User</th><th>Role</th></tr>{}{}</table>",
        menu("lee"),
        menu("kim")
    );
    let swap = "<script>const names=[...document.querySelectorAll('td:first-child')];addEventListener('mousemove',()=>{names[0].textContent='kim';names[1].textContent='lee'},{once:true})</script>";
    let kim = r#""target":{"role":"select","label":"Role","row":{"User":"kim","Role":"Member"}}"#;
    for (name, page) in [
        ("select in a row that has its choice", users.clone()),
        (
            "select in rows that swap as the mouse arrives",
            users + swap,
        ),
    ] {
        cases.push((name.into(), page, select("Admin")(kim), "kim Admin".into()));
    }
    check_all(cases).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_field_that_writes_the_value_its_own_way_is_filled() {
    let fill =
        |value: &'static str| move |at: &str| format!(r#"{{"op":"fill","value":"{value}",{at}}}"#);
    // Writes what `f` makes of the digits.
    let mask = |f: &str| {
        format!("<input aria-label=Amount oninput=\"const d=value.replace(/\\D/g,'');value={f};say(value)\">")
    };
    let parts = "<input aria-label=Amount maxlength=3 size=3 oninput='say(value);if(value.length==3)nextElementSibling.focus()'><input aria-label=Second maxlength=3 size=3><input aria-label=Third maxlength=4 size=4>";
    // imask 6 notes the selection at each key.
    let imask = "<input aria-label=Amount value='1111 2222 3333 4444' style='width:180px;font:16px monospace'><script>const f=document.querySelector('input');let shown=f.value,saved;const show=d=>d.replace(/\\D/g,'').slice(0,16).replace(/(.{4})(?=.)/g,'$1 ');f.onkeydown=()=>{saved={start:f.selectionStart,end:f.selectionEnd}};f.oninput=()=>{const value=f.value,cursor=f.selectionEnd,old=shown,o=saved,from=()=>Math.min(cursor,o.start);while(value.slice(0,from())!==old.slice(0,from()))--o.start;const start=from(),removed=Math.max((o.end-start)||old.length-value.length,0);shown=f.value=show(old.slice(0,start)+value.slice(start,cursor)+old.slice(start+removed));say(f.value)}</script>";
    let spin = "<input role=spinbutton aria-label=Amount aria-valuenow=1 value=1 oninput=\"say('['+value+']')\">";
    let mut cases = Vec::new();
    for (name, role, page, value, want) in [
        ("sign dropped", "input", mask("d"), "-5", "it holds `5` now, 5"),
        ("cents put in", "input", mask("(d/100).toFixed(2)"), "1234", "it holds `12.34` now, 12.34"),
        ("groups", "input", mask("(+d).toLocaleString('en-US')"), "1234", "1,234"),
        ("comma in a number", "input", "<input type=number aria-label=Amount oninput=say(value)>".into(), "1,234", "1234"),
        ("emptied, with a hint in it", "input", "<div contenteditable role=textbox aria-label=Amount style='width:200px;height:20px' oninput=\"say('['+textContent+']');if(!textContent)innerHTML='<span contenteditable=false>Type here</span>'\">old</div>".into(), "", "[]"),
        // `aria-valuenow` follows when the field loses the focus.
        ("number field of a library", "input", spin.into(), "12.50", "[12.50]"),
        ("number field of a library, emptied", "input", spin.into(), "", "[]"),
        ("a number for the first of three fields", "input", parts.into(), "5551234567", "it holds `555` now, 555"),
        ("mask that notes the selection", "input", imask.into(), "4242", "4242"),
        ("three decimals put in", "input", mask("(d/1000).toFixed(3)"), "250", "it holds `0.250` now, 0.250"),
        ("comma as the point of a number", "input", "<input type=number step=any aria-label=Amount oninput=say(value)>".into(), "0,125", "it holds `0125` now, 0125"),
        ("groups as in India", "input", "<input aria-label=Amount oninput=\"const [a,b]=value.replace(/,/g,'').split('.');value=(+a).toLocaleString('en-IN')+'.'+b;say(value)\">".into(), "123456.50", "1,23,456.50"),
        ("groups of four in a code", "input", "<input aria-label=Amount oninput=\"value=value.replace(/\\W/g,'').replace(/(.{4})(?=.)/g,'$1 ');say(value)\">".into(), "NL91ABNA0417164300", "NL91 ABNA 0417 1643 00"),
        ("groups in a tax number", "input", "<input aria-label=Amount oninput=\"const d=value.replace(/\\W/g,'');value=d.slice(0,-1).replace(/\\B(?=(\\d{3})+$)/g,'.')+'-'+d.slice(-1);say(value)\">".into(), "12345678-9", "12.345.678-9"),
        ("list that opens a field to search in after a moment", "select", "<span role=combobox aria-label=Amount tabindex=0 onclick='d.hidden=false;setTimeout(()=>q.focus())'>Alabama</span><div id=d hidden><input id=q type=search oninput=say(value)></div>".into(), "Cali", "Cali"),
        ("emptied, with its template in it", "input", "<input aria-label=Amount value='(555) 123-4567' oninput=\"const d=value.replace(/\\D/g,'');let i=0;value='(___) ___-____'.replace(/_/g,c=>d[i++]??c);say(value)\">".into(), "", "(___) ___-____"),
        ("list in a frame that opens a field to search in", "select", "<iframe src=/frame></iframe>@@FRAME@@<span role=combobox aria-label=Amount tabindex=0 onmousedown='event.preventDefault();d.hidden=false;q.focus()'>Alabama</span><div id=d hidden><input id=q type=search oninput=say(value)></div>".into(), "Cali", "Cali"),
        ("list of a web component that opens a field to search in", "select", "<x-list></x-list><script>customElements.define('x-list',class extends HTMLElement{connectedCallback(){const r=this.attachShadow({mode:'open'});r.innerHTML='<button role=combobox aria-label=Amount>Alabama</button><div hidden><input type=search oninput=say(value)></div>';r.firstChild.onclick=()=>{r.lastChild.hidden=false;r.lastChild.firstChild.focus()}}})</script>".into(), "Cali", "Cali"),
        ("box around the field", "select", "<div role=combobox aria-label=Amount onmousedown='event.preventDefault();firstChild.focus()'><input oninput=say(value)></div>".into(), "Fra", "Fra"),
        // The Combobox of shadcn/ui, Select2.
        ("list that opens a field to search in", "select", "<span role=combobox aria-label=Amount tabindex=0 onmousedown='event.preventDefault();d.hidden=false;q.focus()'>Alabama</span><div id=d hidden><input id=q type=search oninput=say(value)></div>".into(), "Cali", "Cali"),
        ("editor that draws only the last lines", "input", "<div contenteditable role=textbox aria-label=Amount style='width:200px;height:20px' oninput=\"say(textContent.length);textContent=textContent.slice(-20)\">old</div>".into(), "one two three four five six seven", "33"),
    ] {
        let target = format!(r#""role":"{role}","label":"Amount""#);
        cases.extend(both(&format!("fill {name}"), &page, fill(value), &target, want));
    }
    check_all(cases).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_field_holds_what_was_asked_or_the_op_fails() {
    let fill =
        |value: &'static str| move |at: &str| format!(r#"{{"op":"fill","value":"{value}",{at}}}"#);
    let tick = |on: bool| move |at: &str| format!(r#"{{"op":"check","checked":{on},{at}}}"#);
    let amount = r#""role":"input","label":"Amount""#;
    let accept = r#""role":"input","label":"Accept""#;
    let mut cases = Vec::new();
    let long: &'static str = "lorem ".repeat(5000).leak();
    let digits = "<script>document.write([1,2,3,4].map(n=>`<input aria-label='Digit ${n}' maxlength=1 size=1>`).join(''));const f=[...document.querySelectorAll('input')];f.forEach((e,i)=>{e.oninput=()=>{say(f.map(e=>e.value||'_').join(''));if(e.value)f[i+1]?.focus()};e.onkeydown=k=>{if(k.key=='Backspace'&&!e.value&&i){f[i-1].value='';f[i-1].focus()}}})</script>";
    let each = |at: fn(u32) -> String| {
        let ops = (1..=4).map(|n| format!(r#"{{"op":"fill","value":"{n}",{}}}"#, at(n)));
        format!("[{}]", ops.collect::<Vec<_>>().join(","))
    };
    for at in [
        (|n| format!(r#""target":{{"role":"input","label":"Digit {n}"}}"#)) as fn(u32) -> String,
        |n| format!(r#""id":{n}"#),
    ] {
        cases.push((
            "one box per digit".into(),
            digits.into(),
            each(at),
            "1234".into(),
        ));
    }
    // The list is drawn again as a field in it is left.
    let list = "<ul id=l></ul><script>let items=[['Lamp',2],['Chair',1]];function draw(){l.innerHTML=items.map(([name,n],i)=>`<li>${name} <input aria-label='Number of ${name}' value=${n} onchange='items[${i}][1]=value;draw()'><input type=checkbox aria-label='Gift ${name}' onchange=\"say(ariaLabel+' '+checked);draw()\">`).join('')}draw()</script>";
    // The first item goes away as its field is left, and the others move up.
    let cart = "<ul id=l></ul><script>let cart=[['Lamp',2],['Chair',1],['Desk',1]];function draw(){l.innerHTML=cart.map(([name,n],i)=>`<li>${name} <input aria-label=${name} value=${n} oninput=\"say('${name} '+value)\" onchange='cart[${i}][1]=+value;cart=cart.filter(c=>c[1]);draw()'>`).join('')}draw()</script>";
    for (name, page, ops, want) in [
        (
            "box that is drawn again as it is ticked",
            list,
            r#"{"op":"check","checked":true,"id":4}"#,
            "Gift Chair true",
        ),
        (
            "box that is drawn again as a field is left",
            list,
            r#"[{"op":"fill","value":"4","id":1},{"op":"check","checked":true,"id":4}]"#,
            "gone, none",
        ),
        (
            "box in a list that is open while its search field has the focus",
            "<input id=q aria-label=Color><div id=l><label><input type=checkbox onchange=say(checked)> Red</label></div><script>q.onblur=()=>l.style.display='none';l.onmousedown=e=>e.preventDefault();q.focus()</script>",
            r#"{"op":"check","checked":true,"id":2}"#,
            "true",
        ),
        (
            "field that moves up as another one is left",
            cart,
            r#"[{"op":"fill","value":"0","id":1},{"op":"fill","value":"5","target":{"role":"input","label":"Chair"}}]"#,
            "Chair 5",
        ),
        (
            "field that is replaced when it gets the focus",
            "<div id=f><input aria-label=Amount onfocus=\"f.innerHTML='<input id=n aria-label=Amount oninput=say(value)>';n.focus()\"></div>",
            r#"{"op":"fill","value":"5","target":{"role":"input","label":"Amount"}}"#,
            "5",
        ),
        (
            "password field that takes the place of its hint",
            "<input aria-label=Amount value=Password onfocus=\"this.style.display='none';b.style.display='';b.focus()\"><input type=password id=b aria-label=Amount style='display:none' oninput=say(value)>",
            r##"{"op":"fill","value":"s3cret","target":{"role":"input","label":"Amount"}}"##,
            "s3cret",
        ),
        (
            "password field that takes the place of its hint, by id",
            "<input aria-label=Amount value=Password onfocus=\"this.style.display='none';b.style.display='';b.focus()\"><input type=password id=b aria-label=Amount style='display:none' oninput=say(value)>",
            r##"{"op":"fill","value":"s3cret","id":1}"##,
            "gone, none",
        ),
        (
            "comment field that brings the login form, by id",
            "<div id=f><textarea aria-label=Comment onfocus=\"f.innerHTML='<button onclick=say(1) style=width:99%;height:99px>Log in</button><input id=n aria-label=Email oninput=say(value)>';n.focus()\"></textarea></div>",
            r#"{"op":"fill","value":"Thanks","id":1}"#,
            "gone, none",
        ),
        (
            "field that moves up as another one is left, by id",
            cart,
            r#"[{"op":"fill","value":"0","id":1},{"op":"fill","value":"5","id":2}]"#,
            "gone, Lamp 0",
        ),
    ] {
        cases.push((name.into(), page.into(), ops.into(), want.into()));
    }
    let tags = "<div><span>alpha</span><span>beta</span><input aria-label=Amount onkeydown=\"if(event.key=='Backspace'&&!value){previousElementSibling.remove();say('removed')}\" oninput=say(parentNode.textContent+value)></div>";
    let only_digits = |also: &str| {
        format!("<input aria-label=Amount value=99 onkeydown=\"if(!/\\d|Back/.test(event.key){also})event.preventDefault()\" oninput=say(value)>")
    };
    for (name, page, value, want) in [
        ("tags", tags, "new", "alphabetanew"),
        ("no tags, nothing", tags, "", "none"),
        ("empty", "<input aria-label=Amount value=7 oninput=say('['+value+']')>", "", "[]"),
        ("editable text", "<div contenteditable role=textbox aria-label=Amount style='width:200px;height:20px' oninput=say(textContent)>old</div>", "500", "500"),
        ("empty editable text", "<div contenteditable role=textbox aria-label=Amount style='width:200px;height:20px' oninput=say('['+textContent+']')>old</div>", "", "[]"),
        ("password", "<input type=password aria-label=Amount oninput=say(value)>", "s3cret", "s3cret"),
        ("digits only", &only_digits("&&!event.metaKey&&!event.ctrlKey"), "1234", "1234"),
        ("no other key at all", &only_digits(""), "1234", "it holds `991234` now, 991234"),
        ("comma in a number", "<input type=number step=any aria-label=Amount oninput=say(value)>", "12,50", "it holds `1250` now, 1250"),
        ("two numbers in one", "<input type=number step=any aria-label=Amount oninput=say('['+value+']')>", "5-10", "it holds `` now, []"),
        ("no number", "<input type=number step=any aria-label=Amount oninput=say('['+value+']')>", "1.2.3", "it holds `1.23` now, [1.23]"),
        ("number with cents", "<input type=number step=any aria-label=Amount oninput=say('['+value+']')>", "1234.56", "[1234.56]"),
        ("other notation of a number", "<input type=number step=any aria-label=Amount oninput=say(value)>", "12.50", "12.50"),
        ("a colour", "<input type=color value='#ff0000' aria-label=Amount oninput=say(value)>", "#00ff00", "`fill` needs a text field, none"),
        ("limited length", "<input maxlength=4 aria-label=Amount oninput=say(value)>", "123456", "it holds `1234` now, 1234"),
        ("mask", "<input aria-label=Amount oninput=\"const d=value.replace(/\\D/g,'');value=`(${d.slice(0,3)}) ${d.slice(3,6)}-${d.slice(6)}`;say(value)\">", "5551234567", "(555) 123-4567"),
        ("put back by the page", "<input aria-label=Amount value=7 oninput=\"value=7;say('refused')\">", "8", "it holds `7` now, refused"),
        (
            "long",
            "<textarea aria-label=Amount oninput=say(value.length)></textarea>",
            long,
            "30000",
        ),
        (
            "that cuts zeros off",
            "<input aria-label=Amount oninput='value=+value;say(value)'>",
            "02134",
            "it holds `2134` now, 2134",
        ),
        (
            "with only a sign",
            "<input aria-label=Amount oninput=\"value='';say('refused')\">",
            "+",
            "it holds `` now, refused",
        ),
        (
            "inside the control",
            "<div role=textbox aria-label=Amount tabindex=0 onfocus=firstChild.focus()><input oninput=say(value)></div>",
            "8",
            "8",
        ),
        (
            "a click opens something else", "<input aria-label=Amount onclick=\"p.hidden=false;q.focus();say(+(out.textContent.replace('none',0))+1)\"><div id=p hidden><input id=q></div>", "8", "something else took the focus, so nothing was typed, 1"),
    ] {
        cases.extend(both(&format!("fill {name}"), page, fill(value), amount, want));
    }

    for (name, page, on, want) in [
        ("that the page keeps as it is", "<input type=checkbox aria-label=Accept onclick=\"event.preventDefault();say('asked')\">", true, "it was clicked, but is still not checked, asked"),
        ("that takes a moment", "<input type=checkbox aria-label=Accept onclick=\"event.preventDefault();setTimeout(()=>{checked=true;say('on')},200)\">", true, "on"),
        ("the chosen one of several", "<input type=radio name=p aria-label=Accept checked onclick=say('clicked')><input type=radio name=p aria-label=Other>", false, "it was clicked, but is still checked, clicked"),
        ("done already", "<input type=checkbox aria-label=Accept checked onclick=say('clicked')>", true, "none"),
        ("some of all", "<button role=checkbox aria-checked=mixed aria-label=Accept onclick=\"ariaChecked='true';say('on')\">x</button>", true, "on"),
        ("some of all, native", "<input type=checkbox aria-label=Accept onclick=say(checked)><script>document.querySelector('input').indeterminate=true</script>", true, "true"),
        ("link of a filter", "<a role=checkbox aria-checked=false aria-label=Accept href=/frame>Nike</a>@@FRAME@@<p id=out>there</p>", true, "there"),
        ("switch", "<button role=switch aria-checked=false aria-label=Accept onclick=\"this.ariaChecked='true';say('on')\">x</button>", true, "on"),
    ] {
        let target = if name == "switch" { accept.replace("input", "switch") } else { accept.to_string() };
        cases.extend(both(&format!("check {name}"), page, tick(on), &target, want));
    }
    check_all(cases).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keys_go_to_the_field_that_is_named() {
    let press =
        |key: &'static str| move |at: &str| format!(r#"{{"op":"key_press","key":"{key}",{at}}}"#);
    // The first key names the field, the others go where the focus is.
    let keys = |keys: &'static str| {
        move |at: &str| {
            let keys = keys.chars().enumerate().map(|(i, key)| {
                let at = if i == 0 {
                    format!(",{at}")
                } else {
                    String::new()
                };
                format!(r#"{{"op":"key_press","key":"{key}"{at}}}"#)
            });
            format!("[{}]", keys.collect::<Vec<_>>().join(","))
        }
    };
    let each = |keys: &'static str| {
        move |at: &str| {
            let keys = keys
                .chars()
                .map(|key| format!(r#"{{"op":"key_press","key":"{key}",{at}}}"#));
            format!("[{}]", keys.collect::<Vec<_>>().join(","))
        }
    };
    let due = r#""role":"input","label":"Due""#;
    let date = "<input type=date aria-label=Due value=2020-02-02 onchange=say(value)>";
    let time = "<input type=time aria-label=Due onkeydown=say('key='+event.key)>";
    let text = "<input aria-label=Due onkeydown=say('key='+event.key)>";
    let fill = |at: &str| format!(r#"{{"op":"fill","value":"2026-12-31",{at}}}"#);
    let mut cases = Vec::new();
    cases.extend(both("text", text, press("1"), due, "key=1"));
    // Chrome on Linux reloads the page on F5.
    cases.extend(both("function key", text, press("F2"), due, "key=F2"));
    // 46 is the number of Delete, and of the point as a character.
    let point = "<input aria-label=Due onkeydown=\"if(event.keyCode==46){value='';event.preventDefault()}\" oninput=say(value)>";
    cases.extend(both("point", point, keys("1.5"), due, "1.5"));
    // The same in all orders of day and month.
    cases.extend(both("date", date, keys("11112011"), due, "2011-11-11"));
    cases.extend(both(
        "date, named each time",
        date,
        each("11112011"),
        due,
        "2011-11-11",
    ));
    cases.extend(both("time", time, press("1"), due, "key=1"));
    cases.extend(both(
        "fill a date",
        date,
        fill,
        due,
        "a date or time takes one `key_press` for each digit, none",
    ));
    check_all(cases).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_does_not_act_on_what_another_step_put_there() {
    // The rows stay the same elements and get other texts when the list is scrolled.
    let list = "<div id=box style='height:200px;overflow:auto;position:relative'></div><script>
box.innerHTML = '<div style=\"height:6000px\"></div><table id=t style=\"position:absolute;top:0\">' + '<tr style=\"height:30px\"><td></td><td><button>Credit</button></td></tr>'.repeat(14) + '</table>';
const draw = () => { const first = Math.floor(box.scrollTop / 30); t.style.top = first * 30 + 'px'; [...t.rows].forEach((r, i) => r.cells[0].textContent = 'INV-' + (first + i + 1)) };
let done = []; t.onclick = e => { if (e.target.tagName == 'BUTTON') { done.push(e.target.closest('tr').cells[0].textContent); say(done.join(' ')) } };
box.onscroll = draw; draw();
</script>";
    let credit = |n: u32| {
        click(&format!(
            r#""role":"button","label":"Credit","row":{{"1":"INV-{n}"}}"#
        ))
    };
    let go = click(r#""role":"button","label":"Go""#);
    let archive = click(r#""role":"button","label":"Archive""#);
    check(&[
        (
            "id in a list that another step has scrolled",
            list,
            &format!(r#"[{},{{"op":"click","id":3}}]"#, credit(13)),
            "its row says something else since the page was scrolled, INV-13",
        ),
        (
            "id in a list that no step has scrolled",
            list,
            &format!(r#"[{},{{"op":"click","id":3}}]"#, credit(2)),
            "INV-2 INV-3",
        ),
        (
            "one of two look-alikes goes away",
            "<button onclick=\"say('went');setTimeout(()=>first.remove(),150)\">Go</button><button id=first onclick=say('first')>Archive</button><button onclick=say('second')>Archive</button>",
            &format!("[{go},{archive}]"),
            "2 matches, went",
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approval_is_only_for_what_it_names() {
    // `outcome` gives the approval for what the first run found. The page changes after that, as
    // the mouse arrives.
    let table = "<table><tr><th>User</th><th>Company</th><th></th></tr><tr><td id=who>lee</td><td>Acme</td><td><button onclick=say(who.textContent)>Delete</button></td></tr></table>";
    let change =
        "<script>addEventListener('mousemove',()=>who.textContent='kim',{once:true})</script>";
    let delete = |row: &str| format!(r#""role":"button","label":"Delete"{row}"#);
    check(&[
        (
            "the heading changes",
            &format!(
                "<h2 id=who>lee</h2><button onclick=say(who.textContent)>Delete</button>{change}"
            ),
            &delete(""),
            "asks again, none",
        ),
        (
            "a cell changes that the target does not name",
            &format!("{table}{change}"),
            &delete(r#","row":{"Company":"Acme"}"#),
            "asks again, none",
        ),
        (
            "the cell changes that the target names",
            &format!("{table}{change}"),
            &delete(r#","row":{"User":"lee"}"#),
            "0 matches, none",
        ),
        ("nothing changes", table, &delete(""), "lee"),
        (
            "another row says the same but has no such button",
            "<h2>Sessions</h2><table><tr><th>Browser</th><th>Place</th><th></th></tr><tr><td>Chrome on macOS</td><td>Berlin</td><td></td></tr><tr><td>Chrome on macOS</td><td>Berlin</td><td><button onclick=say('deleted')>Delete</button></td></tr></table>",
            &delete(""),
            "deleted",
        ),
        (
            "a step before it is in a row that is there twice",
            "<h2>Team</h2><button onclick=say('deleted')>Delete selected</button><table><tr><th></th><th>Name</th></tr><tr><td></td><td>Lee Park</td></tr><tr><td><input type=checkbox aria-label='Select Lee Park'></td><td>Lee Park</td></tr></table>",
            r#"[{"op":"check","checked":true,"target":{"role":"input","label":"Select Lee Park"}},{"op":"click","target":{"role":"button","label":"Delete selected"}}]"#,
            "deleted",
        ),
        (
            "refused at first, so it was not used",
            "<button onclick=say('deleted')>Delete</button><script>const b=document.querySelector('button');addEventListener('mousedown',()=>b.textContent='Wait',{once:true});addEventListener('mouseup',()=>b.textContent='Delete')</script>",
            &delete(""),
            "deleted",
        ),
    ])
    .await;
}

/// The page changes when the mouse arrives, which is after it was read and before the click.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_that_changes_as_the_mouse_arrives_is_read_again() {
    check(&[
        (
            "rows swap",
            "<table><tr><th>User</th><th></th></tr><tr><td>lee</td><td><button>Offboard</button></td></tr><tr><td>kim</td><td><button>Offboard</button></td></tr></table><script>const cells=[...document.querySelectorAll('td:first-child')];document.querySelectorAll('button').forEach((b,i)=>b.onclick=()=>say(cells[i].textContent));addEventListener('mousemove',()=>{cells[0].textContent='kim';cells[1].textContent='lee'},{once:true})</script>",
            r#""role":"button","label":"Offboard","row":{"User":"lee"}"#,
            "lee",
        ),
        (
            "names beside the buttons swap",
            "<style>span{display:inline-block;width:90px}</style><span id=a>Call lee</span><button aria-labelledby=a onclick=say(a.textContent)>x</button><span id=b>Call kim</span><button aria-labelledby=b onclick=say(b.textContent)>x</button><script>addEventListener('mousemove',()=>{a.textContent='Call kim';b.textContent='Call lee'},{once:true})</script>",
            r#""role":"button","label":"Call lee""#,
            "Call lee",
        ),
        (
            // Below the fold, so the page is scrolled when the click position is checked.
            "control moves",
            "<div style='height:3000px'></div><div id=gap></div><button onclick=say('archive')>Archive</button><br><button onclick=say('delete')>Delete</button><div style='height:3000px'></div><script>addEventListener('mousemove',()=>gap.style.height='22px',{once:true})</script>",
            r#""role":"button","label":"Delete""#,
            "delete",
        ),
        (
            // htmx, WooCommerce: new elements, and other records in the old places.
            "list is drawn anew, fill by id",
            "<div id=l></div><script>const draw=names=>l.innerHTML=names.map(n=>`<p>${n} <input aria-label=Amount oninput=\"say('${n} '+value)\"></p>`).join('');draw(['lee','kim']);addEventListener('mousemove',()=>draw(['kim','lee']),{once:true})</script>",
            r#"{"op":"fill","value":"5","id":1}"#,
            "gone, none",
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reports_and_dialogs_are_read_as_a_person_sees_them() {
    let credit = |row: &str| format!(r#""role":"button","label":"Credit","row":{{{row}}}"#);
    // Ant Design: a header with groups, and the first column stays in view. Nothing is scrolled yet.
    let people = [
        ("Ann", "Lee", "Kim"),
        ("Kim", "Max", "Lee"),
        ("Lee", "Ann", "Max"),
        ("Max", "Kim", "Ann"),
    ];
    let lines: String = people
        .iter()
        .map(|(owner, reviewer, approver)| format!("<tr><td class=fix>{owner}</td><td>{reviewer}</td><td>{approver}</td><td>Open</td><td>1 May</td><td><button onclick=say('{owner}')>Credit</button></td></tr>"))
        .collect();
    let fixed = format!("<style>table{{table-layout:fixed;width:900px;border-spacing:0}}td,th{{height:40px;padding:0;background:#fff}}.fix{{position:sticky;left:0;z-index:1}}</style><div style='width:600px;overflow-x:auto'><table><colgroup>{}</colgroup><thead><tr><th rowspan=2 class=fix>Owner</th><th colspan=2>Checked by</th><th rowspan=2>State</th><th rowspan=2>Due</th><th rowspan=2></th></tr><tr><th>Reviewer</th><th>Approver</th></tr></thead><tbody>{lines}</tbody></table></div>", "<col style=width:150px>".repeat(6));
    // A report with subtotals.
    let line = |id: &str, supplier: &str| {
        format!("<tr><td>{id}</td><td>{supplier}</td><td>10</td><td>12</td><td><button onclick=say('{id}')>Credit</button></td></tr>")
    };
    let total = |month: &str| {
        format!("<tr><th colspan=2>Total {month}</th><th>15</th><th>18</th><th></th></tr>")
    };
    let report = format!("<table><thead><tr><th rowspan=2>Invoice</th><th rowspan=2>Supplier</th><th colspan=2>Amount</th><th rowspan=2></th></tr><tr><th>Net</th><th>Gross</th></tr></thead><tbody>{}{}{}{}{}{}</tbody></table>",
        line("INV-1", "Acme"), line("INV-2", "Bolt"), total("June"), line("INV-3", "Acme"), line("INV-4", "Cole"), total("July"));
    let tasks = |second: &str| {
        format!("<style>.wide{{display:none}}.glyphicon::before{{content:'\\2713'}}</style><table><tr><th>Task</th><th>Assignee</th><th></th></tr><tr><td>1</td><td><span class=wide>Assignee</span>Ann</td><td><button onclick=say(1)>Credit</button></td></tr><tr><td>2</td><td>{second}</td><td><button onclick=say(2)>Credit</button></td></tr></table>")
    };
    // DaisyUI and Bootstrap 3 put the button that closes a dialog before its title.
    let behind = "<main><h1>Team</h1><section><h2>Members</h2><button onclick=say('members')>Invite</button></section><section><h2>Danger zone</h2><button onclick=say('team')>Delete team</button></section></main>";
    let native = format!("{behind}<dialog id=d><div class=modal-box><form method=dialog><button onclick=say('closed')>Close</button></form><h2>Invite people</h2><p>They get a mail.</p></div></dialog><script>onload=()=>d.showModal()</script>");
    let bootstrap = format!("{behind}<div role=dialog class=modal style='position:fixed;inset:0;background:#fff'><div class=modal-content><div class=modal-header><button onclick=say('closed')>Close</button><h4>Invite people</h4></div><div class=modal-body><p>They get a mail.</p></div></div></div>");
    let close = r#""role":"button","label":"Close","under":"Invite people""#;
    // Ant Design, Vuetify, PrimeVue: the title of a dialog is no heading, but its parts have some.
    let drawer = |brand: &str| {
        format!("<h1>Shoes</h1><div role=dialog aria-label=Filters style='position:fixed;inset:0;background:#fff'><div><span>Filters</span><button onclick=say('all')>Clear</button></div><h3>Brand</h3>{brand}<h3>Size</h3><button onclick=say('size')>Clear</button></div>")
    };
    let clear = r#""role":"button","label":"Clear","under":"Brand""#;
    let modal = "<h1>Orders</h1><div role=dialog aria-labelledby=rc style='position:fixed;inset:0;background:#fff'><button aria-label=Close>x</button><div id=rc>New order</div><label for=a>Name</label><input id=a oninput=say('customer')><h4>Shipping address</h4><label><input type=checkbox checked> Same as customer</label></div>";
    let ticked = "<label style='position:relative'><input type=checkbox checked style='position:absolute;opacity:0'><span style='display:inline-block;width:16px;height:16px;background:#1677ff'></span></label>";
    // AG Grid: a pinned column is a part of its own, and `rowSpan` lays a cell over the rows below.
    let cell = |role: &str, x: i32, rows: i32, text: &str| {
        format!("<div role={role} style='position:absolute;left:{x}px;width:120px;height:{}px;z-index:{rows};background:#fff'>{text}</div>", 40 * rows)
    };
    let part = |rows: &[String]| {
        let lines = rows.iter().enumerate();
        let lines: String = lines.map(|(n, cells)| format!("<div role=row style='position:absolute;top:{}px;width:100%;height:40px'>{cells}</div>", 40 * n)).collect();
        format!(
            "<div role=rowgroup style='position:relative;height:{}px'>{lines}</div>",
            40 * rows.len()
        )
    };
    let show = |(time, rows, show): (&str, i32, &str)| {
        let button = format!("<button onclick=\"say('{time}')\">Credit</button>");
        cell("gridcell", 0, rows, show) + &cell("gridcell", 120, 1, &button)
    };
    let grid = [
        part(&[cell("columnheader", 0, 1, "Time")]),
        part(&[cell("columnheader", 0, 1, "Show") + &cell("columnheader", 120, 1, "")]),
        part(&["8:00", "9:00", "10:00"].map(|time| cell("gridcell", 0, 1, time))),
        part(&[("8:00", 1, "News"), ("9:00", 2, "Film"), ("10:00", 1, "")].map(show)),
    ];
    let grid = format!(
        "<div role=grid style='display:grid;grid-template-columns:120px 240px'>{}</div>",
        grid.concat()
    );
    // Each part of an order has the columns that it needs.
    let order = format!("<table><tr><th colspan=2>Product</th><th>Qty</th><th>Price</th><th></th></tr>{}<tr><th>Service</th><th>Technician</th><th>Hours</th><th colspan=2>Rate</th></tr><tr><td>Assembly</td><td>Kim</td><td>3</td><td>60</td><td><button onclick=say('assembly')>Credit</button></td></tr></table>", line("P-1", "Lamp"));
    let months = format!("<table><tr><th>Invoice</th><th>Supplier</th><th>Net</th><th>Gross</th><th></th></tr><tr><td colspan=5>June</td></tr>{}{}<tr><td colspan=5>July</td></tr>{}</table>", line("INV-1", "Acme"), total("June"), line("INV-2", "Acme"));
    let parts = format!("<table><tr><th>Invoice</th><th>Supplier</th><th>Net</th><th colspan=2>Gross</th></tr>{}{}<tr><th colspan=2>July</th><th></th><th></th><th></th></tr>{}</table>", line("INV-1", "Acme"), total("June"), line("INV-2", "Acme"));
    check(&[
        (
            "grouped header, column scrolled exactly under a fixed one",
            &fixed,
            &credit(r#""Owner":"Kim""#),
            "Kim",
        ),
        (
            "grouped header, name of the column under the fixed one",
            &fixed,
            &credit(r#""Approver":"Lee""#),
            "Kim",
        ),
        (
            "subtotals under a header of two lines, twice",
            &report,
            &credit(r#""Supplier":"Acme""#),
            "2 matches, none",
        ),
        (
            "subtotals under a header of two lines, after",
            &report,
            &credit(r#""Invoice":"INV-3""#),
            "INV-3",
        ),
        (
            "empty cell with a column name for narrow screens",
            &tasks("<span class=wide>Assignee</span>"),
            &credit(r#""Assignee":"""#),
            "2",
        ),
        (
            "native dialog, close button first",
            &native,
            close,
            "closed",
        ),
        (
            "modal of Bootstrap 3, close button first",
            &bootstrap,
            close,
            "closed",
        ),
        (
            "dialog with a button after its title and a heading in it",
            "<h1>Orders</h1><div role=dialog style='position:fixed;inset:0;background:#fff'><h2>Edit order</h2><button onclick=say('closed')>Close</button><h3>Shipping</h3><button onclick=say('cleared')>Clear</button></div>",
            r#""role":"button","label":"Close","under":"Edit order""#,
            "closed",
        ),
        (
            "dialog with two buttons before its title",
            &native.replace("<button", "<button type=button>Back</button><button"),
            close,
            "closed",
        ),
        (
            "icon of Bootstrap 3 in a cell",
            &tasks("<span class='glyphicon glyphicon-ok'></span>"),
            &credit(r#""Assignee":"""#),
            "0 matches, none",
        ),
        (
            "box that a library draws itself, ticked, in a cell",
            &tasks(ticked),
            &credit(r#""Assignee":"""#),
            "0 matches, none",
        ),
        (
            "lines of a style sheet in an empty cell",
            &format!("<style>td{{position:relative}}td::before{{content:'';position:absolute;left:0;height:20px;width:1px;background:#ccc}}p::before{{content:'';display:inline-block;height:20px}}</style>{}", tasks("<p></p>")),
            &credit(r#""Assignee":"""#),
            "2",
        ),
        (
            "picture of a style sheet in a cell",
            &format!("<style>b::before{{content:'';display:inline-block;width:16px;height:16px;background:#1677ff}}</style>{}", tasks("<b></b>")),
            &credit(r#""Assignee":"""#),
            "0 matches, none",
        ),
        (
            "image of a style sheet in a cell",
            &format!("<style>b::before{{content:url(\"data:image/svg+xml,<svg xmlns='http://www.w3.org/2000/svg' width='16' height='16'/>\")}}</style>{}", tasks("<b></b>")),
            &credit(r#""Assignee":"""#),
            "0 matches, none",
        ),
        (
            "word of a style sheet in an empty cell",
            &format!("<style>td:empty::before{{content:'\u{7121}'}}</style>{}", tasks("")),
            &credit(r#""Assignee":"""#),
            "2",
        ),
        (
            "dash of a style sheet in an empty cell",
            &format!("<style>td:empty::before{{content:'\\2014'}}</style>{}", tasks("")),
            &credit(r#""Assignee":"""#),
            "2",
        ),
        (
            "dialog whose title is no heading, nothing under the first one",
            &drawer(""),
            clear,
            "0 matches, none",
        ),
        (
            "dialog whose title is no heading",
            &drawer("<button onclick=say('brand')>Clear</button>"),
            clear,
            "brand",
        ),
        (
            "field before the first heading of a dialog",
            modal,
            r#"{"op":"fill","value":"Kim","target":{"role":"input","label":"Name","under":"Shipping address"}}"#,
            "0 matches, none",
        ),
        (
            "merged cell beside a pinned column, row above it",
            &grid,
            &credit(r#""Time":"8:00","Show":"Film""#),
            "0 matches, none",
        ),
        (
            "merged cell beside a pinned column",
            &grid,
            &credit(r#""Show":"News""#),
            "8:00",
        ),
        (
            "section with columns of its own",
            &order,
            &credit(r#""Service":"Assembly""#),
            "assembly",
        ),
        (
            "section with columns of its own, column of the first one",
            &order,
            &credit(r#""Price":"60""#),
            "0 matches, none",
        ),
        (
            "subtotal and group row with as many cells as the header",
            &parts,
            &credit(r#""Supplier":"Acme""#),
            "2 matches, none",
        ),
        (
            "name of a group below the header of another section",
            "<table><tbody><tr><th>Item</th><th>Code</th><th>Reason</th><th></th></tr><tr><td>Lamp</td><td>7</td><td>Old</td><td></td></tr></tbody><tbody><tr><th>Service</th><th colspan=2>Technician</th><th></th></tr><tr><td colspan=4>Closed</td></tr><tr><td>Paint</td><td>Ann</td><td>Lee</td><td><button onclick=say('paint')>Credit</button></td></tr></tbody></table>",
            &credit(r#""Service":"Paint""#),
            "paint",
        ),
        (
            "name of the next group after a subtotal",
            &months,
            &credit(r#""Supplier":"Acme""#),
            "2 matches, none",
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dialog_of_the_page_stops_the_batch_unless_it_was_expected() {
    let ask = "<button onclick=\"document.getElementById('out').textContent=confirm('Delete  INV-1?')?'deleted':'kept'\">Remove</button>";
    let tell = "<button onclick=\"alert('Saved');document.getElementById('out').textContent='told'\">Save</button>";
    let click = r#"{"op":"click","target":{"role":"button","label":"Remove"}}"#;
    let with = |dialog: &str| click.replace("\"op\"", &format!("\"dialog\":\"{dialog}\",\"op\""));
    check(&[
        (
            "confirm nobody expected",
            ask,
            click,
            "Dialog { kind: \"confirm\", message: \"Delete  INV-1?\" }, kept",
        ),
        (
            "confirm that was expected",
            ask,
            &with("delete INV-1?"),
            "deleted",
        ),
        (
            "confirm for another record",
            ask,
            &with("Delete INV-10?"),
            "Dialog { kind: \"confirm\", message: \"Delete  INV-1?\" }, kept",
        ),
        (
            "message",
            tell,
            r#"{"op":"click","target":{"role":"button","label":"Save"}}"#,
            "Dialog { kind: \"alert\", message: \"Saved\" }, told",
        ),
        (
            "a dialog of an earlier step is not kept",
            &format!("{ask}{}", tell.replace("alert('Saved');", "")),
            &format!(
                "[{},{}]",
                with("Delete INV-1?"),
                r#"{"op":"click","target":{"role":"button","label":"Save"}}"#
            ),
            "told",
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn options_of_a_list_box_can_be_clicked_and_its_button_says_what_is_chosen() {
    // As Radix and MUI build it: a button with the value in it, and the list elsewhere in the page.
    let page = "<button role=combobox aria-label=Size aria-expanded=false onclick=\"document.getElementById('l').hidden=false\"><span id=v>Red</span></button><div id=l role=listbox hidden><div role=option onclick=\"v.textContent=this.textContent;this.parentNode.hidden=true;document.getElementById('out').textContent='blue'\">Blue</div><div role=option aria-selected=true>Red</div></div>";
    check(&[(
        "list box beside its button",
        page,
        r#"[{"op":"click","target":{"role":"select","label":"Size"}},{"op":"click","target":{"role":"menu_item","label":"Blue"}}]"#,
        "blue",
    )])
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn virtualized_select_options_without_role_option_can_be_picked() {
    // Mirrors rc-select / Ant Design v6 virtualized <Select>:
    // - combobox input sets aria-expanded="true" + aria-controls="vlist"
    // - popup has a 0x0 overflow:hidden SR role="listbox" id="vlist" alongside a visible sibling
    //   list whose option rows are clickable <div>s carrying only aria-disabled (no role="option").
    let page = concat!(
        "<style>.dd{position:absolute;top:50px;left:10px;width:140px;overflow:hidden;background:#fff}",
        ".sr{width:0;height:0;overflow:hidden}",
        ".opt{height:32px;line-height:32px;cursor:pointer}",
        ".hdr{height:24px;line-height:24px;color:#666}</style>",
        "<input role=combobox aria-label=User aria-expanded=false aria-controls=vlist readonly ",
        "onclick=\"this.setAttribute('aria-expanded','true');document.getElementById('dd').hidden=false\">",
        "<div id=dd class=dd hidden><div>",
        "<div id=vlist class=sr role=listbox>",
        "<div role=option aria-label=Jack aria-selected=false>jack</div>",
        "<div role=option aria-label=Lucy aria-selected=true>lucy</div>",
        "</div>",
        "<div><div class=hdr>Team</div>",
        "<div class=opt aria-disabled=false onclick=\"document.getElementById('out').textContent='jack';document.getElementById('dd').hidden=true\"><div>Jack</div></div>",
        "<div class=opt aria-disabled=false onclick=\"document.getElementById('out').textContent='lucy'\"><div>Lucy</div></div>",
        "<div class=opt aria-disabled=true onclick=\"document.getElementById('out').textContent='bad'\"><div>Disabled</div></div>",
        "</div></div></div>"
    );
    check(&[
        (
            "pick virtualized Jack option",
            page,
            r#"[{"op":"click","target":{"role":"select","label":"User"}},{"op":"click","target":{"role":"menu_item","label":"Jack"}}]"#,
            "jack",
        ),
        (
            "refuse disabled virtualized option",
            page,
            r#"[{"op":"click","target":{"role":"select","label":"User"}},{"op":"click","target":{"role":"menu_item","label":"Disabled"}}]"#,
            "TargetDisabled { id: 2 }, none",
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_of_the_page_before_does_not_slow_down_the_next_clicks() {
    let page = "<script>const again=location.search;fetch('/endless')</script><button onclick=\"again?document.getElementById('out').textContent='done':location='/?2'\">Next</button>";
    let page = page.replace("fetch('/endless')", "again||fetch('/endless')");
    let click = r#"{"op":"click","target":{"role":"button","label":"Next"}}"#;
    check(&[(
        "request without an end",
        &page,
        &format!("[{click},{click}]"),
        "done",
    )])
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_form_is_filled_whole_or_not_at_all() {
    let page = "<form onsubmit=\"return false\" oninput=\"document.getElementById('out').textContent=[a.value,b.value,c.checked].join(' ')\"><label>Name <input id=a></label><label>Country <select id=b><option>Oslo<option value=it>Rome</select></label><label><input type=checkbox id=c> Company</label></form>";
    let fill = |last: &str| {
        format!(
            r#"{{"op":"fill_form","fields":[{{"label":"Name","value":"Ana"}},{{"label":"Country","value":"Rome"}},{last}]}}"#
        )
    };
    let company = fill(r#"{"label":"Company","checked":true}"#);
    let card = fill(r#"{"label":"Card number","value":"4242"}"#);
    let in_frame =
        format!("{page}<iframe src=CROSS></iframe>@@FRAME@@<label>Card number <input></label>");
    let blocked = "\"Card number\" belongs to another site, so a person has to fill it in. Call takeover_start, none";
    check(&[
        ("whole form", page, &format!("[{company}]"), "Ana it true"),
        (
            "card field of a payment provider",
            &in_frame,
            &format!("[{card}]"),
            blocked,
        ),
    ])
    .await;
}
