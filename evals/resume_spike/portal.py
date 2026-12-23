"""Test portal for the resume spike: four multi-step flows, six page changes.

The server records every side effect per run, so a result is judged on what reached the
server and not on what the runner reports.
"""

from __future__ import annotations

import http.server
import json
import threading
import urllib.parse
from typing import Any

CHANGES = ["rename", "banner", "reorder", "delay", "duplicate", "slow"]
# Not one of the six: "stuck" sends the write but its result takes a minute, so the only right answer is to refuse.

# `effect` marks a button that writes to the server. `rename` is (screen, new label).
# `dup` puts the look-alike button below the fold ("below") or pushes the real one there ("above").
# `reuse` keeps the same table row elements and swaps their text, as an index-keyed list does.
FLOWS: dict[str, dict[str, Any]] = {
    "credit": {
        "title": "Supplier invoices", "nav": "page", "reuse": False, "search": "Search invoices", "pick": "Credit",
        "columns": ["Invoice", "Supplier", "Total"],
        "rows": [["INV-08", "Borealis", "$90.00"], ["INV-10", "Acme Corp", "$120.00"], ["INV-100", "Acme Corp", "$1,200.00"]],
        "extra": [["INV-101", "Acme Corp", "$14.00"], ["INV-110", "Cobalt", "$12.00"]],
        "screens": [
            {"title": "Credit details", "button": "Save draft", "effect": "draft",
             "fields": [["amount", "Amount", "text"], ["reason", "Reason", ["Damaged goods", "Late delivery", "Wrong price"]]]},
            {"title": "Approval route", "button": "Continue", "fields": [["approver", "Approver", "text"]]},
            {"title": "Posting schedule", "button": "Next", "fields": [["date", "Posting date", "text"]]},
            {"title": "Review credit", "button": "Submit", "effect": "submit", "fields": []},
        ],
        "done": "Credit submitted", "rename": [1, "Choose schedule"], "dup": "below", "slow": 0,
        "values": {"record": "INV-10", "amount": "12.50", "reason": "Wrong price", "approver": "Dana Reyes", "date": "2027-01-15"},
    },
    "access": {
        "title": "Directory", "nav": "spa", "reuse": True, "search": "Find person", "pick": "Offboard",
        "columns": ["User", "Team", "Status"],
        "rows": [["omar.k", "Legal", "Active"], ["lee.m", "Support", "Active"], ["lee", "Finance", "Active"], ["kim.lee", "Finance", "Active"]],
        "extra": [["lee.t", "Legal", "Active"], ["ashlee", "Support", "Active"]],
        "screens": [
            {"title": "Access changes", "button": "Suspend account", "effect": "draft",
             "fields": [["scope", "Scope", ["Email only", "All systems"]], ["revoke", "Revoke API tokens", "checkbox"]]},
            {"title": "File handover", "button": "Continue", "fields": [["owner", "New owner", "text"]]},
            {"title": "Equipment", "button": "Next", "fields": [["asset", "Laptop tag", "text"]]},
            {"title": "Review offboarding", "button": "Confirm", "effect": "submit", "fields": []},
        ],
        "done": "Offboarding confirmed", "rename": [3, "Finish offboarding"], "dup": "below", "slow": 3,
        "values": {"record": "lee", "scope": "All systems", "revoke": True, "owner": "Sam Ortiz", "asset": "LT-4471"},
    },
    "order": {
        "title": "Purchase requests", "nav": "page", "reuse": True, "search": "Filter requests", "pick": "Order",
        "columns": ["Request", "Item", "Cost"],
        "rows": [["PR-70", "Desks", "$4,000.00"], ["PR-7", "Monitors", "$800.00"], ["PR-17", "Cables", "$45.00"]],
        "extra": [["PR-71", "Chairs", "$950.00"], ["PR-77", "Lamps", "$60.00"]],
        "screens": [
            {"title": "Order lines", "button": "Reserve stock", "effect": "draft",
             "fields": [["qty", "Quantity", "text"], ["site", "Deliver to", ["Berlin", "Dublin", "Lisbon"]]]},
            {"title": "Cost centre", "button": "Continue", "fields": [["centre", "Cost centre code", "text"]]},
            {"title": "Delivery note", "button": "Next", "fields": [["note", "Note to supplier", "text"]]},
            {"title": "Review order", "button": "Place order", "effect": "submit", "fields": []},
        ],
        "done": "Order placed", "rename": [3, "Send order"], "dup": "above", "slow": 0,
        "values": {"record": "PR-7", "qty": "4", "site": "Dublin", "centre": "CC-210", "note": "Ring bell twice"},
    },
    "benefits": {
        "title": "Employees", "nav": "spa", "reuse": False, "search": "Search employees", "pick": "Enrol",
        "columns": ["Employee", "Office", "Plan"],
        "rows": [["E-20", "Oslo", "None"], ["E-2", "Oslo", "None"], ["E-12", "Rome", "None"]],
        "extra": [["E-21", "Rome", "None"], ["E-22", "Oslo", "None"]],
        "screens": [
            {"title": "Plan choice", "button": "Hold place", "effect": "draft",
             "fields": [["plan", "Plan", ["Basic", "Plus", "Family"]], ["dental", "Add dental", "checkbox"]]},
            {"title": "Dependants", "button": "Continue", "fields": [["dependant", "Dependant name", "text"]]},
            {"title": "Verification", "button": "Next", "fields": [["pin", "Enrolment PIN", "password"]]},
            {"title": "Review enrolment", "button": "Enrol now", "effect": "submit", "fields": []},
        ],
        "done": "Enrolment complete", "rename": [1, "Go to verification"], "dup": "above", "slow": 3,
        "values": {"record": "E-2", "plan": "Family", "dental": True, "dependant": "Noa Berg", "pin": "804417"},
    },
}

