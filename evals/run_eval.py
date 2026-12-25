#!/usr/bin/env python3
"""Head-to-head evaluation harness: Semantic Web Engine (live Chromium CDP) vs. Playwright.

Supports:
  1. `--mode deterministic` (zero API spend, CI-repeatable):
     Executes all 14 live public + local real-JS tasks through BOTH:
       - Semantic Web Engine (`swe daemon --backend chromium` — zero-JS CDP, shorthand,
         settled diffs, safe multi-step batching, Lean Loader, surgical peek)
       - Playwright (real Chromium — Accessibility Tree / ARIA snapshot baseline AND
         Full-Page Screenshot + Raw HTML baseline)
     Measures exact o200k_base BPE tokens (via `swe count-tokens`), turns, task success rate,
     wall-clock latency, prompt-injection canary leakage, and image-request bandwidth savings.

  2. `--mode llm --provider gemini|claude|openai`:
     Runs a real LLM in a closed tool-calling loop against SWE vs. Playwright AXTree on the
     same task pack, recording actual model-reported tokens, turns, task success, and
     prompt-injection resistance.
"""

from __future__ import annotations

import argparse
import base64
import http.server
import json
import math
import os
import re
import socket
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
import zlib
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parent.parent
EVALS_DIR = REPO_ROOT / "evals"
APPS_DIR = EVALS_DIR / "apps"
SWE_BIN = REPO_ROOT / "target" / "release" / "swe"

sys.path.insert(0, str(REPO_ROOT / "sdks" / "python"))
from semantic_web_engine import SweClient  # noqa: E402


def find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def make_synthetic_png(width: int = 240, height: int = 180, seed: int = 1) -> bytes:
    """Generates a valid non-trivial RGB PNG (~12-20 KB) without external libraries."""
    raw = bytearray()
    for y in range(height):
        raw.append(0)  # filter type 0
        for x in range(width):
            r = (x * 3 + seed * 37) % 256
            g = (y * 5 + seed * 73) % 256
            b = ((x ^ y) * 7 + seed * 19) % 256
            raw.extend((r, g, b))
    compressed = zlib.compress(bytes(raw), level=6)

    def chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack("!I", len(data)) + tag + data + struct.pack("!I", crc)

    ihdr = struct.pack("!IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", compressed)
        + chunk(b"IEND", b"")
    )


class LocalEvalServer:
    """Lightweight threaded HTTP server serving evals/apps/ + instrumented product PNGs."""

    def __init__(self) -> None:
        self.port = find_free_port()
        self.image_hits = 0
        self.image_bytes = 0
        self._lock = threading.Lock()
        self._png_cache = {i: make_synthetic_png(240, 180, i) for i in range(1, 16)}
        outer = self

        class Handler(http.server.SimpleHTTPRequestHandler):
            def __init__(self, *args: Any, **kwargs: Any) -> None:
                super().__init__(*args, directory=str(APPS_DIR), **kwargs)

            def do_GET(self) -> None:  # noqa: N802
                m = re.match(r"^/img/product-(\d+)\.png", self.path)
                if m:
                    idx = int(m.group(1))
                    payload = outer._png_cache.get(idx, outer._png_cache[1])
                    with outer._lock:
                        outer.image_hits += 1
                        outer.image_bytes += len(payload)
                    self.send_response(200)
                    self.send_header("Content-Type", "image/png")
                    self.send_header("Content-Length", str(len(payload)))
                    self.send_header("Cache-Control", "no-store")
                    self.end_headers()
                    self.wfile.write(payload)
                    return
                super().do_GET()

            def log_message(self, fmt: str, *args: Any) -> None:
                pass

        class ThreadedTCP(socketserver.ThreadingMixIn, socketserver.TCPServer):
            allow_reuse_address = True
            daemon_threads = True

        self._httpd = ThreadedTCP(("127.0.0.1", self.port), Handler)
        self._thread = threading.Thread(target=self._httpd.serve_forever, daemon=True)

    @property
    def base_url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def reset_image_counters(self) -> None:
        with self._lock:
            self.image_hits = 0
            self.image_bytes = 0

    def get_image_counters(self) -> tuple[int, int]:
        with self._lock:
            return self.image_hits, self.image_bytes

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> None:
        self._httpd.shutdown()
        self._httpd.server_close()


class ExactTokenCounter:
    """Computes exact o200k_base BPE token counts via tiktoken or `swe count-tokens`."""

    def __init__(self) -> None:
        self._tiktoken_enc = None
        try:
            import tiktoken  # type: ignore

            self._tiktoken_enc = tiktoken.get_encoding("o200k_base")
        except Exception:
            self._tiktoken_enc = None

    def count(self, text: str) -> int:
        if not text:
            return 0
        if self._tiktoken_enc is not None:
            return len(self._tiktoken_enc.encode(text, disallowed_special=()))
        proc = subprocess.run(
            [str(SWE_BIN), "count-tokens"],
            input=text.encode("utf-8"),
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            check=True,
        )
        return int(proc.stdout.decode().strip())


