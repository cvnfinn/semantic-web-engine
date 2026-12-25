"""Thin Python client for the Zero-Overhead Semantic Web Engine daemon.

Supports both Layer 2 compact text shorthand and Layer 1 `SWE1` framed
Canonical Binary IR without requiring external dependencies.
"""

from __future__ import annotations

import io
import json
import re
import struct
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from typing import Any, Dict, List, Optional

WIRE_MAGIC = b"SWE1"
HEADER_FMT = ">4sBBI"
HEADER_LEN = 10
MAX_FRAME_BYTES = 16 * 1024 * 1024
VALID_FRAME_KINDS = frozenset({1, 2, 3, 4})


@dataclass
class SweBinaryFrame:
    kind: int
    flags: int
    payload_len: int
    payload: bytes
    decoded: Optional[Any] = None


def parse_swe1_header(data: bytes) -> SweBinaryFrame:
    """Parse a length-prefixed `SWE1` Canonical Binary IR frame."""
    if len(data) < HEADER_LEN:
        raise ValueError(f"incomplete SWE1 header: got {len(data)} bytes")
    magic, kind, flags, payload_len = struct.unpack(HEADER_FMT, data[:HEADER_LEN])
    if magic != WIRE_MAGIC:
        raise ValueError(f"invalid SWE1 magic: {magic!r}")
    if kind not in VALID_FRAME_KINDS:
        raise ValueError(f"unknown SWE1 frame kind: {kind}")
    if payload_len > MAX_FRAME_BYTES:
        raise ValueError(
            f"SWE1 payload length {payload_len} exceeds maximum allowed {MAX_FRAME_BYTES}"
        )
    if len(data) < HEADER_LEN + payload_len:
        raise ValueError(
            f"truncated SWE1 payload: expected {payload_len}, got {len(data) - HEADER_LEN}"
        )
    payload = data[HEADER_LEN : HEADER_LEN + payload_len]
    decoded = None
    try:
        import msgpack  # type: ignore

        decoded = msgpack.unpackb(payload, raw=False)
    except ImportError:
        pass
    return SweBinaryFrame(
        kind=kind,
        flags=flags,
        payload_len=payload_len,
        payload=payload,
        decoded=decoded,
    )


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Refuses 3xx redirects so bearer tokens can never leak across origins."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):  # type: ignore[override]
        raise urllib.error.HTTPError(
            req.full_url,
            code,
            f"unexpected redirect ({code}) refused by SweClient",
            headers,
            None,
        )


def _validate_segment(name: str, value: str) -> str:
    if not isinstance(value, str) or not value:
        raise ValueError(f"invalid {name}: expected non-empty string")
    if value in (".", "..") or any(ch in value for ch in ("/", "\\", "?", "#")) or any(
        ord(ch) < 32 or ord(ch) == 127 for ch in value
    ):
        raise ValueError(f"invalid {name}: {value!r}")
    return urllib.parse.quote(value, safe="")


def _validate_u32(name: str, value: int) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value < 0 or value > 0xFFFF_FFFF:
        raise ValueError(f"invalid {name}: expected integer in 0..=4294967295, got {value!r}")
    return value


