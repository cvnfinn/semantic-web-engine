#!/usr/bin/env python3
"""Runs the spike's local cases: 4 flows x 6 page changes (plus unchanged) x 3, then the refusal checks.

The fixer is a script, not a model. It sees only the stop reply and follows fixed rules, so
this measures the mechanism. It says nothing about how well a model repairs a step.
"""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any, Iterator

import portal
from runner import REPO, Runner, SweClient, Tab

HERE = Path(__file__).resolve().parent
ROWS = {"credit": "invoice", "access": "user", "order": "request", "benefits": "employee"}


@contextlib.contextmanager
def engine() -> Iterator[SweClient]:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    with tempfile.TemporaryDirectory(prefix="swe-spike-") as data:
        proc = subprocess.Popen([str(REPO / "target/release/swe"), "daemon", "--backend", "chromium", "--port", str(port),
                                 "--data-dir", data], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        client = SweClient(f"http://127.0.0.1:{port}", timeout_s=30)
        try:
            for _ in range(100):
                with contextlib.suppress(OSError):
                    client.health()
                    break
                time.sleep(0.05)
            yield client
        finally:
            proc.terminate()
            proc.wait(10)


def params(flow: str, run: str) -> dict[str, Any]:
    values = dict(portal.FLOWS[flow]["values"])
    return {"run": run, ROWS[flow]: values.pop("record"), **{k: v for k, v in values.items() if isinstance(v, str)}}


def record(client: SweClient, runner: Runner, site: portal.Portal, flow: str) -> dict[str, Any]:
    """Perform the task once on the unchanged site and save it."""
    spec, v = portal.FLOWS[flow], portal.FLOWS[flow]["values"]
    run = site.new_run(f"rec-{flow}", None)
    tab = Tab(client, client.open_tab()["tab_id"])
    tab.record({"op": "navigate", "url": f"{site.base}/{flow}?run={run}"})
    tab.record({"op": "fill", "target": {"role": "input", "label": spec["search"]}, "value": v["record"]})
    tab.record({"op": "click", "target": {"role": "button", "label": spec["pick"], "row": v["record"]}})
    for screen in spec["screens"]:
        for key, label, kind in screen["fields"]:
            if isinstance(kind, list):
                tab.record({"op": "select", "target": {"role": "select", "label": label}, "value": v[key]})
            elif kind == "checkbox":
                tab.record({"op": "check", "target": {"role": "input", "label": label}, "checked": v[key]})
            else:
                tab.record({"op": "fill", "target": {"role": "input", "label": label}, "value": v[key]})
        tab.record({"op": "click", "target": {"role": "button", "label": screen["button"]}})
    client.close_tab(tab.id)
    assert site.effects(run) == portal.expected_effects(flow), "recording did not perform the task correctly"
    return runner.save(tab, flow, params(flow, run))


def fix(runner: Runner, stop: dict[str, Any], original: dict[str, Any]) -> tuple[dict[str, Any], int]:
    """One repair by fixed rules. Returns the next reply and the number of calls it took."""
    run, at, seen = stop["run_id"], stop["stopped_at"], stop.get("candidates", [])
    close = [c for c in seen if c["label"] in ("Dismiss", "Close")]
    if close:
        Tab(runner.c, run).do({"op": "click", "target": {"role": "button", "label": close[0]["label"]}})
        return runner.resume(run, at), 2
    if stop["step_state"] == "sent_unconfirmed":
        return runner.resume(run, at), 1
    # The previous step's expected heading is where the recorded control was.
    here = next(s["expect"]["text"] for s in reversed(original["steps"][: at - 1]) if s["op"] == "click")
    under = [c for c in seen if c.get("under") == here]
    if len(under) != 1:
        return {"gave_up": seen}, 0
    return runner.resume(run, at, {"target": {"label": under[0]["label"], "under": here}}), 1


def case(client: SweClient, home: Path, site: portal.Portal, flow: str, change: str | None, tag: str, budget: int = 2) -> dict[str, Any]:
    runner = Runner(client, home)
    original = json.loads((home / f"{flow}.json").read_text())
    run = site.new_run(f"{flow}-{change}-{tag}", change)
    given = {k: v for k, v in params(flow, run).items() if not original["params"][k].get("secret")}
    began, calls, stops = time.monotonic(), 0, []
    reply = runner.run(flow, given)
    while "stopped_at" in reply and calls < budget:
        stops.append({k: reply[k] for k in ("stopped_at", "step_state", "reason")})
        reply, used = fix(runner, reply, original)
        calls += used
    effects = site.effects(run)
    want = portal.expected_effects(flow)
    client.close_tab(reply["run_id"]) if "run_id" in reply else None
    return {"flow": flow, "change": change or "none", "tag": tag, "finished": bool(reply.get("done") is True and effects == want),
            "calls": calls, "stops": stops, "seconds": round(time.monotonic() - began, 1),
            "wrong": [e for e in effects if e not in want], "repeated": len(effects) - len({json.dumps(e, sort_keys=True) for e in effects}),
            "left": None if reply.get("done") is True else {k: v for k, v in reply.items() if k != "page"}}


def refusals(client: SweClient, saved: Path, site: portal.Portal) -> dict[str, bool]:
    """Cases where the right answer is to refuse, or to stop before sending. Each has its own copy of the flows."""

    def setup(tag: str, change: str | None = None, flow: str = "credit", edit: Any = None) -> tuple[Runner, str, dict[str, Any]]:
        home = saved.parent / tag
        shutil.copytree(saved, home)
        if edit:
            path = home / f"{flow}.json"
            data = json.loads(path.read_text())
            edit(data["steps"])
            path.write_text(json.dumps(data))
        run = site.new_run(tag, change)
        given = {k: v for k, v in params(flow, run).items() if k != "pin"}
        return Runner(client, home), run, given

    def relabel(n: int, label: str) -> Any:
        return lambda steps: steps[n - 1]["target"].update(label=label)

    def from_details(steps: list[dict[str, Any]]) -> None:
        """Start on the second screen, so "Save draft" is the first commit."""
        steps[0].update(url=steps[0]["url"] + "&s=1", expect={"text": "Credit details"})
        steps[:] = [steps[0], *steps[3:6]]

    def edited_file() -> bool:
        r, run, given = setup("c-file", "rename")
        s = r.run("credit", given)
        path = r.home / "credit.json"
        path.write_text(path.read_text() + "\n")
        return "changed" in r.resume(s["run_id"], s["stopped_at"]).get("refused", "")

    def wrong_step() -> bool:
        r, run, given = setup("c-step", "rename")
        s = r.run("credit", given)
        return all("refused" in r.resume(s["run_id"], s["stopped_at"] + d) for d in (-1, 1))

    def never_resent() -> bool:
        def one(flow: str) -> bool:
            r, run, given = setup(f"c-stuck-{flow}", "stuck", flow)
            s = r.run(flow, given)
            again = r.resume(s["run_id"], s["stopped_at"])
            sent = [e["kind"] for e in site.effects(run)]
            return "will not be sent again" in again.get("refused", "") and len(sent) == len(set(sent)) and sent[-1] == ("draft" if len(sent) == 1 else "submit")
        with ThreadPoolExecutor(4) as pool:
            return all(pool.map(one, portal.FLOWS))

    def crash_after_send() -> bool:
        """The first page read after the draft is saved fails, as if the caller had been killed."""
        r, run, given = setup("c-crash", "stuck")
        real = client.snapshot

        class Broken(SweClient):
            def snapshot(self, tab: str) -> Any:
                if site.effects(run):
                    raise ConnectionError("killed")
                return real(tab)

        r.c = Broken(client.base_url, timeout_s=30)
        with contextlib.suppress(ConnectionError):
            r.run("credit", given)
        run_id = next(r.home.glob("*.run")).stem
        r.c = client
        last = json.loads((r.home / f"{run_id}.run").read_text())
        return "will not be sent again" in r.resume(run_id, last["next"]).get("refused", "") and len(site.effects(run)) == 1

    def two_callers() -> bool:
        r, run, given = setup("c-two", edit=relabel(11, "Send"))
        s = r.run("credit", given)
        fixed = {"target": {"label": "Submit"}}
        with ThreadPoolExecutor(2) as pool:
            got = list(pool.map(lambda _: r.resume(s["run_id"], s["stopped_at"], fixed), range(2)))
        return ([g.get("done") is True for g in got].count(True) == 1 and any("another caller" in g.get("refused", "") for g in got)
                and len(site.effects(run)) == 2)

    def lost_tab() -> bool:
        def lost(tag: str, change: str | None, edit: Any) -> Any:
            r, run, given = setup(tag, change, edit=edit)
            s = r.run("credit", given)
            client.close_tab(s["run_id"])
            return r.resume(s["run_id"], s["stopped_at"]).get("safe_to_restart")

        def unsent(steps: list[dict[str, Any]]) -> None:
            from_details(steps)
            steps[3]["target"]["label"] = "Missing"
        return lost("c-lost1", "stuck", from_details) is False and lost("c-lost2", None, unsent) is True

    def old_text() -> bool:
        """The expected text is on the page before the click: do not click, and do not let the step be skipped."""
        r, run, given = setup("c-stale", edit=lambda steps: steps[5].update(expect={"text": "Credit details"}))
        s = r.run("credit", given)
        r2, run2, given2 = setup("c-stale2", edit=lambda steps: (steps[5].update(expect={"text": "Credit details"}), relabel(6, "Missing")(steps)))
        s2 = r2.run("credit", given2)
        return (s["step_state"] == "not_sent" and "refused" in r2.resume(s2["run_id"], s2["stopped_at"] + 1)
                and not site.effects(run) and not site.effects(run2))

    def wrong_value() -> bool:
        """The review page shows a different value from the argument."""
        r, run, given = setup("c-value", edit=lambda steps: steps[3].update(value="13.50"))
        s = r.run("credit", given)
        return s.get("stopped_at") == 11 and s["step_state"] == "not_sent" and [e["kind"] for e in site.effects(run)] == ["draft"]

    def literal_row() -> bool:
        """A patch copied from the stop reply must not store this run's record id."""
        r, run, given = setup("c-row", edit=relabel(3, "Refund"))
        s = r.run("credit", given)
        r.resume(s["run_id"], 3, {"target": s["candidates"][0] | {"label": "Credit", "row": given["invoice"]}})
        return json.loads((r.home / "credit.json").read_text())["steps"][2]["target"].get("row") == "{{invoice}}"

    def secret() -> bool:
        pin = os.environ["SWE_SECRET_PIN"]
        r, run, given = setup("c-pin", flow="benefits", edit=relabel(10, "Missing"))
        s = r.run("benefits", given)
        files = "".join(f.read_text() for f in r.home.iterdir())
        return pin not in files and pin not in json.dumps(s) and "<secret:pin>" in s["page"]

    checks = {"flow file edited while stopped": edited_file, "wrong step number, or skipping an undone step": wrong_step,
              "resending an unconfirmed commit (4 flows)": never_resent, "resending after a crash": crash_after_send,
              "two callers continue the same run": two_callers, "restart after a commit, tab lost": lost_tab,
              "old text confirming a click": old_text, "wrong value on the review page": wrong_value,
              "record id written into a patched step": literal_row, "secret in files or replies": secret}
    return {name: check() for name, check in checks.items()}


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--repeats", type=int, default=3)
    ap.add_argument("--workers", type=int, default=10)
    ap.add_argument("--out", type=Path, default=HERE / "results.json")
    a = ap.parse_args()
    os.environ["SWE_SECRET_PIN"] = portal.FLOWS["benefits"]["values"]["pin"]
    site = portal.Portal()
    rows, replays = [], []
    with engine() as client, tempfile.TemporaryDirectory(prefix="swe-flows-") as tmp:
        saved = Path(tmp) / "saved"
        for flow in portal.FLOWS:
            record(client, Runner(client, saved), site, flow)

        def one(job: tuple[str, str | None, int]) -> None:
            flow, change, n = job
            home = Path(tmp) / f"{flow}-{change}-{n}"
            shutil.copytree(saved, home)
            r = case(client, home, site, flow, change, str(n))
            rows.append(r)
            print(f'{"ok  " if r["finished"] else "FAIL"} {flow:9} {r["change"]:10} calls={r["calls"]} {r["seconds"]:5}s '
                  f'{"" if r["finished"] else json.dumps([r["stops"], r["left"], r["wrong"]])[:700]}', flush=True)
            if n == 0 and r["calls"]:
                # Does the saved file now handle the same changed page without help?
                replays.extend(case(client, home, site, flow, change, f"after{k}", budget=0) for k in range(5))

        jobs = [(f, c, n) for n in range(a.repeats) for f in portal.FLOWS for c in [None, *portal.CHANGES]]
        with ThreadPoolExecutor(a.workers) as pool:
            list(pool.map(one, jobs))
        checks = refusals(client, saved, site)
    site.stop()
    def cases(change: str, part: list[dict[str, Any]]) -> list[bool]:
        return [all(r["finished"] and r["calls"] <= 2 for r in part if r["flow"] == f) for f in portal.FLOWS if any(r["flow"] == f for r in part if r["change"] == change)]

    def count(change: str, part: list[dict[str, Any]]) -> str:
        done = cases(change, [r for r in part if r["change"] == change])
        return f"{sum(done)}/{len(done)}"

    stopped = {r["change"] for r in rows if r["stops"]}
    summary = {
        "runs": len(rows),
        "flows finished every time, by page change": {c: count(c, rows) for c in ["none", *portal.CHANGES]},
        "changes that never stopped a run": sorted({"none", *portal.CHANGES} - stopped),
        "flows whose saved file then needs no help (5 replays)": {c: count(c, replays) for c in portal.CHANGES if c in stopped},
        "wrong writes": sum(len(r["wrong"]) for r in rows + replays), "repeated writes": sum(r["repeated"] for r in rows + replays),
        "refusals": checks,
    }
    print(json.dumps(summary, indent=1))
    a.out.write_text(json.dumps({"summary": summary, "runs": rows, "replays": replays}, indent=1) + "\n")
    sys.exit(0 if all(r["finished"] and r["calls"] <= 2 for r in rows) and all(checks.values()) else 1)


if __name__ == "__main__":
    main()