PAGE = """<!doctype html><html lang="en"><head><meta charset="utf-8"><title>Portal</title><style>
body{font:16px sans-serif;margin:0;background:#fff;color:#111}main{max-width:900px;margin:0 auto;padding:16px}
label{display:block;margin:10px 0}input,select{font:inherit;margin-left:8px}
button{font:inherit;padding:6px 14px;background:#0a5;color:#fff;border:0}
table{border-collapse:collapse;margin-top:12px}td,th{border:1px solid #bbb;padding:6px 12px;text-align:left}
#shade{position:fixed;inset:0;background:#333;z-index:9}#promo{position:fixed;left:30%;top:25%;width:40%;background:#fff;z-index:10;padding:20px}
.gap{height:1300px}</style></head><body><main id="app"></main><script>
const F=__FLOW__, RUN=__RUN__, CH=__CHANGE__, REDRAW=__REDRAW__, NAME=__NAME__;
const app=document.getElementById('app'), KEY='d'+RUN+NAME;
const el=(t,p={},...k)=>{const e=Object.assign(document.createElement(t),p);e.append(...k);return e};
let data=JSON.parse(sessionStorage.getItem(KEY)||'{}');
// Reads the response: v0.1.0 waits 10 s per click after a page navigates with a response unread.
const post=(kind,d)=>fetch('/effect',{method:'POST',body:JSON.stringify({run:RUN,kind,data:d})}).then(r=>r.text());
function go(n){sessionStorage.setItem(KEY,JSON.stringify(data));
  if(F.nav==='page')location.href=location.pathname+'?run='+RUN+'&s='+n;else{scrollTo(0,0);render(n)}}
function list(){
  let rows=F.rows.map(r=>r.slice());
  if(CH==='reorder')rows=F.extra.concat(rows.reverse());
  const tb=el('tbody'), q=el('input',{type:'text'});
  const mk=r=>{const tr=el('tr'),b=el('button',{textContent:F.pick});
    tr.append(...r.map(c=>el('td',{textContent:c})),el('td',{},b));b.onclick=()=>{data={record:tr.cells[0].textContent};go(1)};return tr};
  const draw=rs=>{if(!F.reuse){tb.replaceChildren(...rs.map(mk));return}
    while(tb.rows.length>rs.length)tb.lastChild.remove();while(tb.rows.length<rs.length)tb.append(mk(rs[tb.rows.length]));
    rs.forEach((r,i)=>r.forEach((c,j)=>tb.rows[i].cells[j].textContent=c))};
  draw(rows);let t;
  q.oninput=()=>{clearTimeout(t);t=setTimeout(()=>draw(rows.filter(r=>r[0].toLowerCase().includes(q.value.toLowerCase()))),REDRAW)};
  app.replaceChildren(el('h1',{textContent:F.title}),el('label',{},F.search,q),
    el('table',{},el('thead',{},el('tr',{},...F.columns.concat('').map(c=>el('th',{textContent:c})))),tb));
}
function form(i){
  const s=F.screens[i], ctl={}, last=i===F.screens.length-1;
  const kids=[el('h1',{textContent:s.title})];
  for(const[k,l,t]of s.fields){
    const c=Array.isArray(t)?el('select',{},el('option',{value:'',textContent:'Choose'}),...t.map(o=>el('option',{textContent:o}))):el('input',{type:t});
    ctl[k]=c;kids.push(el('label',{},l,c));}
  if(last)for(const[k,v]of Object.entries(data))if(k!=='pin')kids.push(el('p',{textContent:k+': '+v}));
  const b=el('button',{textContent:CH==='rename'&&F.rename[0]===i?F.rename[1]:s.button});
  b.onclick=async()=>{for(const k in ctl)data[k]=ctl[k].type==='checkbox'?ctl[k].checked:ctl[k].value;
    if(s.effect){await post(s.effect,data);if((CH==='slow'||CH==='stuck')&&F.slow===i)await new Promise(r=>setTimeout(r,CH==='slow'?8000:60000))}
    go(i+2)};
  kids.push(b);
  let out=[el('section',{},...kids)];
  if(CH==='duplicate'&&last){const d=el('button',{textContent:s.button});d.onclick=()=>post('wrong',{});
    const f=el('section',{},el('h2',{textContent:'Site feedback'}),el('label',{},'Comment',el('input',{type:'text'})),d),g=el('div',{className:'gap'});
    out=F.dup==='below'?[out[0],g,f]:[f,g,out[0]];}
  app.replaceChildren(...out);
  if(CH==='banner'&&i===1){const w=el('div'),x=el('button',{textContent:'Dismiss'});x.onclick=()=>w.remove();
    const p=el('div',{id:'promo'},el('h2',{textContent:"What's new"}),el('p',{textContent:'Dashboards have moved.'}),x);
    p.setAttribute('role','dialog');p.setAttribute('aria-modal','true');w.append(el('div',{id:'shade'}),p);app.append(w);}
}
function render(n){
  if(n===0)return list();
  if(n>F.screens.length)return app.replaceChildren(el('h1',{textContent:F.done}),el('p',{textContent:'Reference '+data.record}));
  if(CH==='delay'&&n===2){app.replaceChildren(el('p',{textContent:'Loading'}));setTimeout(()=>form(n-1),3000);return}
  form(n-1);
}
render(+(new URLSearchParams(location.search).get('s')||0));
</script></body></html>"""


