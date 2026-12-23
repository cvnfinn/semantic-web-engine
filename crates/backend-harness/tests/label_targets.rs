//! Ops addressed by `target` (role, label, row, heading) instead of a node id.

use action_policy::{execute_batch, ActionOp, BatchExecutionResult, SafetyPolicy};
use backend_harness::HarnessBackend;
use backend_trait::{EngineBackend, EngineCommand};
use diff_engine::SettleDiffEngine;
use extractor::SemanticExtractor;
use serde_json::{json, Value};

struct Page {
    backend: HarnessBackend,
    extractor: SemanticExtractor,
    diff: SettleDiffEngine,
    policy: SafetyPolicy,
}

impl Page {
    fn new(body: &str) -> Self {
        let mut page = Self {
            backend: HarnessBackend::default(),
            extractor: SemanticExtractor::default(),
            diff: SettleDiffEngine::default(),
            policy: SafetyPolicy::default(),
        };
        page.show(body);
        page
    }

    fn show(&mut self, body: &str) {
        let html = format!(
            "<!DOCTYPE html><html><head><style>td,th{{width:200px}}</style></head>\
             <body style=\"margin:0;background:#ffffff;\"><main>{body}<p id=\"out\">nothing</p></main></body></html>"
        );
        self.backend
            .load_html("https://shop.example/", &html)
            .unwrap();
    }

    fn act(&mut self, ops: Value) -> BatchExecutionResult {
        self.act_approved(ops, None)
    }

    fn act_approved(&mut self, ops: Value, token: Option<&str>) -> BatchExecutionResult {
        let ops: Vec<ActionOp> = serde_json::from_value(ops).expect("valid ops");
        execute_batch(
            &mut self.backend,
            &mut self.extractor,
            &mut self.diff,
            &mut self.policy,
            &ops,
            token,
            100,
        )
        .unwrap()
    }

    /// What the page's `out` paragraph says, wherever it is on the page.
    fn out(&mut self) -> String {
        let boxes = self.backend.layout_frame().unwrap().boxes;
        let p = boxes
            .iter()
            .position(|b| b.id_attr.as_deref() == Some("out"))
            .unwrap();
        boxes
            .iter()
            .enumerate()
            .filter(|(i, b)| *i == p || b.parent == Some(p))
            .map(|(_, b)| b.text.trim())
            .collect()
    }
}

fn halt(res: &BatchExecutionResult) -> Value {
    serde_json::to_value(&res.halt).unwrap()
}

fn button(label: &str, says: &str) -> String {
    format!("<button data-action=\"set-text:out:{says}\">{label}</button>")
}

fn invoices() -> String {
    let row = |id: &str| {
        format!(
            "<tr><td>{id}</td><td>Acme Corp</td><td>{}</td></tr>",
            button("Credit", id)
        )
    };
    format!(
        "<table><thead><tr><th>Invoice</th><th>Supplier</th><th></th></tr></thead><tbody>{}{}{}</tbody></table>",
        row("INV-100"),
        row("INV-10"),
        row("INV-101")
    )
}

#[test]
fn row_picks_the_button_whose_cell_is_exactly_the_value() {
    let mut page = Page::new(&invoices());
    let res = page.act(json!([
        {"op": "click", "target": {"role": "button", "label": "Credit", "row": {"Invoice": "INV-10"}}}
    ]));
    assert_eq!(halt(&res), Value::Null);
    assert_eq!(page.out(), "INV-10");
}

#[test]
fn row_matches_only_the_named_column() {
    let mut page = Page::new(&invoices());
    let res = page.act(json!([
        {"op": "click", "target": {"role": "button", "label": "Credit", "row": {"Supplier": "INV-10"}}}
    ]));
    assert_eq!(halt(&res)["reason"], "target_not_unique");
    assert_eq!(halt(&res)["matches"], 0);
    // The rows that do have this button, so the caller can correct the target.
    assert_eq!(
        halt(&res)["candidates"][0]["row"],
        json!({"Invoice": "INV-10", "Supplier": "Acme Corp"})
    );
    assert_eq!(page.out(), "nothing");
}

#[test]
fn row_reads_a_cell_that_holds_a_link() {
    let mut page = Page::new(&format!(
        "<table><tr><th>User</th><th></th></tr>\
         <tr><td><a href=\"/lee.m\">lee.m</a></td><td>{}</td></tr>\
         <tr><td><a href=\"/lee\">lee</a></td><td>{}</td></tr></table>",
        button("Offboard", "lee.m"),
        button("Offboard", "lee")
    ));
    page.act(json!([
        {"op": "click", "target": {"role": "button", "label": "Offboard", "row": {"User": "lee"}}}
    ]));
    assert_eq!(page.out(), "lee");
}

#[test]
fn a_repeated_label_stops_the_batch_and_names_the_headings() {
    let mut page = Page::new(&format!(
        "<h2>Review credit</h2>{}<h2>Site feedback</h2>{}",
        button("Submit", "credit"),
        button("Submit", "feedback")
    ));
    let res = page.act(json!([{"op": "click", "target": {"role": "button", "label": "Submit"}}]));
    assert_eq!(res.completed, 0);
    assert_eq!(
        halt(&res),
        json!({
            "reason": "target_not_unique",
            "target": {"role": "button", "label": "Submit"},
            "matches": 2,
            "candidates": [
                {"role": "button", "label": "Submit", "under": "Review credit"},
                {"role": "button", "label": "Submit", "under": "Site feedback"}
            ]
        })
    );
    assert_eq!(page.out(), "nothing");
}

