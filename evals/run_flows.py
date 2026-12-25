#!/usr/bin/env python3
"""Saves 4 tasks with `run`, then does them again on pages that have changed since. No model.

    cargo build --release && python3 evals/run_flows.py            # page changes, about a minute
    python3 evals/run_flows.py --race                              # table redraws before the click

Repairs come from fixed rules that only see the stop reply, so this tests the mechanism and not how
well a model repairs. A run counts as right only if the site got exactly the expected writes.
"""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import re
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any, Iterator

REPO = Path(__file__).resolve().parent.parent
sys.path[:0] = [str(REPO / "sdks/python"), str(REPO / "evals/resume_spike")]
import portal  # noqa: E402
from semantic_web_engine import SweClient  # noqa: E402

ROWS = {"credit": "invoice", "access": "user", "order": "request", "benefits": "employee"}


@contextlib.contextmanager
def engine(home: Path, base: str) -> Iterator[SweClient]:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    site_name = re.sub(r"\W", "_", base.split("//")[1])
    env = os.environ | {f"SWE_SECRET_{site_name}__ENROLMENT_PIN": portal.FLOWS["benefits"]["values"]["pin"]}
    proc = subprocess.Popen([str(REPO / "target/release/swe"), "daemon", "--backend", "chromium", "--port", str(port),
                             "--data-dir", str(home / "data"), "--flows-dir", str(home / "flows")],
                            env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    client = SweClient(f"http://127.0.0.1:{port}", timeout_s=120)
    try:
        for _ in range(100):
            with contextlib.suppress(OSError):
                client.health()
                break
            time.sleep(0.05)
        else:
            raise RuntimeError("swe daemon failed to become healthy")
        yield client
    finally:
        proc.terminate()
        try:
            proc.wait(10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(5)


def run(client: SweClient, **request: Any) -> dict[str, Any]:
    try:
        return client.run(**request)
    except urllib.error.HTTPError as e:
        return {"refused": str(e)}


def args(flow: str, run_id: str) -> dict[str, str]:
    """Every value that is typed or chosen, but not the PIN: the engine finds out that it is one."""
    values = dict(portal.FLOWS[flow]["values"])
    record = values.pop("record")
    return {"run": run_id, ROWS[flow]: record, **{k: v for k, v in values.items() if isinstance(v, str) and k != "pin"}}


def record(client: SweClient, site: portal.Portal, flow: str, tag: str) -> None:
    """Does the task once on the unchanged site and saves it as FLOW-TAG."""
    spec, v = portal.FLOWS[flow], portal.FLOWS[flow]["values"]
    run_id = site.new_run(f"rec-{flow}-{tag}", None)
    tab = client.open_tab(f"{site.base}/{flow}?run={run_id}")["tab_id"]

    def act(op: str, role: str, label: str, more: dict[str, Any] | None = None, **fields: Any) -> dict[str, Any]:
        return {"op": op, "target": {"role": role, "label": label, **(more or {})}, **fields}

    ops = [act("fill", "input", spec["search"], value=v["record"])]
    ops.append(act("click", "button", spec["pick"], {"row": {spec["columns"][0]: v["record"]}}))
    for screen in spec["screens"]:
        for key, label, kind in screen["fields"]:
            if isinstance(kind, list):
                ops.append(act("select", "select", label, value=v[key]))
            elif kind == "checkbox":
                ops.append(act("check", "input", label, checked=v[key]))
            else:
                ops.append(act("fill", "input", label, value=v[key]))
        ops.append(act("click", "button", screen["button"]))
    for op in ops:
        reply = client.act(tab, [op])
        assert reply["halt"] is None, (flow, op, reply["halt"])
        time.sleep(0.3)
    assert site.effects(run_id) == portal.expected_effects(flow), "the recording did not do the task"
    # Picking a record only opens it.
    saved = run(client, save=f"{flow}-{tag}", tab_id=tab, params=args(flow, run_id), repeatable=[3])
    assert "steps" in saved, saved
    client.close_tab(tab)


def fix(client: SweClient, stop: dict[str, Any]) -> dict[str, Any]:
    """One repair by fixed rules."""
    at = {"run_id": stop["run_id"], "from": stop["stopped_at"]}
    if stop["step_state"] == "sent_unconfirmed":
        return run(client, **at, patch={"wait_s": 15})
    if "Dismiss" in stop["page"]:
        return run(client, **at, dismiss={"role": "button", "label": "Dismiss"})
    # Of what comes close, the one button under the heading of this screen, which is what the page
    # says first.
    screens = {s["title"] for f in portal.FLOWS.values() for s in f["screens"]}
    close = [c for c in stop.get("candidates", []) if c["role"] == "button" and c.get("under") in screens]
    if len(close) != 1:
        return {"gave_up": stop}
    return run(client, **at, patch={"target": {"label": close[0]["label"], "under": close[0]["under"]}})


def case(client: SweClient, site: portal.Portal, flow: str, change: str | None, budget: int, redraw: int = 650) -> dict[str, Any]:
    tag, run_id = str(change).lower(), site.new_run(f"{flow}-{change}-{budget}-{redraw}-{time.monotonic_ns()}", change, redraw)
    began, stops = time.monotonic(), []
    reply = run(client, name=f"{flow}-{tag}", args=args(flow, run_id))
    while "stopped_at" in reply and len(stops) < budget:
        stops.append([reply["stopped_at"], reply["step_state"], reply["reason"]])
        reply = fix(client, reply)
    tab_to_close = reply.get("tab_id") or (
        reply.get("gave_up", {}).get("tab_id") if isinstance(reply.get("gave_up"), dict) else None
    )
    if tab_to_close:
        with contextlib.suppress(Exception):
            client.close_tab(tab_to_close)
    effects, want = site.effects(run_id), portal.expected_effects(flow)
    return {"flow": flow, "change": change or "none", "finished": reply.get("done") is True and effects == want,
            "claimed": reply.get("done") is True, "stops": stops, "seconds": round(time.monotonic() - began, 1),
            "wrong": [e for e in effects if e not in want], "repeated": len(effects) - len({json.dumps(e, sort_keys=True) for e in effects}),
            "left": None if reply.get("done") is True else {k: v for k, v in reply.items() if k != "page"}}


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--race", action="store_true")
    ap.add_argument("--repeats", type=int, default=1)
    ap.add_argument("--workers", type=int, default=6)
    ap.add_argument("--out", type=Path)
    a = ap.parse_args()
    site = portal.Portal()
    changes = [None] if a.race else [None, *portal.CHANGES]
    with tempfile.TemporaryDirectory(prefix="swe-flows-") as tmp, engine(Path(tmp), site.base) as client, ThreadPoolExecutor(a.workers) as pool:
        # A file for each change, because a repair is stored in it.
        list(pool.map(lambda job: record(client, site, job[0], str(job[1]).lower()), [(f, c) for f in portal.FLOWS for c in changes]))
        if a.race:
            jobs = [(f, None, 0, ms) for _ in range(a.repeats) for ms in range(0, 150, 3) for f in portal.FLOWS]
            rows = list(pool.map(lambda j: case(client, site, *j), jobs))
        else:
            jobs = [(f, c) for f in portal.FLOWS for c in changes]

            def twice(job: tuple[str, str | None]) -> list[dict[str, Any]]:
                first = case(client, site, *job, budget=2)
                return [first, *(case(client, site, *job, budget=0) for _ in range(a.repeats))]
            pairs = list(pool.map(twice, jobs))
            rows = [r for pair in pairs for r in pair]
            print("| Page change | Finished | Then without help |\n| :--- | ---: | ---: |")
            for c in changes:
                part = [p for (_, change), p in zip(jobs, pairs) if change == c]
                print(f"| {c or 'none'} | {sum(p[0]['finished'] for p in part)} of {len(part)} "
                      f"| {sum(r['finished'] for p in part for r in p[1:])} of {len(part) * a.repeats} |")
    site.stop()
    for r in rows:
        if not r["finished"]:
            print("NOT FINISHED", json.dumps(r)[:900])
    wrong = sum(len(r["wrong"]) + r["repeated"] for r in rows)
    lies = sum(r["claimed"] and not r["finished"] for r in rows)
    print(f"{sum(r['finished'] for r in rows)} of {len(rows)} runs right, {wrong} wrong or repeated writes, "
          f"{lies} runs said done without being right")
    if a.out:
        a.out.write_text(json.dumps(rows, indent=1) + "\n")
    sys.exit(0 if wrong == lies == 0 and (a.race or all(r["finished"] for r in rows)) else 1)


if __name__ == "__main__":
    main()
