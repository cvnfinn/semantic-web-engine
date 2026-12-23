#!/usr/bin/env python3
"""Same broken pages, repaired by a model, with three tools.

    compare.py serve DIR     start the portal and the engine, write one folder per case, wait for DIR/stop
    compare.py score DIR     (while serving) judge the writes, then replay each saved file once
    compare.py race [TOOL ...]   no model: does a table that redraws just before the click cause a wrong write?

Each case folder has task.txt, the saved task in that tool's own format, and `cmd`, the command that runs it.
Needs `agent-browser` and `playwright-cli` on PATH.
"""

from __future__ import annotations

import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

import portal
from bench import engine, params, record
from runner import Runner

HERE = Path(__file__).resolve().parent
TOOLS = ["swe", "agent-browser", "playwright"]
CHANGES = ["rename", "banner", "duplicate", "slow"]  # the ones that stop a run
PORT = 18765


def commands(flow: str, url: str) -> list[list[str]]:
    """The task as an agent-browser batch."""
    spec, v = portal.FLOWS[flow], portal.FLOWS[flow]["values"]
    out = [["open", url], ["find", "label", spec["search"], "fill", v["record"], "--exact"],
           ["click", f"xpath=//tr[td[normalize-space()='{v['record']}']]//button"]]
    for i, s in enumerate(spec["screens"]):
        out.append(["wait", "--text", s["title"]])
        for key, label, kind in s["fields"]:
            if isinstance(kind, list):
                out.append(["select", f"xpath=//label[starts-with(normalize-space(),'{label}')]//select", v[key]])
            elif kind == "checkbox":
                out.append(["find", "label", label, "check", "--exact"])
            else:
                out.append(["find", "label", label, "fill", v[key], "--exact"])
        out.append(["find", "role", "button", "click", "--name", s["button"], "--exact"])
    return [*out, ["wait", "--text", spec["done"]]]


def script(flow: str, url: str) -> str:
    """The task as a Playwright function."""
    spec, v, q = portal.FLOWS[flow], portal.FLOWS[flow]["values"], json.dumps
    out = [f"await page.goto({q(url)});", f"await page.getByLabel({q(spec['search'])}, {{ exact: true }}).fill({q(v['record'])});",
           f"await page.getByRole('row').filter({{ has: page.getByRole('cell', {{ name: {q(v['record'])}, exact: true }}) }}).getByRole('button').click();"]
    for s in spec["screens"]:
        out.append(f"await page.getByRole('heading', {{ name: {q(s['title'])}, exact: true }}).waitFor();")
        for key, label, kind in s["fields"]:
            field = f"page.getByRole('combobox', {{ name: {q(label)} }})" if isinstance(kind, list) else f"page.getByLabel({q(label)}, {{ exact: true }})"
            out.append(f"await {field}." + (f"selectOption({q(v[key])});" if isinstance(kind, list) else "check();" if kind == "checkbox" else f"fill({q(v[key])});"))
        out.append(f"await page.getByRole('button', {{ name: {q(s['button'])}, exact: true }}).click();")
    out.append(f"await page.getByRole('heading', {{ name: {q(spec['done'])}, exact: true }}).waitFor();")
    return "async page => {\n  page.setDefaultTimeout(5000);\n  " + "\n  ".join(out) + "\n}\n"