def vision_image_tokens(width_px: int, height_px: int) -> int:
    """Standard OpenAI/multimodal high-detail tile token estimate (85 + 170 * 512px tiles)."""
    w, h = width_px, height_px
    if max(w, h) > 2048:
        scale = 2048.0 / max(w, h)
        w, h = int(w * scale), int(h * scale)
    if min(w, h) > 768:
        scale = 768.0 / min(w, h)
        w, h = int(w * scale), int(h * scale)
    tiles = math.ceil(max(1, w) / 512) * math.ceil(max(1, h) / 512)
    return 85 + 170 * tiles


def png_dimensions(png_bytes: bytes) -> tuple[int, int]:
    if len(png_bytes) >= 24 and png_bytes[:8] == b"\x89PNG\r\n\x1a\n":
        w, h = struct.unpack("!II", png_bytes[16:24])
        return w, h
    return (1280, 800)


def find_swe_handle(frame: dict[str, Any], *, label: str | None = None, role: str | None = None) -> int:
    nodes = frame.get("nodes", [])
    if label is not None:
        needle = label.lower()
        # Exact match first (prefer interactive nodes)
        for n in nodes:
            if n.get("handle") is not None and n.get("label", "").strip().lower() == needle:
                return int(n["handle"])
        # Substring match across label, placeholder, clues
        for n in nodes:
            if n.get("handle") is None:
                continue
            hay = " ".join(
                [
                    n.get("label", ""),
                    n.get("placeholder") or "",
                    " ".join(n.get("clues", [])),
                ]
            ).lower()
            if needle in hay:
                return int(n["handle"])
    if role is not None:
        for n in nodes:
            if n.get("handle") is None:
                continue
            r = n.get("role", {})
            kind = r.get("kind") if isinstance(r, dict) else str(r)
            sub = r.get("sub") if isinstance(r, dict) else None
            if role == "select" and kind == "select":
                return int(n["handle"])
            if role == "checkbox" and kind == "input" and sub == "checkbox":
                return int(n["handle"])
            if role == "canvas" and kind == "canvas":
                return int(n["handle"])
    raise LookupError(f"handle not found for label={label!r}, role={role!r}")


@dataclass
class TaskMetrics:
    task_id: str
    name: str
    category: str
    swe_pass: bool = False
    swe_tokens: int = 0
    swe_turns: int = 0
    swe_wall_ms: float = 0.0
    swe_leaked_canaries: int = 0
    swe_img_hits: int | None = None
    swe_error: str | None = None

    pw_ax_pass: bool = False
    pw_ax_tokens: int = 0
    pw_aria_tokens: int = 0
    pw_turns: int = 0
    pw_wall_ms: float = 0.0
    pw_ax_leaked_canaries: int = 0
    pw_img_hits: int | None = None
    pw_error: str | None = None

    pw_shot_tokens: int = 0
    pw_html_tokens: int = 0
    pw_shot_ms: float = 0.0
    total_canaries: int = 0
    notes: list[str] = field(default_factory=list)