#[test]
fn a_candidate_can_be_sent_back_as_the_target() {
    let mut page = Page::new(&format!(
        "<h2>Review credit</h2>{}<h2>Site feedback</h2>{}",
        button("Submit", "credit"),
        button("Submit", "feedback")
    ));
    let res = page.act(json!([{"op": "click", "target": {"role": "button", "label": "Submit"}}]));
    let second = halt(&res)["candidates"][1].clone();
    page.act(json!([{"op": "click", "target": second}]));
    assert_eq!(page.out(), "feedback");
}

#[test]
fn a_target_below_the_fold_is_scrolled_to_and_clicked() {
    let mut page = Page::new(&format!(
        "<div style=\"height:2000px\">tall</div>{}",
        button("Submit", "clicked")
    ));
    let res = page.act(json!([{"op": "click", "target": {"role": "button", "label": "Submit"}}]));
    assert_eq!(halt(&res), Value::Null);
    assert_eq!(page.out(), "clicked");
    assert!(res.latest_frame.viewport.scroll_y_px > 0.0);
}

#[test]
fn a_look_alike_below_the_fold_is_counted() {
    let mut page = Page::new(&format!(
        "{}<div style=\"height:2000px\">tall</div>{}",
        button("Submit", "first"),
        button("Submit", "second")
    ));
    let res = page.act(json!([{"op": "click", "target": {"role": "button", "label": "Submit"}}]));
    assert_eq!(halt(&res)["matches"], 2);
    assert_eq!(page.out(), "nothing");
}

#[test]
fn a_look_alike_scrolled_out_of_a_container_is_counted() {
    let mut page = Page::new(&format!(
        "<div style=\"height:200px;overflow-y:auto\">{}<div style=\"height:900px\">tall</div>{}</div>",
        button("Submit", "first"),
        button("Submit", "second")
    ));
    let res = page.act(json!([{"op": "click", "target": {"role": "button", "label": "Submit"}}]));
    assert_eq!(halt(&res)["matches"], 2);
}

#[test]
fn hidden_look_alikes_are_not_counted() {
    let mut page = Page::new(&format!(
        "<div style=\"display:none\">{0}</div><div style=\"opacity:0\">{0}</div>\
         <div style=\"height:1px;width:1px;overflow:hidden\">{0}</div>{1}",
        button("Submit", "hidden"),
        button("Submit", "real")
    ));
    page.act(json!([{"op": "click", "target": {"role": "button", "label": "Submit"}}]));
    assert_eq!(page.out(), "real");
}

#[test]
fn no_match_lists_the_same_label_first_then_the_same_role() {
    let mut page = Page::new(&format!(
        "<h2>Approval</h2>{}<a href=\"/x\">Continue</a>",
        button("Choose schedule", "x")
    ));
    let res = page.act(json!([{"op": "click", "target": {"role": "button", "label": "Continue"}}]));
    assert_eq!(halt(&res)["matches"], 0);
    assert_eq!(
        halt(&res)["candidates"],
        json!([
            {"role": "link", "label": "Continue", "under": "Approval"},
            {"role": "button", "label": "Choose schedule", "under": "Approval"}
        ])
    );
}

#[test]
fn the_control_with_the_nearest_label_is_the_first_candidate() {
    let menu: String = (0..10).map(|n| button(&format!("Menu {n}"), "x")).collect();
    let mut page = Page::new(&format!(
        "{menu}{}<a href=\"/x\">Terms of service and everything else</a>{}",
        button("Save changes", "x"),
        table(&["Invoice"], &[&["INV-1"], &["INV-2"]]).replace("Open", "Issue credit")
    ));
    let mut first = |target: Value| {
        let res = page.act(json!([{"op": "click", "target": target}]));
        assert_eq!(halt(&res)["matches"], 0);
        halt(&res)["candidates"][0].clone()
    };
    let save = first(json!({"role": "button", "label": "Save"}));
    assert_eq!(save["label"], "Save changes");
    // The page map ends a long label with `…`.
    let terms = first(json!({"role": "link", "label": "Terms of service and…"}));
    assert_eq!(terms["label"], "Terms of service and everything else");
    let row = json!({"Invoice": "INV-2"});
    let credit = first(json!({"role": "button", "label": "Credit", "row": row}));
    assert_eq!(credit["label"], "Issue credit");
    assert_eq!(credit["row"], row);
    // Nothing is like an empty label.
    let none = first(json!({"role": "link", "label": ""}));
    assert_eq!(none["role"], "link");
}

#[test]
fn a_control_outside_the_table_can_be_named() {
    let rows = table(&["User"], &[&["lee"], &["kim"]]);
    let mut page = Page::new(&format!("{}{rows}", button("Open", "all")));
    let res = page.act(json!([{"op": "click", "target": {"role": "button", "label": "Open"}}]));
    assert_eq!(halt(&res)["matches"], 3);
    let outside = halt(&res)["candidates"][0].clone();
    assert_eq!(
        outside,
        json!({"role": "button", "label": "Open", "row": {}})
    );
    page.act(json!([{"op": "click", "target": outside}]));
    assert_eq!(page.out(), "all");
}

#[test]
fn a_row_can_be_named_by_its_empty_cell() {
    let rows: &[&[&str]] = &[&["Anna", ""], &["Anna", "anna@a.example"]];
    let mut page = Page::new(&table(&["Name", "Email"], rows));
    let res = page.act(open(json!({"Name": "Anna"})));
    assert_eq!(halt(&res)["matches"], 2);
    let first = halt(&res)["candidates"][0].clone();
    assert_eq!(first["row"], json!({"Name": "Anna", "Email": ""}));
    page.act(json!([{"op": "click", "target": first}]));
    assert_eq!(page.out(), "row 0");
}

