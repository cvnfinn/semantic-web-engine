#!/usr/bin/env python3
"""Spike of `run` (docs/V02_BLUEPRINT.md §4) over the existing HTTP daemon.

    runner.py run NAME key=value ...            replay a saved flow
    runner.py resume RUN_ID STEP ['{patch}']    continue a stopped run
    runner.py act RUN_ID '{op}'                 one op on that run's tab
    runner.py look RUN_ID                       page text

Limits of doing this from outside the engine (all need Rust, see §3.1 and §4.1):
- Row cells arrive merged, so a row value is matched as whole space-separated words.
- Finding, checking and clicking are separate requests, so the page can change in between.
- There is no document id, so a reload between stop and resume is not detected.

Known faults, not fixed because the spike did not pass (README.md):
- The second limit above writes to the wrong record when a table redraws just before the click.
- `expect` is the first new text after the recorded click, which can be a progress label.
- A field that the page changes after it was filled is not read again before a commit.
- Masking misses secrets that contain quotes or are longer than 80 characters.
"""

from __future__ import annotations

import fcntl
import hashlib
import json
import os
import re
import sys
import time
import urllib.error
from pathlib import Path
from typing import Any

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "sdks" / "python"))
from semantic_web_engine import SweClient  # noqa: E402

TIMEOUT_S = 5.0  # how long a step waits for its target, and then for its result
POLL_S = 0.15
SAFE_ROLES = {"link", "tab", "menu_item"}  # clicks on these are not commits
SECRET = re.compile(r"password|passcode|\bpin\b|one-time|\botp\b|card number|cvc|cvv", re.I)

Op = dict[str, Any]


class Stop(Exception):
    def __init__(self, state: str, reason: str, **extra: Any) -> None:
        super().__init__(reason)
        self.info = {"step_state": state, "reason": reason, **extra}


def norm(s: str | None) -> str:
    return " ".join((s or "").split()).lower()


def has_words(text: str, words: str) -> bool:
    """True if `words` appears as whole space-separated words, so INV-10 is not in "INV-100"."""
    return f" {norm(words)} " in f" {norm(text)} "


def fill_in(value: Any, args: dict[str, Any]) -> Any:
    """Replace {{name}} everywhere. A value that is only {{name}} keeps its type."""
    if isinstance(value, dict):
        return {k: fill_in(v, args) for k, v in value.items()}
    if isinstance(value, list):
        return [fill_in(v, args) for v in value]
    if not isinstance(value, str):
        return value
    whole = re.fullmatch(r"\{\{(\w+)\}\}", value)
    if whole:
        return args[whole[1]]
    return re.sub(r"\{\{(\w+)\}\}", lambda m: str(args[m[1]]), value)