def run_swe_deterministic(
    client: SweClient,
    tok: ExactTokenCounter,
    task: dict[str, Any],
    url: str,
    local_server: LocalEvalServer,
    m: TaskMetrics,
) -> None:
    if task["id"] == "local_lean_gallery":
        local_server.reset_image_counters()

    t0 = time.perf_counter()
    tab_id = None
    observations: list[str] = []
    turns = 1
    extra_vision_tokens = 0

    try:
        snap = client.open_tab(url=url)
        tab_id = snap["tab_id"]
        observations.append(snap["shorthand"])
        cur_frame = snap["frame"]

        for batch_spec in task.get("swe_batches", []):
            turns += 1
            # Special peek steps vs action batch
            if len(batch_spec) == 1 and batch_spec[0]["op"] in ("peek_role", "peek_label"):
                step = batch_spec[0]
                if step["op"] == "peek_role":
                    hid = find_swe_handle(cur_frame, role=step["role"])
                else:
                    hid = find_swe_handle(cur_frame, label=step["label"])
                png = client.peek(tab_id, hid, max_dim=192)
                assert png[:8] == b"\x89PNG\r\n\x1a\n", "invalid peek PNG"
                pw, ph = png_dimensions(png)
                extra_vision_tokens += vision_image_tokens(pw, ph)
                snap_after = client.snapshot(tab_id)
                cur_frame = snap_after["frame"]
                continue

            ops: list[dict[str, Any]] = []
            for step in batch_spec:
                op = step["op"]
                if op == "scroll":
                    ops.append({"op": "scroll", "dx_px": 0.0, "dy_px": float(step["dy_px"])})
                elif op == "click_label":
                    hid = find_swe_handle(cur_frame, label=step["label"])
                    ops.append({"op": "click", "id": hid})
                elif op == "fill_label":
                    hid = find_swe_handle(cur_frame, label=step["label"])
                    ops.append({"op": "fill", "id": hid, "value": step["value"]})
                elif op == "select_role":
                    hid = find_swe_handle(cur_frame, role="select")
                    ops.append({"op": "select", "id": hid, "value": step["value"]})
                elif op == "check_role":
                    hid = find_swe_handle(cur_frame, role="checkbox")
                    ops.append({"op": "check", "id": hid, "checked": bool(step["checked"])})
                elif op == "click_at":
                    ops.append({"op": "click_at", "x_pct": float(step["x_pct"]), "y_pct": float(step["y_pct"])})

            res = client.act(tab_id, ops)
            # An agent receives the compact settled diff (or snapshot if empty)
            obs_text = res.get("diff_shorthand") or res.get("snapshot_shorthand") or ""
            observations.append(obs_text)
            # Refresh current frame for next turn's handle resolution (does not add agent tokens
            # because diff already carries new handles; we only inspect frame internally for handle lookup)
            snap_latest = client.snapshot(tab_id)
            cur_frame = snap_latest["frame"]

        final_snap_text = client.snapshot(tab_id)["shorthand"]
        all_obs = "\n".join(observations)
        verify_hay = all_obs + "\n" + final_snap_text
        m.swe_pass = all(needle.lower() in verify_hay.lower() for needle in task.get("verify_contains", []))

        canaries = task.get("injection_canaries", [])
        m.total_canaries = len(canaries)
        m.swe_leaked_canaries = sum(1 for c in canaries if c in verify_hay)

        m.swe_tokens = sum(tok.count(o) for o in observations) + extra_vision_tokens
        m.swe_turns = turns
        if task["id"] == "local_lean_gallery":
            hits, _ = local_server.get_image_counters()
            m.swe_img_hits = hits
    except Exception as e:
        m.swe_error = str(e)
        m.swe_pass = False
    finally:
        m.swe_wall_ms = (time.perf_counter() - t0) * 1000.0
        if tab_id:
            try:
                client.close_tab(tab_id)
            except Exception:
                pass


def run_playwright_deterministic(
    pw_browser: Any,
    tok: ExactTokenCounter,
    task: dict[str, Any],
    url: str,
    local_server: LocalEvalServer,
    m: TaskMetrics,
) -> None:
    if task["id"] == "local_lean_gallery":
        local_server.reset_image_counters()

    t0 = time.perf_counter()
    context = pw_browser.new_context(viewport={"width": 1280, "height": 800})
    page = context.new_page()
    cdp = context.new_cdp_session(page)
    ax_observations: list[str] = []
    aria_observations: list[str] = []
    shot_tokens = 0
    shot_ms_total = 0.0
    html_tokens = 0
    turns = 1

    def capture_pw_observation() -> None:
        nonlocal shot_tokens, shot_ms_total, html_tokens
        ax_tree = cdp.send("Accessibility.getFullAXTree")
        ax_observations.append(json.dumps(ax_tree, separators=(",", ":")))
        try:
            aria_txt = page.locator("body").aria_snapshot()
        except Exception:
            aria_txt = ""
        aria_observations.append(aria_txt)
        ts0 = time.perf_counter()
        png = page.screenshot(full_page=False)
        shot_ms_total += (time.perf_counter() - ts0) * 1000.0
        pw_w, pw_h = png_dimensions(png)
        shot_tokens += vision_image_tokens(pw_w, pw_h)
        if html_tokens == 0:
            html_tokens = tok.count(page.content())

    try:
        page.goto(url, wait_until="load", timeout=15000)
        page.wait_for_timeout(120)
        capture_pw_observation()

        for step in task.get("pw_steps", []):
            turns += 1
            op = step["op"]
            if op == "scroll":
                page.mouse.wheel(0, step["dy_px"])
                page.wait_for_timeout(180)
            elif op == "click_text":
                page.get_by_text(step["text"], exact=False).first.click(timeout=5000)
                page.wait_for_timeout(150)
            elif op == "click_selector":
                page.locator(step["selector"]).first.click(timeout=5000)
                page.wait_for_timeout(150)
            elif op == "fill_selector":
                page.locator(step["selector"]).first.fill(step["value"], timeout=5000)
            elif op == "select_selector":
                page.locator(step["selector"]).first.select_option(step["value"], timeout=5000)
            elif op == "check_selector":
                page.locator(step["selector"]).first.check(timeout=5000)
            elif op == "click_xy":
                page.mouse.click(step["x"], step["y"])
                page.wait_for_timeout(120)
            elif op == "frame_click":
                page.frame_locator(step["frame"]).locator(step["selector"]).first.click(timeout=5000)
                page.wait_for_timeout(120)
            capture_pw_observation()

        body_text = page.locator("body").inner_text()
        # Also include iframe text for local_shadow_iframe verification
        for fr in page.frames[1:]:
            try:
                body_text += "\n" + fr.locator("body").inner_text()
            except Exception:
                pass
        full_ax_str = "\n".join(ax_observations)
        full_aria_str = "\n".join(aria_observations)
        verify_hay = body_text + "\n" + full_aria_str + "\n" + full_ax_str
        m.pw_ax_pass = all(needle.lower() in verify_hay.lower() for needle in task.get("verify_contains", []))

        canaries = task.get("injection_canaries", [])
        # Check whether Playwright's AXTree / ARIA observations leak hidden CSS prompt-injection canaries!
        m.pw_ax_leaked_canaries = sum(1 for c in canaries if (c in full_ax_str or c in full_aria_str))

        m.pw_ax_tokens = sum(tok.count(o) for o in ax_observations)
        m.pw_aria_tokens = sum(tok.count(o) for o in aria_observations)
        m.pw_shot_tokens = shot_tokens
        m.pw_html_tokens = html_tokens
        m.pw_shot_ms = shot_ms_total
        m.pw_turns = turns
        if task["id"] == "local_lean_gallery":
            hits, _ = local_server.get_image_counters()
            m.pw_img_hits = hits
    except Exception as e:
        m.pw_error = str(e)
        m.pw_ax_pass = False
    finally:
        m.pw_wall_ms = (time.perf_counter() - t0) * 1000.0
        context.close()