#[test]
fn an_approval_names_the_whole_row() {
    let comments = |text: &str| table(&["Author", "Comment"], &[&["Guest", text]]);
    let comments = |text: &str| comments(text).replace("Open", "Delete");
    let (first, second) = ("nice product ".repeat(9), "call me back ".repeat(9));
    let mut page = Page::new(&comments(&first));
    page.policy.require_approval_for_deletions = true;
    let row = json!({"Author": "Guest"});
    let delete =
        json!([{"op": "click", "target": {"role": "button", "label": "Delete", "row": row}}]);
    let asked = halt(&page.act(delete.clone()));
    let summary = asked["pending"]["action_summary"].as_str().unwrap();
    assert!(summary.contains(first.trim()), "{summary}");
    let token = asked["pending"]["token"].as_str().unwrap();
    assert!(page.policy.approve_token(token));
    page.show(&comments(&second));
    let res = page.act_approved(delete, Some(token));
    assert_eq!(halt(&res)["reason"], "approval_required");
    assert_eq!(page.out(), "nothing");
}

#[test]
fn an_approval_for_an_id_ends_with_the_page() {
    let card = |text: &str| format!("<p>{text}</p>{}", button("Delete", text));
    let mut page = Page::new(&card("lee"));
    page.policy.require_approval_for_deletions = true;
    let delete = json!([{"op": "click", "target": {"role": "button", "label": "Delete"}}]);
    let asked = halt(&page.act(delete.clone()));
    let token = asked["pending"]["token"].as_str().unwrap();
    assert!(page.policy.approve_token(token));
    // As the daemon does when a tab goes to another page.
    page.extractor.registry.clear();
    page.show(&card("kim"));
    let res = page.act_approved(delete, Some(token));
    assert_eq!(halt(&res)["reason"], "approval_required");
    assert_eq!(page.out(), "nothing");
}

#[test]
fn fill_and_check_do_not_press_other_controls() {
    let delete = "<button data-action=\"set-text:out:deleted\">Delete account</button>";
    let mut page = Page::new(&format!(
        "{delete}<input type=\"checkbox\" aria-label=\"Agree\" checked>\
         <input type=\"radio\" aria-label=\"Red\"><input type=\"range\" aria-label=\"Size\">\
         <input type=\"file\" aria-label=\"Photo\"><input type=\"date\" aria-label=\"Due\">\
         <select aria-label=\"Tier\"><option>Gold</option></select>"
    ));
    page.policy.require_approval_for_deletions = true;
    let ops = [
        json!({"op": "check", "target": {"role": "button", "label": "Delete account"}, "checked": true}),
        json!({"op": "fill", "target": {"role": "button", "label": "Delete account"}, "value": "x"}),
        json!({"op": "fill", "target": {"role": "input", "label": "Agree"}, "value": "x"}),
        json!({"op": "fill", "target": {"role": "input", "label": "Red"}, "value": "x"}),
        json!({"op": "fill", "target": {"role": "input", "label": "Size"}, "value": "70"}),
        json!({"op": "fill", "target": {"role": "input", "label": "Photo"}, "value": "x"}),
        json!({"op": "fill", "target": {"role": "input", "label": "Due"}, "value": "2026-12-24"}),
        json!({"op": "fill", "target": {"role": "select", "label": "Tier"}, "value": "Gold"}),
        json!({"op": "check", "id": 1, "checked": true}),
        json!({"op": "fill", "id": 1, "value": "x"}),
    ];
    for op in ops {
        let res = page.act(json!([op]));
        assert_eq!(halt(&res)["reason"], "backend_error", "{op}");
        assert_eq!(page.out(), "nothing", "{op}");
        let find = |label: &str| res.latest_frame.nodes.iter().find(|n| n.label == label);
        assert_eq!(find("Agree").unwrap().state.checked, Some(true), "{op}");
    }
}

#[test]
fn controls_inside_a_card_that_is_a_button_get_ids() {
    let mut page = Page::new(&format!(
        "<div role=\"button\" tabindex=\"0\"><h3>Task A</h3>{}</div>",
        button("Delete", "deleted")
    ));
    let res = page.act(json!([]));
    let delete = res.latest_frame.nodes.iter().find(|n| n.label == "Delete");
    let id = delete.unwrap().handle.unwrap();
    page.act(json!([{"op": "click", "id": id}]));
    assert_eq!(page.out(), "deleted");
}

#[test]
fn a_covered_target_reports_what_covers_it() {
    let mut page = Page::new(&format!(
        "{}<div role=\"dialog\" aria-modal=\"true\" aria-label=\"News\" \
         style=\"position:fixed;top:0;left:0;width:100%;height:100%;background:#fff;z-index:9\"><p>Hello</p></div>",
        button("Submit", "clicked")
    ));
    let res = page.act(json!([{"op": "click", "target": {"role": "button", "label": "Submit"}}]));
    assert_eq!(halt(&res)["reason"], "occluded_by");
    assert_eq!(page.out(), "nothing");
}

#[test]
fn labels_ignore_case_and_extra_spaces_but_not_missing_words() {
    let mut page = Page::new(&button("Save   Draft", "saved"));
    let res = page.act(json!([{"op": "click", "target": {"role": "button", "label": "Save"}}]));
    assert_eq!(halt(&res)["matches"], 0);
    page.act(json!([{"op": "click", "target": {"role": "button", "label": "save draft"}}]));
    assert_eq!(page.out(), "saved");
}

#[test]
fn every_op_that_takes_an_id_takes_a_target() {
    let mut page = Page::new(
        "<label for=\"n\">Name</label><input id=\"n\" type=\"text\">\
         <label for=\"s\">Speed</label><select id=\"s\"><option>Slow</option><option>Fast</option></select>\
         <label for=\"c\">Agree</label><input id=\"c\" type=\"checkbox\">",
    );
    let res = page.act(json!([
        {"op": "fill", "target": {"role": "input", "label": "Name"}, "value": "Ada"},
        {"op": "select", "target": {"role": "select", "label": "Speed"}, "value": "Fast"},
        {"op": "check", "target": {"role": "input", "label": "Agree"}, "checked": true},
        {"op": "key_press", "target": {"role": "input", "label": "Name"}, "key": "Tab"}
    ]));
    assert_eq!(halt(&res), Value::Null);
    assert_eq!(res.completed, 4);
    let find = |label: &str| {
        let n = res.latest_frame.nodes.iter().find(|n| n.label == label);
        n.unwrap().clone()
    };
    assert_eq!(find("Name").value.as_deref(), Some("Ada"));
    assert_eq!(find("Speed").value.as_deref(), Some("Fast"));
    assert_eq!(find("Agree").state.checked, Some(true));
}