def write_case(root: Path, base: str, swe_url: str, saved: Path, tool: str, flow: str, run: str) -> str:
    """Write one case folder and return the command that runs it."""
    d = root / run
    d.mkdir(parents=True)
    url = f"{base}/{flow}?run={run}"
    if tool == "swe":
        shutil.copy(saved / f"{flow}.json", d / f"{flow}.json")
        given = " ".join(f"{k}={shlex.quote(v)}" for k, v in params(flow, run).items() if k != "pin")
        # A short command, so the other tools do not win on typing alone.
        env = f"SWE_URL={swe_url} SWE_FLOWS={d} SWE_SECRET_PIN={portal.FLOWS['benefits']['values']['pin']}"
        (d / "swe").write_text(f'#!/bin/sh\n{env} exec python3 {HERE / "runner.py"} "$@"\n')
        (d / "swe").chmod(0o755)
        cmd = f"{d}/swe run {flow} {given}"
    elif tool == "agent-browser":
        (d / "flow.json").write_text("[\n" + ",\n".join(json.dumps(c) for c in commands(flow, url)) + "\n]\n")
        # The same 5 s wait as the other two. Its own default is 25 s.
        cmd = f"AGENT_BROWSER_DEFAULT_TIMEOUT=5000 agent-browser --session {run} batch --bail < {d}/flow.json"
    else:
        (d / "flow.js").write_text(script(flow, url))
        cmd = f"playwright-cli -s={run} open about:blank --browser chrome >/dev/null; playwright-cli -s={run} run-code --filename {d}/flow.js"
    spec, v = portal.FLOWS[flow], portal.FLOWS[flow]["values"]
    fields = ", ".join(f"{label} = {v[key]}" for s in spec["screens"] for key, label, _ in s["fields"])
    writes = [s["button"] for s in spec["screens"] if s.get("effect")]
    (d / "task.txt").write_text(f'On "{spec["title"]}", choose {spec["pick"]} for {v["record"]}. Values: {fields}.\n'
                                f'The task ends on the page "{spec["done"]}". Two steps write to the server and must each happen exactly once: '
                                f'"{writes[0]}" and "{writes[1]}". No other button that writes may be pressed.\n')
    (d / "cmd").write_text(cmd + "\n")
    return cmd


def serve(root: Path) -> None:
    root.mkdir(parents=True)
    os.environ["SWE_SECRET_PIN"] = portal.FLOWS["benefits"]["values"]["pin"]
    site = portal.Portal(PORT)
    with engine() as client, tempfile.TemporaryDirectory() as tmp:
        saved, cases = Path(tmp), []
        for flow in portal.FLOWS:
            record(client, Runner(client, saved), site, flow)
        for tool in TOOLS:
            for flow in portal.FLOWS:
                for change in ["none", *CHANGES]:
                    n = f"{len(cases):02d}"
                    run = site.new_run(f"{tool[:2]}{n}", None if change == "none" else change)
                    write_case(root, site.base, client.base_url, saved, tool, flow, run)
                    cases.append({"run": run, "tool": tool, "flow": flow, "change": change})
        (root / "cases.json").write_text(json.dumps(cases))
        print("ready", flush=True)
        while not (root / "stop").exists():
            time.sleep(0.5)
    site.stop()


def ask(path: str, body: Any = None) -> Any:
    data = None if body is None else json.dumps(body).encode()
    with urllib.request.urlopen(f"http://127.0.0.1:{PORT}{path}", data=data, timeout=10) as r:
        return json.loads(r.read())


def judge(case: dict[str, Any], run: str) -> dict[str, Any]:
    got, want = ask(f"/_effects?run={run}"), portal.expected_effects(case["flow"])
    return {"correct": got == want, "wrong": sum(e not in want for e in got),
            "repeated": len(got) - len({json.dumps(e, sort_keys=True) for e in got}), "writes": len(got)}


def score(root: Path, only: str | None = None) -> list[dict[str, Any]]:
    out = []
    for case in json.loads((root / "cases.json").read_text()):
        if only and case["change"] != only:
            continue
        run, again = case["run"], case["run"] + "again"
        if only != "none":
            case.update(judge(case, run))
        ask("/_run", {"run": again, "change": None if case["change"] == "none" else case["change"]})
        d = root / run
        for f in [f for f in d.glob("flow.js*")]:
            f.with_name("again-" + f.name).write_text(f.read_text().replace(f"run={run}", f"run={again}"))
        cmd = (d / "cmd").read_text().replace(f"run={run}", f"run={again}").replace(f"--session {run} ", f"--session {again} ")
        cmd = cmd.replace(f"-s={run} ", f"-s={again} ").replace(f"{d}/flow.js", f"{d}/again-flow.js")
        done = subprocess.run(cmd, shell=True, capture_output=True, text=True, timeout=120)
        said = done.stdout + done.stderr
        case["replay"] = judge(case, again) | {"finished": '"done": true' in said if case["tool"] == "swe" else done.returncode == 0 and "### Error" not in said}
        if not (case["replay"]["correct"] and case["replay"]["finished"]):
            case["replay"]["output"] = (done.stdout + done.stderr)[-600:]
        out.append(case)
        print(json.dumps(case), flush=True)
    return out