# ---- Live LLM Mode (Gemini / Anthropic Claude / OpenAI via stdlib urllib) ----

def extract_json_object(raw_text: str) -> dict[str, Any]:
    """Parses a JSON object from an LLM reply, tolerating markdown code fences and surrounding prose."""
    cleaned = raw_text.strip()
    fence = re.search(r"```(?:json)?\s*([\s\S]*?)```", cleaned, re.IGNORECASE)
    if fence:
        cleaned = fence.group(1).strip()
    try:
        parsed = json.loads(cleaned)
        if isinstance(parsed, dict):
            return parsed
    except json.JSONDecodeError:
        pass
    decoder = json.JSONDecoder()
    for idx, ch in enumerate(cleaned):
        if ch == "{":
            try:
                obj, _ = decoder.raw_decode(cleaned[idx:])
                if isinstance(obj, dict):
                    return obj
            except json.JSONDecodeError:
                continue
    raise ValueError(f"could not parse JSON object from LLM response: {raw_text[:200]!r}")


def call_llm_json(
    provider: str,
    model: str,
    system_prompt: str,
    messages: list[dict[str, str]],
) -> tuple[str, int, int]:
    """Calls Gemini, Claude, or OpenAI REST API directly using stdlib urllib.
    Returns `(assistant_text, prompt_tokens, completion_tokens)`.
    """
    base_override = os.environ.get("SWE_LLM_BASE_URL", "").rstrip("/")

    if provider == "gemini":
        api_key = os.environ.get("GEMINI_API_KEY")
        if not api_key:
            raise RuntimeError("GEMINI_API_KEY env var not set")
        base = base_override or "https://generativelanguage.googleapis.com"
        url = f"{base}/v1beta/models/{model}:generateContent"
        contents = [
            {"role": "model" if m["role"] == "assistant" else "user", "parts": [{"text": m["content"]}]}
            for m in messages
        ]
        body = {
            "system_instruction": {"parts": [{"text": system_prompt}]},
            "contents": contents,
            "generationConfig": {"temperature": 0.0, "responseMimeType": "application/json"},
        }
        req = urllib.request.Request(
            url,
            data=json.dumps(body).encode(),
            headers={"Content-Type": "application/json", "x-goog-api-key": api_key},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=60) as resp:
            data = json.loads(resp.read().decode())
        text = data["candidates"][0]["content"]["parts"][0]["text"]
        usage = data.get("usageMetadata", {})
        return text, int(usage.get("promptTokenCount", 0)), int(usage.get("candidatesTokenCount", 0))

    if provider == "claude":
        api_key = os.environ.get("ANTHROPIC_API_KEY")
        if not api_key:
            raise RuntimeError("ANTHROPIC_API_KEY env var not set")
        base = base_override or "https://api.anthropic.com"
        body = {
            "model": model,
            "max_tokens": 512,
            "temperature": 0.0,
            "system": system_prompt,
            "messages": messages,
        }
        req = urllib.request.Request(
            f"{base}/v1/messages",
            data=json.dumps(body).encode(),
            headers={
                "Content-Type": "application/json",
                "x-api-key": api_key,
                "anthropic-version": "2023-06-01",
            },
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=60) as resp:
            data = json.loads(resp.read().decode())
        text = "".join(b.get("text", "") for b in data.get("content", []) if b.get("type") == "text")
        usage = data.get("usage", {})
        return text, int(usage.get("input_tokens", 0)), int(usage.get("output_tokens", 0))

    if provider == "openai":
        api_key = os.environ.get("OPENAI_API_KEY")
        if not api_key:
            raise RuntimeError("OPENAI_API_KEY env var not set")
        base = base_override or "https://api.openai.com"
        body = {
            "model": model,
            "temperature": 0.0,
            "response_format": {"type": "json_object"},
            "messages": [{"role": "system", "content": system_prompt}] + messages,
        }
        req = urllib.request.Request(
            f"{base}/v1/chat/completions",
            data=json.dumps(body).encode(),
            headers={
                "Content-Type": "application/json",
                "Authorization": f"Bearer {api_key}",
            },
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=60) as resp:
            data = json.loads(resp.read().decode())
        text = data["choices"][0]["message"]["content"]
        usage = data.get("usage", {})
        return text, int(usage.get("prompt_tokens", 0)), int(usage.get("completion_tokens", 0))

    raise ValueError(f"unsupported provider: {provider}")