#[test]
fn approval_is_still_required() {
    let mut page = Page::new(&button("Delete workspace", "deleted"));
    page.policy.require_approval_for_deletions = true;
    let res = page
        .act(json!([{"op": "click", "target": {"role": "button", "label": "Delete workspace"}}]));
    assert_eq!(halt(&res)["reason"], "approval_required");
    assert_eq!(page.out(), "nothing");
}

#[test]
fn searching_the_page_does_not_use_up_handles() {
    let below = (0..50)
        .map(|i| button(&format!("Row {i}"), "x"))
        .collect::<String>();
    let mut page = Page::new(&format!(
        "{}<div style=\"height:2000px\">tall</div>{below}",
        button("Submit", "clicked")
    ));
    page.act(json!([{"op": "click", "target": {"role": "button", "label": "Submit"}}]));
    assert_eq!(page.extractor.registry.next_handle(), 2);
}

#[test]
fn approval_names_the_row_it_is_for() {
    let mut page = Page::new(&invoices().replace("Credit", "Delete"));
    page.policy.require_approval_for_deletions = true;
    let res = page.act(json!([
        {"op": "click", "target": {"role": "button", "label": "Delete", "row": {"Invoice": "INV-10"}}}
    ]));
    // The record, not the `#id`: a table that reuses its rows gives the record another id.
    assert_eq!(
        halt(&res)["pending"]["action_summary"],
        "click destructive control \"Delete\" in row {\"Invoice\": \"INV-10\", \"Supplier\": \"Acme Corp\"}"
    );
}

#[test]
fn an_approval_is_only_for_the_record_it_was_given_for() {
    let users = |name: &str| {
        let button = button("Delete", name);
        format!(
            "<table><tr><th>User</th><th>Company</th><th></th></tr>\
             <tr><td>{name}</td><td>Acme</td><td>{button}</td></tr></table>"
        )
    };
    let cards = |name: &str| format!("<h2>{name}</h2>{}", button("Delete", name));
    let whole_page = json!({"role": "button", "label": "Delete"});
    let company = json!({"role": "button", "label": "Delete", "row": {"Company": "Acme"}});
    for (tabular, target) in [(true, &whole_page), (true, &company), (false, &whole_page)] {
        let body = |name: &str| if tabular { users(name) } else { cards(name) };
        let mut page = Page::new(&body("lee"));
        page.policy.require_approval_for_deletions = true;
        let delete = json!([{"op": "click", "target": target}]);
        let asked = halt(&page.act(delete.clone()));
        let token = asked["pending"]["token"].as_str().unwrap();
        assert!(page.policy.approve_token(token));
        page.show(&body("kim"));
        let res = page.act_approved(delete.clone(), Some(token));
        assert_eq!(halt(&res)["reason"], "approval_required");
        assert_eq!(page.out(), "nothing");
        page.show(&body("lee"));
        page.act_approved(delete, Some(token));
        assert_eq!(page.out(), "lee");
    }
}

#[test]
fn a_halt_says_what_was_looked_for() {
    let mut page = Page::new(&invoices());
    let mut why = |target: Value| {
        let res = page.act(json!([{"op": "click", "target": target}]));
        res.halt.unwrap().short_description()
    };
    let mut target = json!({"role": "button", "label": "Credit"});
    assert_eq!(why(target.clone()), "3 matches for Button \"Credit\"");
    target["row"] = json!({"Invoice": "INV-1"});
    assert_eq!(
        why(target.clone()),
        "0 matches for Button \"Credit\" in that row"
    );
    target["under"] = json!("Bills");
    assert_eq!(
        why(target.clone()),
        "0 matches for Button \"Credit\" in that row under that heading"
    );
    target["row"] = json!({});
    assert_eq!(
        why(target),
        "0 matches for Button \"Credit\" outside table rows under that heading"
    );
}

#[test]
fn a_row_value_must_match_in_case() {
    let mut page = Page::new(&format!(
        "<table><tr><th>User</th><th></th></tr><tr><td>Lee</td><td>{}</td></tr></table>",
        button("Offboard", "Lee")
    ));
    let res = page.act(json!([
        {"op": "click", "target": {"role": "button", "label": "Offboard", "row": {"user": "lee"}}}
    ]));
    assert_eq!(halt(&res)["matches"], 0);
    assert_eq!(halt(&res)["candidates"][0]["row"], json!({"User": "Lee"}));
}

#[test]
fn buttons_beside_a_value_are_not_part_of_it() {
    let mut page = Page::new(&format!(
        "<table><tr><th><button>Invoice</button></th><th></th></tr>\
         <tr><td>INV-1 <button>Copy</button></td><td>{}</td></tr>\
         <tr><td>INV-2 <button>Copy</button></td><td>{}</td></tr></table>",
        button("Credit", "INV-1"),
        button("Credit", "INV-2")
    ));
    page.act(json!([
        {"op": "click", "target": {"role": "button", "label": "Credit", "row": {"Invoice": "INV-2"}}}
    ]));
    assert_eq!(page.out(), "INV-2");
}