class SweClient:
    def __init__(
        self,
        base_url: str = "http://127.0.0.1:7331",
        timeout_s: float = 15.0,
        auth_token: Optional[str] = None,
    ) -> None:
        parsed = urllib.parse.urlsplit(base_url)
        if parsed.scheme not in ("http", "https") or not parsed.netloc:
            raise ValueError(f"base_url must be an http:// or https:// URL, got {base_url!r}")
        self.base_url = base_url.rstrip("/")
        self.timeout_s = timeout_s
        self.auth_token = auth_token
        # Build a restricted opener without FileHandler/FTPHandler and with redirects disabled.
        self._opener = urllib.request.OpenerDirector()
        for handler in (
            urllib.request.HTTPHandler(),
            urllib.request.HTTPSHandler(),
            urllib.request.HTTPErrorProcessor(),
            urllib.request.HTTPDefaultErrorHandler(),
            _NoRedirectHandler(),
        ):
            self._opener.add_handler(handler)

    def _req(
        self,
        method: str,
        path: str,
        body: Optional[Dict[str, Any]] = None,
        expect_bytes: bool = False,
        send_auth: bool = True,
        timeout_s: Optional[float] = None,
    ) -> Any:
        url = f"{self.base_url}{path}"
        data = json.dumps(body).encode("utf-8") if body is not None else None
        headers: Dict[str, str] = {}
        if body is not None:
            headers["Content-Type"] = "application/json"
        if send_auth and self.auth_token:
            headers["Authorization"] = f"Bearer {self.auth_token}"
        req = urllib.request.Request(url, data=data, headers=headers, method=method)
        effective_timeout = self.timeout_s if timeout_s is None else timeout_s
        try:
            with self._opener.open(req, timeout=effective_timeout) as resp:
                raw = resp.read()
        except urllib.error.HTTPError as e:
            # The daemon says in the body what was wrong with the request.
            try:
                why = e.read() if e.fp is not None else b""
            finally:
                e.close()
            message = f"{e.reason}: {why.decode('utf-8', 'replace')}"
            raise urllib.error.HTTPError(
                e.url, e.code, message, e.headers, io.BytesIO(why)
            ) from None
        if expect_bytes:
            return raw
        if not raw:
            return None
        return json.loads(raw.decode("utf-8"))

    def health(self, timeout_s: Optional[float] = None) -> Dict[str, Any]:
        return self._req("GET", "/health", send_auth=False, timeout_s=timeout_s)

    def open_tab(
        self,
        url: Optional[str] = None,
        html: Optional[str] = None,
        profile: Optional[str] = None,
        loading_mode: Optional[str] = None,
        alerts_subscribed: bool = False,
        timeout_s: Optional[float] = None,
    ) -> Dict[str, Any]:
        payload: Dict[str, Any] = {"alerts_subscribed": alerts_subscribed}
        if url is not None:
            payload["url"] = url
        if html is not None:
            payload["html"] = html
        if profile is not None:
            payload["profile"] = profile
        if loading_mode is not None:
            payload["loading_mode"] = loading_mode
        return self._req("POST", "/tabs", payload, timeout_s=timeout_s)

    def list_tabs(self, timeout_s: Optional[float] = None) -> List[Dict[str, Any]]:
        return self._req("GET", "/tabs", timeout_s=timeout_s)

    def close_tab(self, tab_id: str, timeout_s: Optional[float] = None) -> None:
        self._req(
            "DELETE",
            f"/tabs/{_validate_segment('tab_id', tab_id)}",
            timeout_s=timeout_s,
        )

    def hibernate_tab(self, tab_id: str, timeout_s: Optional[float] = None) -> Dict[str, Any]:
        return self._req(
            "POST",
            f"/tabs/{_validate_segment('tab_id', tab_id)}/hibernate",
            {},
            timeout_s=timeout_s,
        )

    def snapshot(self, tab_id: str, timeout_s: Optional[float] = None) -> Dict[str, Any]:
        return self._req(
            "GET",
            f"/tabs/{_validate_segment('tab_id', tab_id)}/snapshot",
            timeout_s=timeout_s,
        )

    def snapshot_text(self, tab_id: str, timeout_s: Optional[float] = None) -> str:
        raw = self._req(
            "GET",
            f"/tabs/{_validate_segment('tab_id', tab_id)}/snapshot?format=text",
            expect_bytes=True,
            timeout_s=timeout_s,
        )
        return raw.decode("utf-8")

    def snapshot_binary(self, tab_id: str, timeout_s: Optional[float] = None) -> SweBinaryFrame:
        raw = self._req(
            "GET",
            f"/tabs/{_validate_segment('tab_id', tab_id)}/snapshot?format=binary",
            expect_bytes=True,
            timeout_s=timeout_s,
        )
        return parse_swe1_header(raw)

    def ws_url(
        self,
        tab_id: str,
        *,
        binary: bool = False,
        subscribe: Optional[bool] = None,
    ) -> str:
        """Build the WebSocket URL for `tab_id` (authenticate via `Authorization: Bearer` header)."""
        tid = _validate_segment("tab_id", tab_id)
        parsed = urllib.parse.urlsplit(self.base_url)
        ws_scheme = "wss" if parsed.scheme == "https" else "ws"
        params: List[str] = []
        if binary:
            params.append("binary=true")
        if subscribe is not None:
            params.append(f"subscribe={'true' if subscribe else 'false'}")
        query = "&".join(params)
        base_path = parsed.path.rstrip("/")
        return urllib.parse.urlunsplit((ws_scheme, parsed.netloc, f"{base_path}/ws/{tid}", query, ""))

    def navigate(
        self, tab_id: str, url: str, timeout_s: Optional[float] = None
    ) -> Dict[str, Any]:
        return self._req(
            "POST",
            f"/tabs/{_validate_segment('tab_id', tab_id)}/navigate",
            {"url": url},
            timeout_s=timeout_s,
        )

    def act(
        self,
        tab_id: str,
        batch: List[Dict[str, Any]],
        approval_token: Optional[str] = None,
        timeout_s: Optional[float] = None,
    ) -> Dict[str, Any]:
        body: Dict[str, Any] = {"batch": batch}
        if approval_token is not None:
            body["approval_token"] = approval_token
        return self._req(
            "POST",
            f"/tabs/{_validate_segment('tab_id', tab_id)}/act",
            body,
            timeout_s=timeout_s,
        )

    def run(
        self,
        payload: Optional[Dict[str, Any]] = None,
        *,
        timeout_s: Optional[float] = None,
        **request: Any,
    ) -> Dict[str, Any]:
        """Save a task done in a tab, do it again, or continue it where it stopped.

        Accepts either a dict (`client.run({"save": ..., "from": 1})`) or keyword arguments
        (`client.run(save=..., from_=1)`). Top-level `None` values are stripped automatically.
        Pass `timeout_s=` to override the default client timeout for long-running tasks.
        """
        merged: Dict[str, Any] = {}
        if payload is not None:
            if not isinstance(payload, dict):
                raise TypeError("run() positional payload must be a dict")
            merged.update(payload)
        merged.update(request)
        if "from_" in merged and "from" not in merged:
            merged["from"] = merged.pop("from_")
        cleaned = {k: v for k, v in merged.items() if v is not None}
        return self._req("POST", "/run", cleaned, timeout_s=timeout_s)

    def peek(
        self,
        tab_id: str,
        handle: int,
        max_dim: int = 192,
        timeout_s: Optional[float] = None,
    ) -> bytes:
        tid = _validate_segment("tab_id", tab_id)
        h = _validate_u32("handle", handle)
        dim = _validate_u32("max_dim", max_dim)
        return self._req(
            "GET",
            f"/tabs/{tid}/peek/{h}?max_dim={dim}",
            expect_bytes=True,
            timeout_s=timeout_s,
        )

    def start_takeover(self, tab_id: str) -> Dict[str, Any]:
        return self._req("POST", f"/tabs/{_validate_segment('tab_id', tab_id)}/takeover", {})

    def render_takeover_html(self, token: str) -> str:
        raw = self._req(
            "GET",
            f"/takeover/{_validate_segment('token', token)}",
            expect_bytes=True,
            send_auth=False,
        )
        return raw.decode("utf-8")

    def handback_takeover(self, token: str, form_key: Optional[str] = None) -> str:
        tok = _validate_segment("token", token)
        if form_key is None:
            html = self.render_takeover_html(token)
            m = re.search(r'name="key"\s+value="([^"]+)"', html)
            form_key = m.group(1) if m else ""
        url = f"{self.base_url}/takeover/{tok}/handback"
        data = urllib.parse.urlencode({"key": form_key}).encode("utf-8")
        headers: Dict[str, str] = {"Content-Type": "application/x-www-form-urlencoded"}
        req = urllib.request.Request(url, data=data, headers=headers, method="POST")
        try:
            with self._opener.open(req, timeout=self.timeout_s) as resp:
                raw = resp.read()
        except urllib.error.HTTPError as e:
            try:
                why = e.read() if e.fp is not None else b""
            finally:
                e.close()
            message = f"{e.reason}: {why.decode('utf-8', 'replace')}"
            raise urllib.error.HTTPError(
                e.url, e.code, message, e.headers, io.BytesIO(why)
            ) from None
        return raw.decode("utf-8")

    def set_site_loading_mode(self, tab_id: str, host_or_url: str, mode: str) -> None:
        self._req(
            "POST",
            f"/tabs/{_validate_segment('tab_id', tab_id)}/loading_mode",
            {"host_or_url": host_or_url, "mode": mode},
        )

    def configure_policy(self, tab_id: str, policy: Dict[str, Any]) -> None:
        self._req("POST", f"/tabs/{_validate_segment('tab_id', tab_id)}/policy", policy)

    def approve_policy(self, tab_id: str, token: str) -> Dict[str, Any]:
        return self._req(
            "POST",
            f"/tabs/{_validate_segment('tab_id', tab_id)}/policy/approve",
            {"token": token},
        )