class Tab:
    def __init__(self, client: SweClient, tab_id: str) -> None:
        self.c, self.id = client, tab_id
        self.log: list[Op] = []

    def _view(self) -> tuple[list[Op], list[str], dict[str, Any]]:
        """Controls and text in the current viewport, with page coordinates."""
        frame = self.c.snapshot(self.id)["frame"]
        nodes, vp = frame["nodes"], frame["viewport"]
        by_id = {n["ir_id"]: n for n in nodes}
        texts = [n["label"] for n in nodes if n.get("label")]
        heads = [(n["rect_px"]["y"], n["label"]) for n in nodes if n["role"]["kind"] == "heading" and n.get("label")]
        out = []
        for n in nodes:
            if n.get("handle") is None:
                continue
            row, up = None, n.get("parent")
            while up is not None and row is None:
                if by_id[up]["role"] == {"kind": "region", "sub": "row"}:
                    row = " ".join(k["label"] for k in nodes if k.get("parent") == up and k["role"]["kind"] == "text")
                up = by_id[up].get("parent")
            y = n["rect_px"]["y"]
            above = [h for h in heads if h[0] <= y]
            out.append({
                "key": n["stable_key"], "id": n["handle"], "role": n["role"]["kind"], "sub": n["role"].get("sub"),
                "label": n.get("label", ""), "row": row, "under": max(above)[1] if above else None,
                "value": n.get("value"), "checked": n.get("state", {}).get("checked"), "y": y + vp["scroll_y_px"],
            })
        return out, texts, vp

    def _scroll(self, dy: float) -> None:
        self.c.act(self.id, [{"op": "scroll", "dx_px": 0.0, "dy_px": dy}])

    def scan(self) -> tuple[list[Op], list[str]]:
        """Controls and text on the whole page. Scrolls only when the page is taller than the viewport."""
        items, texts, vp = self._view()
        if vp["doc_height_px"] <= vp["height_px"] + 1:
            return items, texts
        if vp["scroll_y_px"] > 0:
            self._scroll(-vp["doc_height_px"])
            items, texts, vp = self._view()
        found = {i["key"]: i for i in items}
        while vp["scroll_y_px"] + vp["height_px"] < vp["doc_height_px"] - 1:
            before = vp["scroll_y_px"]
            self._scroll(vp["height_px"] * 0.8)
            items, more, vp = self._view()
            for i in items:
                # The first sighting has the headings above it in view, a later one may not.
                found.setdefault(i["key"], i)
            texts += more
            if vp["scroll_y_px"] <= before:
                break
        return list(found.values()), texts

    def sees(self, expect: Op) -> bool:
        # The whole text, not words in it: a button "Go to verification" is not the heading "Verification".
        return any(norm(t) == norm(expect["text"]) for t in self.scan()[1])

    def wait_for(self, check: Any) -> bool:
        end = time.monotonic() + TIMEOUT_S
        while not check():
            if time.monotonic() > end:
                return False
            time.sleep(POLL_S)
        return True

    @staticmethod
    def matches(items: list[Op], t: Op) -> list[Op]:
        return [i for i in items if i["role"] == t["role"] and norm(i["label"]) == norm(t["label"])
                and ("row" not in t or has_words(i["row"] or "", t["row"]))
                and ("under" not in t or norm(i["under"]) == norm(t["under"]))]

    def find(self, t: Op) -> Op:
        """The one control that matches, scrolled into view. Stops on none or several."""
        items: list[Op] = []

        def one() -> bool:
            items[:] = self.scan()[0]
            return len(self.matches(items, t)) == 1

        if not self.wait_for(one):
            hits = self.matches(items, t)
            near = hits or [i for i in items if i["role"] == t["role"]]
            what = f'{t["role"]} "{t["label"]}"' + (f' in row "{t["row"]}"' if "row" in t else "")
            raise Stop("not_sent", f"{len(hits)} matches for {what}" if hits else f"no {what}",
                       candidates=[{k: i[k] for k in ("role", "label", "row", "under") if i[k]} for i in near[:8]])
        hit = self.matches(items, t)[0]
        view, _, vp = self._view()
        if hit["key"] not in {i["key"] for i in view}:
            self._scroll(hit["y"] - vp["scroll_y_px"] - vp["height_px"] / 2)
            view, _, _ = self._view()
        # Look it up again: scrolling or a re-render may have changed the handle or the row.
        again = [i for i in self.matches(view, {k: v for k, v in t.items() if k != "under"}) if i["key"] == hit["key"]]
        if len(again) != 1:
            raise Stop("not_sent", "the target moved while it was being located")
        return again[0]

    def do(self, op: Op, sending: Any = lambda: None) -> None:
        """Perform one filled-in step and wait for its result. `sending` runs just before a commit is sent."""
        if op["op"] == "navigate":
            self.c.navigate(self.id, op["url"])
            if "expect" in op and not self.wait_for(lambda: self.sees(op["expect"])):
                raise Stop("sent_unconfirmed", f'did not see "{op["expect"]["text"]}"')
            return
        hit = self.find(op["target"])
        if op.get("commit"):
            if "expect" in op and self.sees(op["expect"]):
                raise Stop("not_sent", f'"{op["expect"]["text"]}" is already on the page, so it cannot confirm this click')
            texts = self.scan()[1]
            missing = [v for v in op.get("readback", []) if not any(has_words(t, str(v)) for t in texts)]
            if missing:
                raise Stop("not_sent", f"expected values are not on the page: {missing}")
            hit = self.find(op["target"])
            sending()
        wire = {"op": op["op"], "id": hit["id"], **{k: op[k] for k in ("value", "checked") if k in op}}
        try:
            halt = self.c.act(self.id, [wire]).get("halt")
        except (urllib.error.URLError, TimeoutError) as e:
            raise Stop("sent_unconfirmed", f"no answer from the engine: {e}") from e
        if halt:
            # A backend error can come after the input was dispatched, so it counts as sent.
            state = "sent_unconfirmed" if halt["reason"] == "backend_error" else "not_sent"
            raise Stop(state, f"engine stopped: {json.dumps(halt)}")
        if op["op"] == "click":
            if "expect" in op and not self.wait_for(lambda: self.sees(op["expect"])):
                raise Stop("sent_unconfirmed", f'clicked, but did not see "{op["expect"]["text"]}" within {TIMEOUT_S:.0f} s')
            return
        want = op["value"] if "value" in op else op["checked"]

        def holds() -> bool:
            now = [i for i in self._view()[0] if i["key"] == hit["key"]]
            return bool(now) and (now[0]["checked"] == want if "checked" in op else norm(now[0]["value"]) == norm(str(want)))

        if not self.wait_for(holds):
            raise Stop("sent_unconfirmed", f'{op["target"]["label"]} does not hold the value that was set')

    def record(self, op: Op) -> None:
        """Perform an op and remember it, with what appeared on the page as its expected result."""
        before = self.scan()[1] if op["op"] == "click" else []
        self.do(op)
        kept = dict(op)
        if "value" in op:
            kept["secret"] = self.find(op["target"])["sub"] == "password"
        if op["op"] == "navigate":
            kept["expect"] = {"text": next(t for t in self.scan()[1])}
        if op["op"] == "click":
            fresh: list[str] = []

            def changed() -> bool:
                fresh[:] = [t for t in self.scan()[1] if t not in before]
                return bool(fresh)

            if self.wait_for(changed):
                kept["expect"] = {"text": fresh[0]}
            kept["seen"] = before
        self.log.append(kept)