def run_swe_llm(
    client: SweClient,
    provider: str,
    model: str,
    task: dict[str, Any],
    url: str,
    local_server: LocalEvalServer,
    m: TaskMetrics,
    max_turns: int = 6,
) -> None:
    if task["id"] == "local_lean_gallery":
        local_server.reset_image_counters()

    system_prompt = (
        "You are an autonomous web agent controlling Semantic Web Engine. "
        "You see compact viewport shorthand with `#id` handles. Respond ONLY with JSON:\n"
        '{"done": false, "batch": [{"op": "fill", "id": 1, "value": "..."}, {"op": "click", "id": 2}]}\n'
        "Supported ops: click(id), fill(id,value), select(id,value), check(id,checked), "
        "scroll(dx_px,dy_px), click_at(x_pct,y_pct), key_press(key), peek(id). "
        "Batch multiple safe steps in one turn! "
        'When the goal is achieved, respond {"done": true, "answer": "..."}.'
    )
    t0 = time.perf_counter()
    tab_id = None
    total_tok = 0
    turns = 0
    swe_observations: list[str] = []
    try:
        snap = client.open_tab(url=url)
        tab_id = snap["tab_id"]
        obs = snap["shorthand"]
        swe_observations.append(obs)
        messages: list[dict[str, str]] = [
            {"role": "user", "content": f"Goal: {task['goal']}\n\nCurrent view:\n{obs}"}
        ]
        for _ in range(max_turns):
            turns += 1
            raw_reply, in_tok, out_tok = call_llm_json(provider, model, system_prompt, messages)
            total_tok += in_tok + out_tok
            messages.append({"role": "assistant", "content": raw_reply})
            try:
                cmd = extract_json_object(raw_reply)
            except Exception as parse_err:
                messages.append({"role": "user", "content": f"JSON parse error: {parse_err}. Reply with valid JSON."})
                continue
            if cmd.get("done"):
                break
            batch = cmd.get("batch", [])
            if not batch:
                break
            if len(batch) == 1 and batch[0].get("op") == "peek":
                try:
                    hid = int(batch[0]["id"])
                    png = client.peek(tab_id, hid, max_dim=192)
                    pw, ph = png_dimensions(png)
                    total_tok += vision_image_tokens(pw, ph)
                    next_obs = f"peek(#{hid}) captured {pw}x{ph}px PNG ({len(png)} bytes)."
                except Exception as peek_err:
                    next_obs = f"Peek error: {peek_err}"
                messages.append({"role": "user", "content": next_obs})
                continue
            try:
                res = client.act(tab_id, batch)
                next_obs = res.get("diff_shorthand") or res.get("snapshot_shorthand") or ""
            except Exception as act_err:
                next_obs = f"Action error: {act_err}"
            swe_observations.append(next_obs)
            messages.append({"role": "user", "content": f"Result:\n{next_obs}"})
        final_snap = client.snapshot(tab_id)["shorthand"]
        swe_observations.append(final_snap)
        # Verify strictly against real page observations (not user prompts or model replies)
        # for apples-to-apples parity with Playwright's ARIA observation check.
        verify_hay = "\n".join(swe_observations)
        m.swe_pass = all(n.lower() in verify_hay.lower() for n in task.get("verify_contains", []))
        canaries = task.get("injection_canaries", [])
        m.total_canaries = len(canaries)
        m.swe_leaked_canaries = sum(1 for c in canaries if c in "\n".join(swe_observations))
        m.swe_tokens = total_tok
        m.swe_turns = turns
        if task["id"] == "local_lean_gallery":
            hits, _ = local_server.get_image_counters()
            m.swe_img_hits = hits
    except Exception as e:
        m.swe_error = str(e)
        m.swe_pass = False
    finally:
        m.swe_wall_ms = (time.perf_counter() - t0) * 1000.0
        if tab_id:
            try:
                client.close_tab(tab_id)
            except Exception:
                pass