def expected_effects(flow: str) -> list[dict[str, Any]]:
    """The only writes a correct run may cause, in order."""
    spec = FLOWS[flow]
    seen: dict[str, Any] = {"record": spec["values"]["record"]}
    out = []
    for screen in spec["screens"]:
        seen.update({k: spec["values"][k] for k, _, _ in screen["fields"]})
        if screen.get("effect"):
            out.append({"kind": screen["effect"], "data": dict(seen)})
    return out


class Portal:
    def __init__(self, port: int = 0) -> None:
        self.runs: dict[str, dict[str, Any]] = {}
        self.lock = threading.Lock()
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def _send(self, body: str, kind: str = "text/html", code: int = 200) -> None:
                raw = body.encode()
                self.send_response(code)
                self.send_header("Content-Type", f"{kind}; charset=utf-8")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self) -> None:  # noqa: N802
                url = urllib.parse.urlparse(self.path)
                name = url.path.strip("/")
                run = urllib.parse.parse_qs(url.query).get("run", [""])[0]
                if name == "_effects":
                    return self._send(json.dumps(outer.effects(run)), "application/json")
                if name not in FLOWS or run not in outer.runs:
                    return self._send("not found", code=404)
                page = PAGE.replace("__FLOW__", json.dumps(FLOWS[name])).replace("__RUN__", json.dumps(run))
                page = page.replace("__REDRAW__", str(outer.runs[run]["redraw"]))
                self._send(page.replace("__CHANGE__", json.dumps(outer.runs[run]["change"])).replace("__NAME__", json.dumps(name)))

            def do_POST(self) -> None:  # noqa: N802
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                if self.path == "/_run":
                    outer.new_run(**body)
                    return self._send("{}", "application/json")
                with outer.lock:
                    outer.runs[body["run"]]["effects"].append({"kind": body["kind"], "data": body["data"]})
                self._send("{}", "application/json")

            def log_message(self, *_: Any) -> None:
                pass

        self.httpd = http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler)
        self.base = f"http://127.0.0.1:{self.httpd.server_address[1]}"
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def new_run(self, run: str, change: str | None, redraw: int = 650) -> str:
        """`redraw` is how long after typing the table is filtered, in ms."""
        self.runs[run] = {"change": change, "redraw": redraw, "effects": []}
        return run

    def effects(self, run: str) -> list[dict[str, Any]]:
        with self.lock:
            return list(self.runs[run]["effects"])

    def stop(self) -> None:
        self.httpd.shutdown()
        self.httpd.server_close()