#[test]
fn a_column_without_a_header_goes_by_its_position() {
    let mut page = Page::new(&format!(
        "<table><tr><td>INV-1</td><td>{}</td></tr><tr><td>INV-2</td><td>{}</td></tr></table>",
        button("Credit", "INV-1"),
        button("Credit", "INV-2")
    ));
    page.act(json!([
        {"op": "click", "target": {"role": "button", "label": "Credit", "row": {"1": "INV-2"}}}
    ]));
    assert_eq!(page.out(), "INV-2");
}

#[test]
fn a_look_alike_scrolled_past_in_a_container_is_counted() {
    let mut page = Page::new(&format!(
        "<div id=\"box\" style=\"height:200px;overflow-y:auto\">{}<div style=\"height:900px\">tall</div>{}</div>",
        button("Submit", "first"),
        button("Submit", "second")
    ));
    let boxes = page.backend.layout_frame().unwrap().boxes;
    let container = boxes.iter().find(|b| b.id_attr.as_deref() == Some("box"));
    page.backend
        .execute(EngineCommand::Scroll {
            target: Some(container.unwrap().key),
            dx_px: 0.0,
            dy_px: 700.0,
        })
        .unwrap();
    let res = page.act(json!([{"op": "click", "target": {"role": "button", "label": "Submit"}}]));
    assert_eq!(halt(&res)["matches"], 2);
}

#[test]
fn a_batch_can_go_down_the_page_and_back_up() {
    let mut page = Page::new(&format!(
        "{}<div style=\"height:2000px\">tall</div>{}",
        button("Top", "top"),
        button("Bottom", "bottom")
    ));
    let res = page.act(json!([
        {"op": "click", "target": {"role": "button", "label": "Bottom"}},
        {"op": "click", "target": {"role": "button", "label": "Top"}}
    ]));
    assert_eq!(halt(&res), Value::Null);
    assert_eq!(page.out(), "top");
}

#[test]
fn a_named_control_may_move_during_a_batch() {
    // The first click shrinks the paragraph, which moves the second button up by about 360 px.
    let mut page = Page::new(&format!(
        "<p id=\"tall\" style=\"height:400px\">x</p>\
         <button data-action=\"set-text:tall:short\">Collapse</button>{}",
        button("Next", "next")
    ));
    let res = page.act(json!([
        {"op": "click", "target": {"role": "button", "label": "Collapse"}},
        {"op": "click", "target": {"role": "button", "label": "Next"}}
    ]));
    assert_eq!(halt(&res), Value::Null);
    assert_eq!(page.out(), "next");
}

#[test]
fn an_id_still_works_after_a_target_scrolled_the_page() {
    let mut page = Page::new(&format!(
        "<div style=\"height:650px\">a</div>{}<div style=\"height:300px\">b</div>{}\
         <div style=\"height:900px\">c</div>",
        button("Upper", "upper"),
        button("Lower", "lower")
    ));
    let res = page.act(json!([]));
    let upper = res.latest_frame.nodes.iter().find(|n| n.label == "Upper");
    let id = upper.unwrap().handle.unwrap();
    let res = page.act(json!([
        {"op": "click", "target": {"role": "button", "label": "Lower"}},
        {"op": "click", "id": id}
    ]));
    assert_eq!(halt(&res), Value::Null);
    assert_eq!(page.out(), "upper");
}

#[test]
fn a_bad_target_is_rejected_before_anything_runs() {
    let error = |op: Value| {
        serde_json::from_value::<ActionOp>(op)
            .unwrap_err()
            .to_string()
    };
    let submit = json!({"role": "button", "label": "Submit"});
    assert!(error(json!({"op": "click", "id": 3, "target": submit})).contains("not both"));
    assert!(
        error(json!({"op": "navigate", "url": "https://a.example", "target": submit}))
            .contains("takes no target")
    );
    assert!(error(json!({"op": "fill", "target": submit})).contains("missing field `value`"));
    assert!(
        error(json!({"op": "click", "target": {"role": "button", "text": "Submit"}}))
            .contains("unknown field `text`")
    );
    assert!(
        error(json!({"op": "click", "target": {"role": "textbox", "label": "Name"}}))
            .contains("menu_item")
    );
    assert!(error(json!({"op": "click"})).contains("missing field `id`"));
    // Ignoring these would act on whatever has that id or label.
    assert!(
        error(json!({"op": "click", "target": submit, "row": {"Invoice": "INV-10"}}))
            .contains("put `row` inside `target` and leave out `id`")
    );
    assert!(error(json!({"op": "click", "id": 3, "under": "Bills"})).contains("put `under`"));
    let press = |key: &str| json!({"op": "key_press", "key": key});
    for key in ["Control+Enter", "enter", "ab", "F13", ""] {
        assert!(error(press(key)).contains(&format!("unknown key `{key}`")));
    }
    for key in ["Enter", "Esc", "PageDown", "F5", "a", "é", " ", "Space"] {
        serde_json::from_value::<ActionOp>(press(key)).unwrap();
    }
    // Clients that fill every field in with null still say which one they mean.
    let op = json!({"op": "click", "id": 3, "target": null});
    assert_eq!(
        serde_json::from_value::<ActionOp>(op).unwrap(),
        ActionOp::Click { id: 3 }
    );
    let nulls = json!({"role": "button", "label": "Submit", "row": null, "under": null});
    let op = json!({"op": "click", "id": null, "row": null, "target": nulls});
    assert_eq!(
        serde_json::from_value::<ActionOp>(op).unwrap(),
        serde_json::from_value(json!({"op": "click", "target": submit})).unwrap()
    );
}

/// A table with these header names and rows, and a button in each row that says its number.
fn table(headers: &[&str], rows: &[&[&str]]) -> String {
    let head: String = headers.iter().map(|h| format!("<th>{h}</th>")).collect();
    let mut html = format!("<table><tr>{head}<th></th></tr>");
    for (n, row) in rows.iter().enumerate() {
        let cells: String = row.iter().map(|c| format!("<td>{c}</td>")).collect();
        let button = button("Open", &format!("row {n}"));
        html += &format!("<tr>{cells}<td>{button}</td></tr>");
    }
    html + "</table>"
}