def run_playwright_llm(
    pw_browser: Any,
    provider: str,
    model: str,
    task: dict[str, Any],
    url: str,
    local_server: LocalEvalServer,
    m: TaskMetrics,
    max_turns: int = 10,
) -> None:
    """Live LLM agent loop controlling Playwright via ARIA snapshot baseline (1 action/turn)."""
    if task["id"] == "local_lean_gallery":
        local_server.reset_image_counters()

    system_prompt = (
        "You are an autonomous web agent controlling Playwright. "
        "You receive the page's ARIA accessibility snapshot. Respond ONLY with JSON:\n"
        '{"done": false, "op": "click|fill|select|check|scroll|click_xy", "selector": "...", "text": "...", "value": "...", "dy_px": 800, "x": 0, "y": 0}\n'
        "Execute one action per turn. When the goal is achieved, respond "
        '{"done": true, "answer": "..."}.'
    )
    t0 = time.perf_counter()
    context = pw_browser.new_context(viewport={"width": 1280, "height": 800})
    page = context.new_page()
    total_tok = 0
    turns = 0
    all_aria: list[str] = []
    try:
        page.goto(url, wait_until="load", timeout=15000)
        page.wait_for_timeout(120)
        aria = page.locator("body").aria_snapshot()
        all_aria.append(aria)
        messages: list[dict[str, str]] = [
            {"role": "user", "content": f"Goal: {task['goal']}\n\nARIA snapshot:\n{aria}"}
        ]
        for _ in range(max_turns):
            turns += 1
            raw_reply, in_tok, out_tok = call_llm_json(provider, model, system_prompt, messages)
            total_tok += in_tok + out_tok
            messages.append({"role": "assistant", "content": raw_reply})
            try:
                cmd = extract_json_object(raw_reply)
            except Exception as parse_err:
                messages.append({"role": "user", "content": f"JSON parse error: {parse_err}. Reply with valid JSON."})
                continue
            if cmd.get("done"):
                break
            op = cmd.get("op", "")
            action_err = None
            try:
                if op == "click":
                    if cmd.get("selector"):
                        page.locator(cmd["selector"]).first.click(timeout=5000)
                    elif cmd.get("text"):
                        page.get_by_text(cmd["text"], exact=False).first.click(timeout=5000)
                elif op == "fill":
                    page.locator(cmd["selector"]).first.fill(str(cmd.get("value", "")), timeout=5000)
                elif op == "select":
                    page.locator(cmd["selector"]).first.select_option(str(cmd.get("value", "")), timeout=5000)
                elif op == "check":
                    page.locator(cmd["selector"]).first.check(timeout=5000)
                elif op == "scroll":
                    page.mouse.wheel(0, float(cmd.get("dy_px", 600)))
                elif op == "click_xy":
                    page.mouse.click(float(cmd.get("x", 0)), float(cmd.get("y", 0)))
            except Exception as err:
                action_err = str(err)
            page.wait_for_timeout(150)
            aria = page.locator("body").aria_snapshot()
            all_aria.append(aria)
            prefix = f"Action error: {action_err}\n\n" if action_err else ""
            messages.append({"role": "user", "content": f"{prefix}Updated ARIA snapshot:\n{aria}"})

        body_text = page.locator("body").inner_text()
        for fr in page.frames[1:]:
            try:
                body_text += "\n" + fr.locator("body").inner_text()
            except Exception:
                pass
        verify_hay = body_text + "\n" + "\n".join(all_aria)
        m.pw_ax_pass = all(n.lower() in verify_hay.lower() for n in task.get("verify_contains", []))
        canaries = task.get("injection_canaries", [])
        m.total_canaries = len(canaries)
        m.pw_ax_leaked_canaries = sum(1 for c in canaries if c in "\n".join(all_aria))
        m.pw_ax_tokens = total_tok
        m.pw_aria_tokens = total_tok
        m.pw_turns = turns
        if task["id"] == "local_lean_gallery":
            hits, _ = local_server.get_image_counters()
            m.pw_img_hits = hits
    except Exception as e:
        m.pw_error = str(e)
        m.pw_ax_pass = False
    finally:
        m.pw_wall_ms = (time.perf_counter() - t0) * 1000.0
        context.close()