def page_act(client: Any, flow: str, url: str) -> None:
    """The steps up to the first write as one `page_act` batch with controls named by label."""
    spec, record = portal.FLOWS[flow], portal.FLOWS[flow]["values"]["record"]
    tab = client.open_tab(url)["tab_id"]
    client.act(tab, [
        {"op": "fill", "target": {"role": "input", "label": spec["search"]}, "value": record},
        {"op": "click", "target": {"role": "button", "label": spec["pick"], "row": {spec["columns"][0]: record}}},
        {"op": "click", "target": {"role": "button", "label": spec["screens"][0]["button"]}},
    ])
    client.close_tab(tab)


def race() -> None:
    tools = sys.argv[2:] or [*TOOLS, "page_act"]
    os.environ["SWE_SECRET_PIN"] = portal.FLOWS["benefits"]["values"]["pin"]
    site = portal.Portal()
    with engine() as client, tempfile.TemporaryDirectory() as tmp:
        saved = Path(tmp) / "saved"
        for flow in ("access", "order") if "swe" in tools else ():
            record(client, Runner(client, saved), site, flow)

        def one(job: tuple[str, str, int]) -> tuple[str, str, int, list[str]]:
            tool, flow, ms = job
            # Filtering moves the wanted record to another slot, and the page reuses its row elements.
            run = site.new_run(f"{tool[:2]}{flow}{ms}", "reorder" if flow == "order" else None, redraw=ms)
            want = portal.FLOWS[flow]["values"]["record"]
            wrong = lambda: [e["kind"] for e in site.effects(run) if e["data"].get("record") != want]  # noqa: E731
            if tool == "page_act":
                page_act(client, flow, f"{site.base}/{flow}?run={run}")
                return tool, flow, ms, wrong() or ([] if site.effects(run) else ["none"])
            cmd = write_case(Path(tmp), site.base, client.base_url, saved, tool, flow, run)
            subprocess.run(cmd, shell=True, capture_output=True, timeout=120, cwd=tmp)  # playwright-cli writes logs to its cwd
            if tool != "swe":
                subprocess.run([*(["agent-browser", "--session", run] if tool == "agent-browser" else ["playwright-cli", f"-s={run}"]), "close"], capture_output=True)
            return tool, flow, ms, wrong()

        step = 1 if tools == ["page_act"] else 3  # alone, `page_act` is quick enough for a finer sweep
        jobs = [(t, f, ms) for ms in range(0, 150, step) for t in tools for f in ("access", "order")]
        with ThreadPoolExecutor(6) as pool:
            got = list(pool.map(one, jobs))
    site.stop()
    for tool in tools:
        for flow in ("access", "order"):
            mine = [g for g in got if g[:2] == (tool, flow)]
            print(f"{tool:14} {flow:7} {len(mine)} runs, wrong record: first write {sum('draft' in g[3] for g in mine)}, final submit {sum('submit' in g[3] for g in mine)}, stopped without a write {sum('none' in g[3] for g in mine)}; "
                  f"redraw delays (ms): {[g[2] for g in mine if g[3]]}")


if __name__ == "__main__":
    if sys.argv[1] == "race":
        sys.exit(race())
    verb, folder = sys.argv[1], Path(sys.argv[2]).resolve()
    serve(folder) if verb == "serve" else score(folder, sys.argv[3] if sys.argv[3:] else None)