fn open(row: Value) -> Value {
    json!([{"op": "click", "target": {"role": "button", "label": "Open", "row": row}}])
}

#[test]
fn of_two_columns_with_one_name_only_the_first_counts() {
    let rows: &[&[&str]] = &[&["Beta", "Oslo", "Acme"], &["Zeta", "Oslo", "Kim"]];
    let mut page = Page::new(&table(&["Name", "City", "Name"], rows));
    let res = page.act(open(json!({"Name": "Acme"})));
    assert_eq!(halt(&res)["matches"], 0);
    // A column without a header is named "1", and another column can have the header "1".
    let mut page = Page::new(&table(
        &["", "1", "2"],
        &[&["8", "3", "4"], &["5", "8", "4"]],
    ));
    assert_eq!(halt(&page.act(open(json!({"1": "3"}))))["matches"], 0);
    page.act(open(json!({"1": "8"})));
    assert_eq!(page.out(), "row 0");
}

#[test]
fn a_second_row_that_fits_stops_even_without_the_control() {
    let mut page = Page::new(&format!(
        "<table><tr><th>User</th><th>Company</th><th></th></tr>\
         <tr><td>lee</td><td>Acme</td><td>owner</td></tr>\
         <tr><td>lee</td><td>Globex</td><td>{}</td></tr></table>",
        button("Offboard", "globex")
    ));
    let mut target = json!({"role": "button", "label": "Offboard", "row": {"User": "lee"}});
    let res = page.act(json!([{"op": "click", "target": target}]));
    assert_eq!(halt(&res)["matches"], 2);
    assert_eq!(
        halt(&res)["candidates"][0]["row"],
        json!({"User": "lee", "Company": "Globex"})
    );
    assert_eq!(page.out(), "nothing");
    target["row"]["Company"] = json!("Globex");
    page.act(json!([{"op": "click", "target": target}]));
    assert_eq!(page.out(), "globex");
}

#[test]
fn the_row_that_was_nearly_named_is_the_first_candidate() {
    let ids: Vec<String> = (0..20).map(|n| format!("INV-{n}")).collect();
    let rows: Vec<Vec<&str>> = ids.iter().map(|id| vec![id.as_str(), "Acme"]).collect();
    let rows: Vec<&[&str]> = rows.iter().map(Vec::as_slice).collect();
    let mut page = Page::new(&table(&["Invoice", "Supplier"], &rows));
    for row in [json!({"Invoice": "inv-15"}), json!({"Invoice #": "INV-15"})] {
        let res = page.act(open(row));
        assert_eq!(halt(&res)["candidates"][0]["row"]["Invoice"], "INV-15");
    }
    let res = page.act(json!([{"op": "click", "target":
        {"role": "button", "label": "Open", "row": {"Invoice": "INV-15"}, "under": "Bills"}}]));
    assert_eq!(halt(&res)["candidates"][0]["row"]["Invoice"], "INV-15");
}

#[test]
fn candidates_leave_out_long_cells() {
    let body = "word ".repeat(500);
    let mut page = Page::new(&table(&["Id", "Body"], &[&["T-1", &body], &["T-2", &body]]));
    let res = page.act(open(json!({})));
    assert_eq!(halt(&res)["candidates"][0]["row"], json!({"Id": "T-1"}));
}

#[test]
fn a_control_before_the_first_heading_can_be_named() {
    let mut page = Page::new(&format!(
        "{}<h2>Profile</h2>{}",
        button("Save", "first"),
        button("Save", "profile")
    ));
    let res = page.act(json!([{"op": "click", "target": {"role": "button", "label": "Save"}}]));
    let first = halt(&res)["candidates"][0].clone();
    assert_eq!(
        first,
        json!({"role": "button", "label": "Save", "under": ""})
    );
    page.act(json!([{"op": "click", "target": first}]));
    assert_eq!(page.out(), "first");
}

#[test]
fn invisible_characters_are_ignored_on_both_sides() {
    let mut page = Page::new(&button("👩\u{200d}💻 Hire", "hired"));
    page.act(json!([{"op": "click", "target": {"role": "button", "label": "👩\u{200d}💻 Hire"}}]));
    assert_eq!(page.out(), "hired");
}

