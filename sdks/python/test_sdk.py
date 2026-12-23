"""End-to-end test of the Python SDK against a live `swe daemon` process."""

import os
import subprocess
import sys
import tempfile
import time
import urllib.error

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from semantic_web_engine import SweClient


def find_handle(shorthand: str, needle: str) -> int:
    for line in shorthand.splitlines():
        for seg in line.split("|"):
            t = seg.strip()
            if t.startswith("#") and needle in t:
                return int(t[1:].split()[0])
    raise AssertionError(f"handle for {needle!r} not found in:\n{shorthand}")


def main() -> None:
    repo_root = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
    swe_bin = os.path.join(repo_root, "target", "release", "swe")
    assert os.path.exists(swe_bin), f"missing release binary at {swe_bin}"

    port = 17331
    secret = "py-sdk-bearer-secret-42"
    with tempfile.TemporaryDirectory() as tmpdir:
        proc = subprocess.Popen(
            [
                swe_bin,
                "daemon",
                "--port",
                str(port),
                "--data-dir",
                tmpdir,
                "--auth-token",
                secret,
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            unauth_client = SweClient(f"http://127.0.0.1:{port}")
            wrong_client = SweClient(f"http://127.0.0.1:{port}", auth_token="wrong-token")
            client = SweClient(f"http://127.0.0.1:{port}", auth_token=secret)

            # /health MUST stay accessible without bearer token
            for _ in range(40):
                try:
                    h = unauth_client.health()
                    if h.get("status") == "ok":
                        break
                except Exception:
                    time.sleep(0.05)
            else:
                raise RuntimeError("daemon failed to start in time")

            # Protected routes MUST reject missing or wrong bearer token with HTTP 401
            for bad in (unauth_client, wrong_client):
                try:
                    bad.list_tabs()
                    raise AssertionError("expected HTTP 401 for unauthorized client")
                except urllib.error.HTTPError as e:
                    assert e.code == 401, f"expected 401, got {e.code}"

            snap = client.open_tab(url="fixture://shop-checkout", profile="py-test")
            tab_id = snap["tab_id"]
            assert "Checkout — Acme Store" in snap["shorthand"]

            # Layer 1 SWE1 binary frame check
            bin_frame = client.snapshot_binary(tab_id)
            assert bin_frame.kind == 1
            assert bin_frame.payload_len > 100

            # Surgical peek PNG check
            img_id = find_handle(snap["shorthand"], "coffee-grinder.jpg")
            png = client.peek(tab_id, img_id, max_dim=128)
            assert png[:8] == b"\x89PNG\r\n\x1a\n"

            # 4-step transactional batch
            res = client.act(
                tab_id,
                [
                    {"op": "fill", "id": find_handle(snap["shorthand"], "Full name"), "value": "Jane Doe"},
                    {"op": "fill", "id": find_handle(snap["shorthand"], "Email"), "value": "jane@example.com"},
                    {"op": "select", "id": find_handle(snap["shorthand"], "Shipping"), "value": "Express ($12)"},
                    {"op": "click", "id": find_handle(snap["shorthand"], "Continue to Payment")},
                ],
            )
            assert res["completed"] == 4 and res["total"] == 4
            assert "Verify Address" in res["diff_shorthand"]
            assert "! occluded:" in res["diff_shorthand"]

            # Tab hibernation + lazy rehydration preserving live DOM state (modal still open!)
            hib = client.hibernate_tab(tab_id)
            assert hib["lifecycle"] == "hibernated"
            assert unauth_client.health()["hibernated_tabs"] == 1
            assert unauth_client.health()["active_tabs"] == 0
            woken = client.snapshot(tab_id)
            assert "Verify Address" in woken["shorthand"]
            assert client.list_tabs()[0]["lifecycle"] == "active"

            # Live takeover render + HTTP POST handback MUST work without bearer token (UUID-secured)
            tk = client.start_takeover(tab_id)
            assert "/takeover/tk_" in tk["takeover_url"]
            tk_html = unauth_client.render_takeover_html(tk["token"])
            assert "Hand Back to Agent" in tk_html
            handback_html = unauth_client.handback_takeover(tk["token"])
            assert "Zero-paint lean mode restored" in handback_html

            # A request that `run` refuses says why.
            try:
                client.run(name="missing", args={})
                raise AssertionError("expected a missing flow to be refused")
            except urllib.error.HTTPError as e:
                assert e.code == 409 and "missing.json" in str(e), e

            # Security: file:// local file read MUST be rejected with HTTP 400!
            try:
                client.open_tab(url="file:///etc/hosts")
                raise AssertionError("expected file:// open_tab to be rejected")
            except urllib.error.HTTPError as e:
                assert e.code == 400
                assert "file" in str(e) and b"file" in e.read(), e

            client.close_tab(tab_id)
            assert client.list_tabs() == []
            print("Python SDK live daemon E2E test: PASS")
        finally:
            proc.terminate()
            proc.wait(timeout=5)


if __name__ == "__main__":
    main()