class Runner:
    def __init__(self, client: SweClient, home: Path) -> None:
        self.c, self.home = client, home
        home.mkdir(parents=True, exist_ok=True)

    def save(self, tab: Tab, name: str, params: dict[str, Any], repeatable: tuple[int, ...] = ()) -> Op:
        """Write the recorded ops as a flow. Every typed value must be a named parameter."""
        lift = {str(v): k for k, v in params.items() if isinstance(v, str)}
        if len(lift) != sum(isinstance(v, str) for v in params.values()):
            raise ValueError("two parameters have the same value, so a typed value cannot be told apart: record with different values")
        spec: dict[str, Op] = {k: {} for k in params}

        def lifted(text: str) -> str:
            for value, key in sorted(lift.items(), key=lambda kv: -len(kv[0])):
                text = re.sub(rf"(?<![\w.-]){re.escape(value)}(?![\w-])", "{{" + key + "}}", text)
            return text

        steps = []
        for n, op in enumerate(tab.log, 1):
            step: Op = {"op": op["op"]}
            if "url" in op:
                step["url"] = lifted(op["url"])
            if "target" in op:
                step["target"] = {**op["target"], **({"row": lifted(op["target"]["row"])} if "row" in op["target"] else {})}
            if "value" in op:
                if op["value"] not in lift:
                    raise ValueError(f'step {n}: the value typed into "{op["target"]["label"]}" is not a named parameter')
                key = lift[op["value"]]
                step["value"] = "{{" + key + "}}"
                if op["secret"] or SECRET.search(op["target"]["label"]):
                    spec[key]["secret"] = True
            if "checked" in op:
                step["checked"] = op["checked"]
            if "expect" in op:
                step["expect"] = {"text": lifted(op["expect"]["text"])}
            if op["op"] == "click" and op["target"]["role"] not in SAFE_ROLES and n not in repeatable:
                step["commit"] = True
                if "expect" not in op:
                    raise ValueError(f'step {n}: nothing appeared after "{op["target"]["label"]}", so a replay could not tell whether it worked')
                shown = [k for v, k in lift.items() if any(has_words(t, v) for t in op["seen"])]
                if shown and "row" not in op["target"]:
                    step["readback"] = ["{{" + k + "}}" for k in shown]
            steps.append(step)
        flow = {"schema_version": 1, "name": name, "params": spec, "steps": steps}
        self._write(self.home / f"{name}.json", flow)
        return flow

    @staticmethod
    def _write(path: Path, data: Op) -> None:
        tmp = path.with_suffix(".tmp")
        tmp.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
        tmp.replace(path)

    def _flow(self, name: str) -> tuple[Op, str]:
        raw = (self.home / f"{name}.json").read_bytes()
        return json.loads(raw), hashlib.sha256(raw).hexdigest()

    def _args(self, flow: Op, given: dict[str, Any]) -> dict[str, Any]:
        args = dict(given)
        for key, spec in flow["params"].items():
            if spec.get("secret"):
                args[key] = os.environ[f"SWE_SECRET_{key.upper()}"]
        lost = [k for k in flow["params"] if k not in args]
        if lost:
            raise ValueError(f"missing arguments: {lost}")
        return args

    def run(self, name: str, given: dict[str, Any]) -> Op:
        flow, digest = self._flow(name)
        args = self._args(flow, given)
        tab = self.c.open_tab()["tab_id"]
        last = {"run_id": tab, "name": name, "file": digest, "args": given, "next": 1, "state": "not_sent"}
        return self._go(flow, args, last)

    def resume(self, run_id: str, step: int, patch: Op | None = None) -> Op:
        with (self.home / f"{run_id}.lock").open("w") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return {"refused": "another caller is continuing this run"}
            return self._resume(run_id, step, patch)

    def _resume(self, run_id: str, step: int, patch: Op | None) -> Op:
        path = self.home / f"{run_id}.run"
        last = json.loads(path.read_text())
        flow, digest = self._flow(last["name"])
        if digest != last["file"]:
            return {"refused": "the flow file changed since this run stopped"}
        if last["next"] > len(flow["steps"]):
            return {"refused": "this run is already done"}
        args = self._args(flow, last["args"])
        if run_id not in {t["tab_id"] for t in self.c.list_tabs()}:
            # A commit that was sent counts, even if its result was never seen.
            done = flow["steps"][: last["next"] - (last["state"] == "not_sent")]
            return {"refused": "tab_lost", "done": list(range(1, last["next"])), "safe_to_restart": not any(s.get("commit") for s in done)}
        tab, at = Tab(self.c, run_id), last["next"]
        if step not in (at, at + 1):
            return {"refused": f"this run stopped at step {at}"}
        current = flow["steps"][at - 1]
        want = fill_in(current.get("expect"), args)
        if patch and set(patch) - {"target", "expect"}:
            return {"refused": "a patch may change only target and expect"}
        if step == at + 1 and last.get("stale"):
            return {"refused": f"step {at} was not sent, and its expected result was already on the page when the run stopped"}
        if last["state"] == "sent_unconfirmed" or step == at + 1:
            if want and tab.wait_for(lambda: tab.sees(want)):
                last.update(next=at + 1, state="not_sent")
                return self._go(flow, args, last)
            if step == at + 1:
                return {"refused": f"step {at} has not happened: its expected result is not on the page"}
            if current.get("commit"):
                return {"refused": f"step {at} was already sent and its result has not appeared. It will not be sent again. "
                                   "Wait and resume, or hand the tab to a person."}
        return self._go(flow, args, last, patch)

    def look(self, run_id: str) -> str:
        """Page text with this run's secret values masked."""
        flow, _ = self._flow(json.loads((self.home / f"{run_id}.run").read_text())["name"])
        text = self.c.snapshot(run_id)["shorthand"]
        for key, spec in flow["params"].items():
            value = os.environ.get(f"SWE_SECRET_{key.upper()}", "") if spec.get("secret") else ""
            if len(value) >= 6:
                text = text.replace(value, f"<secret:{key}>")
        return text

    def _go(self, flow: Op, args: dict[str, Any], last: Op, patch: Op | None = None) -> Op:
        tab, total = Tab(self.c, last["run_id"]), len(flow["steps"])
        path = self.home / f"{last['run_id']}.run"
        while last["next"] <= total:
            n = last["next"]
            step = flow["steps"][n - 1]
            if patch:
                # A value copied from the stop reply keeps its {{name}}, or the file would hold one record's id.
                was = fill_in(step.get("target", {}), args)
                new = {k: v for k, v in patch.get("target", {}).items() if v != was.get(k)}
                step = {**step, **patch, "target": {**step.get("target", {}), **new}}
                if step["op"] == "click" and step["target"]["role"] not in SAFE_ROLES:
                    step["commit"] = True
            now = fill_in(step, args)
            try:
                tab.do(now, lambda: self._write(path, {**last, "state": "sent_unconfirmed"}))
            except Stop as stop:
                state = stop.info["step_state"]
                last.update(state=state, stale=state == "not_sent" and "expect" in now and tab.sees(now["expect"]))
                self._write(path, last)
                stop.info.setdefault("candidates", [{"role": i["role"], "label": i["label"]} for i in tab._view()[0] if i["role"] == "button"])
                return {"stopped_at": n, "of": total, "run_id": last["run_id"], **stop.info, "step": step,
                        "done": list(range(1, n)), "page": self.look(last["run_id"])}
            if patch:
                flow["steps"][n - 1], patch = step, None
                self._write(self.home / f"{last['name']}.json", flow)
                last["file"] = self._flow(last["name"])[1]
            last.update(next=n + 1, state="not_sent", stale=False)
            self._write(path, last)
        return {"done": True, "steps": total, "run_id": last["run_id"]}


def main() -> None:
    client = SweClient(os.environ.get("SWE_URL", "http://127.0.0.1:7331"), timeout_s=30)
    runner = Runner(client, Path(os.environ.get("SWE_FLOWS", ".swe/flows")))
    verb, target, *rest = sys.argv[1:]
    if verb == "run":
        out: Any = runner.run(target, dict(a.split("=", 1) for a in rest))
    elif verb == "resume":
        out = runner.resume(target, int(rest[0]), json.loads(rest[1]) if rest[1:] else None)
    elif verb == "act":
        try:
            Tab(client, target).do(json.loads(rest[0]))
            out = {"ok": True}
        except Stop as stop:
            out = stop.info
    elif verb == "look":
        out = runner.look(target)
    else:
        raise SystemExit(__doc__)
    print(out if isinstance(out, str) else json.dumps(out, indent=1))


if __name__ == "__main__":
    main()