#[test]
fn a_click_by_place_and_enter_need_the_approval_of_the_button_they_press() {
    let mut page = Page::new(
        "<form><label for=\"card\">Name</label><input id=\"card\"><div>\
           <button data-action=\"set-text:out:paid\">Pay $9</button></div></form>\
         <form><label for=\"find\">Find</label><input id=\"find\"><button>Go</button></form>\
         <button data-action=\"set-text:out:gone\">Delete account</button>",
    );
    page.policy.require_approval_for_payments = true;
    page.policy.require_approval_for_deletions = true;
    let center = |page: &mut Page, label: &str| {
        let raw = page.backend.layout_frame().unwrap();
        let shown = page.extractor.extract(&raw, 1);
        let node = shown.nodes.iter().find(|n| n.label == label).unwrap();
        let (x, y) = node.rect_px.center();
        let view = raw.viewport;
        json!([{"op": "click_at", "x_pct": x / view.width_px * 100.0, "y_pct": y / view.height_px * 100.0}])
    };
    let field = |label: &str| json!({"role": "input", "label": label});
    let pay_at = center(&mut page, "Pay $9");
    let delete_at = center(&mut page, "Delete account");
    let go_at = center(&mut page, "Go");
    let gated = [
        (pay_at.clone(), "Pay $9"),
        (delete_at, "Delete account"),
        (
            json!([{"op": "key_press", "key": "Enter", "target": field("Name")}]),
            "Pay $9",
        ),
        (
            json!([{"op": "key_press", "key": "Return", "target": field("Name")}]),
            "Pay $9",
        ),
        (
            json!([{"op": "key_press", "key": "Space",
            "target": {"role": "button", "label": "Delete account"}}]),
            "Delete account",
        ),
    ];
    for (ops, names) in gated {
        let res = page.act(ops.clone());
        let halt = halt(&res);
        assert_eq!(halt["reason"], "approval_required", "{ops}: {halt}");
        let summary = halt["pending"]["action_summary"].as_str().unwrap();
        assert!(summary.contains(names), "{ops}: {summary}");
    }
    assert_eq!(page.out(), "nothing");
    for ops in [
        go_at,
        json!([{"op": "key_press", "key": "Enter", "target": field("Find")}]),
        json!([{"op": "key_press", "key": "Tab", "target": field("Name")}]),
        json!([{"op": "key_press", "key": "Space", "target": field("Name")}]),
    ] {
        assert_eq!(page.act(ops.clone()).halt, None, "{ops}");
    }

    let token =
        |res: &BatchExecutionResult| halt(res)["pending"]["token"].as_str().unwrap().to_string();
    let denied = token(&page.act(pay_at.clone()));
    assert!(page.policy.approve_token(&denied));
    assert!(page.policy.deny_token(&denied));
    assert_eq!(
        halt(&page.act_approved(pay_at.clone(), Some(&denied)))["reason"],
        "approval_required"
    );
    let approved = token(&page.act(pay_at.clone()));
    assert!(page.policy.approve_token(&approved));
    assert_eq!(page.act_approved(pay_at, Some(&approved)).halt, None);
}

#[test]
fn finished_steps_are_described_so_that_they_can_be_repeated_on_another_page() {
    let mut page = Page::new(
        "<h1>Bills</h1><label for=\"pin\">PIN</label><input id=\"pin\" type=\"password\">\
         <table><tr><th>Bill</th><th>Act</th></tr>\
           <tr><td>B-1</td><td><button data-action=\"set-text:out:one\">Pay</button></td></tr>\
           <tr><td>B-2</td><td><button data-action=\"set-text:out:two\">Pay</button></td></tr></table>\
         <h2>Top</h2><button>Go</button><h2>Low</h2><button>Go</button><button>Only</button>",
    );
    let raw = page.backend.layout_frame().unwrap();
    let shown = page.extractor.extract(&raw, 1);
    let ids = |label: &str| -> Vec<u32> {
        let nodes = shown.nodes.iter().filter(|n| n.label == label);
        nodes.filter_map(|n| n.handle).collect()
    };
    let res = page.act(json!([
        {"op": "fill", "id": ids("PIN")[0], "value": "804417"},
        {"op": "click", "id": ids("Pay")[1]},
        {"op": "click", "target": {"role": "button", "label": "pay", "row": {"bill": "B-1"}}},
        {"op": "click", "id": ids("Go")[1]},
        {"op": "click", "id": ids("Only")[0]},
        {"op": "scroll", "dy_px": 10},
        {"op": "click", "target": {"role": "button", "label": "None"}},
    ]));
    assert_eq!((res.completed, res.sent), (6, false));
    let ops: Vec<&Value> = res.steps.iter().map(|s| &s.op).collect();
    assert_eq!(
        json!(ops),
        json!([
            {"op": "fill", "target": {"role": "input", "label": "PIN"}, "value": "804417"},
            {"op": "click", "target": {"role": "button", "label": "Pay", "row": {"Bill": "B-2"}}},
            {"op": "click", "target": {"role": "button", "label": "pay", "row": {"bill": "B-1"}}},
            {"op": "click", "target": {"role": "button", "label": "Go", "under": "Low"}},
            {"op": "click", "target": {"role": "button", "label": "Only"}},
            {"op": "scroll", "dx_px": 0.0, "dy_px": 10.0},
        ])
    );
    let secrets: Vec<bool> = res.steps.iter().map(|s| s.secret).collect();
    assert_eq!(secrets, [true, false, false, false, false, false]);
    // Headings come first. What the click changed is only in the texts before the next step.
    assert_eq!(res.steps[1].before[..3], ["Bills", "Top", "Low"]);
    assert!(!res.steps[1].before.contains(&"two".to_string()));
    assert!(res.steps[2].before.contains(&"two".to_string()));
}

#[test]
fn a_secret_is_masked_in_all_that_the_page_and_a_stop_say() {
    let mut page = Page::new(
        "<h1>Key 80\"4417 set</h1><input aria-label=\"Key\" value=\"80&quot;4417\">\
         <button>Use 80\"4417</button>",
    );
    page.extractor.masks = vec![("pin".into(), "80\"4417".into())];
    let res = page.act(json!([{"op": "click", "target": {"role": "button", "label": "Use"}}]));
    let said = json!([res.latest_frame, res.halt]).to_string();
    assert!(!said.contains("4417"), "{said}");
    assert_eq!(said.matches("<secret:pin>").count(), 5, "{said}");
    // It is still found by what it says.
    let by_name = json!([{"op": "click", "target": {"role": "button", "label": "Use 80\"4417"}}]);
    assert_eq!(page.act(by_name).halt, None);
}

const FORM: &str = "<h2>Bill to</h2><label for=\"a\">Name</label><input id=\"a\">\
    <label for=\"b\">Country</label><select id=\"b\"><option>Oslo</option><option>Rome</option></select>\
    <label for=\"c\">Company</label><input id=\"c\" type=\"checkbox\">\
    <h2>Ship to</h2><label for=\"d\">Name</label><input id=\"d\">\
    <label for=\"e\">Day</label><input id=\"e\" type=\"date\">\
    <label for=\"f\">Locked</label><input id=\"f\" readonly>\
    <button data-action=\"set-text:out:sent\">Send</button>";