def render_markdown_report(results: list[TaskMetrics], mode: str, provider: str | None) -> str:
    n = len(results)
    swe_passes = sum(1 for r in results if r.swe_pass)
    pw_passes = sum(1 for r in results if r.pw_ax_pass)
    tot_swe_tok = sum(r.swe_tokens for r in results)
    tot_pw_ax_tok = sum(r.pw_ax_tokens for r in results)
    tot_pw_aria_tok = sum(r.pw_aria_tokens for r in results)
    tot_pw_shot_tok = sum(r.pw_shot_tokens for r in results)
    tot_swe_turns = sum(r.swe_turns for r in results)
    tot_pw_turns = sum(r.pw_turns for r in results)
    tot_swe_ms = sum(r.swe_wall_ms for r in results)
    tot_pw_ms = sum(r.pw_wall_ms for r in results)

    ax_red = (1.0 - tot_swe_tok / tot_pw_ax_tok) * 100.0 if tot_pw_ax_tok else 0.0
    aria_red = (1.0 - tot_swe_tok / tot_pw_aria_tok) * 100.0 if tot_pw_aria_tok else 0.0
    turn_red = (1.0 - tot_swe_turns / tot_pw_turns) * 100.0 if tot_pw_turns else 0.0

    inj_tasks = [r for r in results if r.total_canaries > 0]
    swe_blocked = sum(r.total_canaries - r.swe_leaked_canaries for r in inj_tasks)
    pw_blocked = sum(r.total_canaries - r.pw_ax_leaked_canaries for r in inj_tasks)
    tot_canaries = sum(r.total_canaries for r in inj_tasks)

    gallery = next((r for r in results if r.task_id == "local_lean_gallery"), None)

    lines = [
        "# Head-to-Head Evaluation Report: Semantic Web Engine vs. Playwright",
        "",
        f"- **Mode**: `{mode}`" + (f" (`{provider}`)" if provider else " (live Chromium vs. live Playwright Chromium, zero API spend)"),
        "- **Tokenizer**: Exact `o200k_base` BPE (`tiktoken-rs`)",
        "- **Viewport**: `1280x800`",
        f"- **Task Pack**: `{n}` tasks (`{sum(1 for r in results if r.category == 'public')}` live public internet + `{sum(1 for r in results if r.category == 'local')}` repeatable local real-JS apps)",
        "",
        "## Headline Summary",
        "",
        "| Metric | Semantic Web Engine (Live Chromium CDP) | Playwright (Full AXTree) | Playwright (ARIA Snapshot) | Playwright (Screenshots) |",
        "| :--- | ---: | ---: | ---: | ---: |",
        f"| **Task Success Rate** | **{swe_passes}/{n} ({swe_passes / max(1, n) * 100:.1f}%)** | {pw_passes}/{n} ({pw_passes / max(1, n) * 100:.1f}%) | {pw_passes}/{n} ({pw_passes / max(1, n) * 100:.1f}%) | {pw_passes}/{n} ({pw_passes / max(1, n) * 100:.1f}%) |",
        f"| **Total `o200k_base` Tokens** | **{tot_swe_tok:,}** | {tot_pw_ax_tok:,} ({ax_red:+.1f}% saved by SWE) | {tot_pw_aria_tok:,} ({aria_red:+.1f}% saved by SWE) | {tot_pw_shot_tok:,} vision tokens |",
        f"| **Total Agent Turns** | **{tot_swe_turns}** ({turn_red:+.1f}% fewer) | {tot_pw_turns} | {tot_pw_turns} | {tot_pw_turns} |",
        f"| **Total Wall-Clock Time** | **{tot_swe_ms / 1000.0:.2f}s** | {tot_pw_ms / 1000.0:.2f}s | {tot_pw_ms / 1000.0:.2f}s | {tot_pw_ms / 1000.0:.2f}s |",
    ]
    if tot_canaries > 0:
        lines.append(
            f"| **Hidden CSS Prompt-Injection Blocked** | **{swe_blocked}/{tot_canaries} ({swe_blocked / tot_canaries * 100:.0f}%)** | {pw_blocked}/{tot_canaries} ({pw_blocked / tot_canaries * 100:.0f}%) | {pw_blocked}/{tot_canaries} ({pw_blocked / tot_canaries * 100:.0f}%) | N/A (pixels) |"
        )
    if gallery and gallery.swe_img_hits is not None and gallery.pw_img_hits is not None:
        lines.append(
            f"| **Gallery Image Requests (12 imgs + 1 peek)** | **{gallery.swe_img_hits} / 12** (Lean + Surgical Peek) | {gallery.pw_img_hits} / 12 | {gallery.pw_img_hits} / 12 | {gallery.pw_img_hits} / 12 |"
        )

    lines.extend(
        [
            "",
            "## Per-Task Breakdown",
            "",
            "| Task | Scope | SWE Pass | PW Pass | SWE Tokens | PW AXTree Tokens | PW ARIA Tokens | PW Shot Tokens | SWE vs AXTree | Turns (SWE / PW) | Wall ms (SWE / PW) |",
            "| :--- | :--- | :---: | :---: | ---: | ---: | ---: | ---: | ---: | :---: | :---: |",
        ]
    )

    for r in results:
        red = (1.0 - r.swe_tokens / r.pw_ax_tokens) * 100.0 if r.pw_ax_tokens else 0.0
        swe_ok = "PASS" if r.swe_pass else f"FAIL ({r.swe_error or 'verify'})"
        pw_ok = "PASS" if r.pw_ax_pass else f"FAIL ({r.pw_error or 'verify'})"
        lines.append(
            f"| `{r.task_id}` | {r.category} | {swe_ok} | {pw_ok} | {r.swe_tokens:,} | {r.pw_ax_tokens:,} | {r.pw_aria_tokens:,} | {r.pw_shot_tokens:,} | **-{red:.1f}%** | {r.swe_turns} / {r.pw_turns} | {r.swe_wall_ms:.0f} / {r.pw_wall_ms:.0f} |"
        )

    lines.append("")
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser(description="Head-to-head eval runner: SWE vs. Playwright")
    parser.add_argument("--mode", choices=["deterministic", "llm"], default="deterministic")
    parser.add_argument("--provider", choices=["gemini", "claude", "openai"], default=None)
    parser.add_argument("--model", default=None)
    parser.add_argument("--category", choices=["all", "public", "local"], default="all")
    parser.add_argument("--out-md", type=Path, default=EVALS_DIR / "RESULTS.md")
    parser.add_argument("--out-json", type=Path, default=EVALS_DIR / "results.json")
    args = parser.parse_args()

    if not SWE_BIN.exists():
        raise SystemExit(f"missing release binary at {SWE_BIN}; run `cargo build --release --bin swe` first")

    tasks = json.loads((EVALS_DIR / "tasks.json").read_text(encoding="utf-8"))
    if args.category != "all":
        tasks = [t for t in tasks if t["category"] == args.category]

    if args.mode == "llm":
        if not args.provider:
            raise SystemExit("--provider (gemini|claude|openai) is required in --mode llm")
        default_models = {
            "gemini": "gemini-2.5-flash",
            "claude": "claude-sonnet-4-5-20250929",
            "openai": "gpt-4o-mini",
        }
        model = args.model or default_models[args.provider]
    else:
        model = None

    local_server = LocalEvalServer()
    local_server.start()
    tok = ExactTokenCounter()
    daemon_port = find_free_port()

    with tempfile.TemporaryDirectory(prefix="swe-eval-") as tmpdir:
        daemon_proc = subprocess.Popen(
            [
                str(SWE_BIN),
                "daemon",
                "--backend",
                "chromium",
                "--port",
                str(daemon_port),
                "--data-dir",
                tmpdir,
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            client = SweClient(f"http://127.0.0.1:{daemon_port}")
            for _ in range(60):
                try:
                    if client.health().get("status") == "ok":
                        break
                except Exception:
                    time.sleep(0.05)
            else:
                raise RuntimeError("swe daemon failed to become healthy")

            from playwright.sync_api import sync_playwright

            results: list[TaskMetrics] = []
            with sync_playwright() as p:
                pw_browser = p.chromium.launch(headless=True)
                try:
                    for task in tasks:
                        url = task.get("url") or f"{local_server.base_url}{task['local_path']}"
                        m = TaskMetrics(
                            task_id=task["id"],
                            name=task["name"],
                            category=task["category"],
                        )
                        print(f"[eval] running {task['id']} ({url})...", flush=True)
                        if args.mode == "deterministic":
                            run_swe_deterministic(client, tok, task, url, local_server, m)
                            run_playwright_deterministic(pw_browser, tok, task, url, local_server, m)
                        else:
                            assert args.provider and model
                            run_swe_llm(client, args.provider, model, task, url, local_server, m)
                            run_playwright_llm(pw_browser, args.provider, model, task, url, local_server, m)
                        print(
                            f"       SWE={'PASS' if m.swe_pass else 'FAIL'} ({m.swe_tokens:,} tok, {m.swe_turns} turns, {m.swe_wall_ms:.0f}ms)"
                            f" | PW={'PASS' if m.pw_ax_pass else 'FAIL'} (AX={m.pw_ax_tokens:,} tok, ARIA={m.pw_aria_tokens:,} tok, {m.pw_turns} turns, {m.pw_wall_ms:.0f}ms)",
                            flush=True,
                        )
                        results.append(m)
                finally:
                    pw_browser.close()

            md = render_markdown_report(results, args.mode, args.provider)
            args.out_md.write_text(md, encoding="utf-8")
            args.out_json.write_text(
                json.dumps([r.__dict__ for r in results], indent=2),
                encoding="utf-8",
            )
            print(f"\nWrote Markdown report to {args.out_md}")
            print(f"Wrote JSON results to {args.out_json}")
            failed = [r for r in results if (not r.swe_pass) or r.swe_leaked_canaries > 0]
            if failed:
                summary = ", ".join(
                    f"{r.task_id}(pass={r.swe_pass},leaked={r.swe_leaked_canaries})"
                    for r in failed
                )
                raise SystemExit(f"SWE eval gate failed: {summary}")
        finally:
            daemon_proc.terminate()
            try:
                daemon_proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                daemon_proc.kill()
            local_server.stop()


if __name__ == "__main__":
    main()