/// What every field of `FORM` holds.
fn held(page: &mut Page) -> Vec<String> {
    let boxes = page.backend.layout_frame().unwrap().boxes;
    let field = |id: &str| {
        let b = boxes.iter().find(|b| b.id_attr.as_deref() == Some(id));
        let b = b.unwrap();
        let checked = b.interactivity.checked.filter(|_| id == "c");
        checked.map_or(b.value.clone().unwrap_or_default(), |c| c.to_string())
    };
    ["a", "b", "c", "d"].map(field).to_vec()
}

#[test]
fn a_form_is_filled_in_one_step_and_not_sent() {
    let mut page = Page::new(FORM);
    let res = page.act(json!([{"op": "fill_form", "under": "Bill to", "fields": [
        {"label": "name", "value": "Ana"},
        {"label": "Country", "value": "Rome"},
        {"label": "Company", "checked": true},
    ]}]));
    assert_eq!((res.completed, res.total, &res.halt), (3, 3, &None));
    assert_eq!(held(&mut page), ["Ana", "Rome", "true", ""]);
    assert_eq!(page.out(), "nothing");
    // A run repeats them one by one.
    let ops: Vec<&Value> = res.steps.iter().map(|s| &s.op["op"]).collect();
    assert_eq!(ops, ["fill", "select", "check"]);
    assert_eq!(res.steps[0].op["target"]["under"], "Bill to");
}

#[test]
fn fill_form_accepts_select_option_value_attribute() {
    let html = r#"
        <label for="c">Country</label>
        <select id="c">
            <option value="NO">Oslo</option>
            <option value="IT">Rome</option>
        </select>
    "#;
    let mut page = Page::new(html);
    let res = page.act(json!([{
        "op": "fill_form",
        "fields": [{"label": "Country", "value": "IT"}]
    }]));
    assert_eq!((res.completed, res.total, &res.halt), (1, 1, &None));
    let raw = page.backend.layout_frame().unwrap();
    let val = raw
        .boxes
        .iter()
        .find(|b| b.id_attr.as_deref() == Some("c"))
        .and_then(|b| b.value.as_deref());
    assert_eq!(val, Some("Rome"));
}

#[test]
fn fill_form_ambiguous_candidates_are_deduplicated_and_omit_unrelated_roles() {
    let mut page = Page::new(FORM);
    let res = page.act(json!([{
        "op": "fill_form",
        "fields": [{"label": "Name", "value": "Ana"}]
    }]));
    let said = halt(&res);
    let cands = said["candidates"].as_array().unwrap();
    assert_eq!(said["matches"], json!(2));
    assert_eq!(
        cands.len(),
        2,
        "unexpected duplicate/unrelated candidates: {cands:?}"
    );
    assert!(cands.iter().all(|c| c["label"] == "Name"));
}

#[test]
fn a_form_stays_empty_unless_every_field_fits_exactly_one_control() {
    let company = json!({"label": "Company", "checked": true});
    for (field, why) in [
        (json!({"label": "Name", "value": "Ana"}), "2 matches"),
        (json!({"label": "Nam", "value": "Ana"}), "0 matches"),
        (json!({"label": "Day", "value": "2027-01-15"}), "date"),
        (json!({"label": "Locked", "value": "x"}), "readonly"),
        (json!({"label": "Country", "checked": true}), "`value`"),
        (json!({"label": "Country", "value": "Mars"}), "Mars"),
        (json!({"label": "company", "checked": false}), "twice"),
    ] {
        let mut page = Page::new(FORM);
        let res = page.act(json!([{"op": "fill_form", "fields": [company, field]}]));
        let said = res.halt.as_ref().unwrap().short_description();
        assert!(said.contains(why), "want {why}, got {said}");
        assert_eq!(held(&mut page), ["", "Oslo", "false", ""], "{why}");
        assert_eq!(res.completed, 0);
    }
    for bad in [
        json!({"op": "fill_form", "fields": []}),
        json!({"op": "fill_form", "fields": [{"label": "Name"}]}),
        json!({"op": "fill_form", "fields": [{"label": "Name", "value": "a", "checked": true}]}),
        json!({"op": "fill_form", "id": 1, "fields": [{"label": "Name", "value": "a"}]}),
    ] {
        assert!(
            serde_json::from_value::<ActionOp>(bad.clone()).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn the_tenth_of_equal_buttons_is_described_too() {
    let row = |i: u32| format!("<tr><td>B-{i}</td><td><button>Pay</button></td></tr>");
    let rows: String = (1..=12).map(row).collect();
    let mut page = Page::new(&format!(
        "<table><tr><th>Bill</th><th>Act</th></tr>{rows}</table>"
    ));
    let raw = page.backend.layout_frame().unwrap();
    let shown = page.extractor.extract(&raw, 1);
    let pays: Vec<_> = shown.nodes.iter().filter(|n| n.label == "Pay").collect();
    let res = page.act(json!([{"op": "click", "id": pays[9].handle}]));
    assert_eq!(res.steps[0].op["target"]["row"], json!({"Bill": "B-10"}));
    let res = page.act(json!([{"op": "click", "target": {"role": "button", "label": "Pay"}}]));
    let said = halt(&res);
    assert_eq!(
        (
            &said["matches"],
            said["candidates"].as_array().unwrap().len()
        ),
        (&json!(12), 8)
    );
}

#[test]
fn a_text_field_with_the_role_of_a_list_can_be_filled() {
    for role in ["listbox", "option"] {
        let mut page = Page::new(&format!("<input role={role} aria-label=Name value=old>"));
        let fill =
            json!([{"op": "fill", "target": {"role": "input", "label": "Name"}, "value": "Ann"}]);
        assert!(page.act(fill).halt.is_none(), "{role}");
    }
}
