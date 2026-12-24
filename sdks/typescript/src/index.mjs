const WIRE_MAGIC = [0x53, 0x57, 0x45, 0x31]; // "SWE1"
const HEADER_LEN = 10;

export function parseSwe1Frame(bytes) {
  const buf = bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes);
  if (buf.byteLength < HEADER_LEN) {
    throw new Error(`Incomplete SWE1 frame: ${buf.byteLength} bytes`);
  }
  for (let i = 0; i < 4; i++) {
    if (buf[i] !== WIRE_MAGIC[i]) {
      throw new Error("Invalid SWE1 magic header");
    }
  }
  const view = new DataView(buf.buffer, buf.byteOffset, buf.byteLength);
  const kind = view.getUint8(4);
  const flags = view.getUint8(5);
  const payloadLen = view.getUint32(6, false);
  if (buf.byteLength < HEADER_LEN + payloadLen) {
    throw new Error(`Truncated SWE1 payload: expected ${payloadLen}`);
  }
  return {
    kind,
    flags,
    payloadLen,
    payload: buf.subarray(HEADER_LEN, HEADER_LEN + payloadLen),
  };
}

export class SweClient {
  constructor(baseUrl = "http://127.0.0.1:7331", optionsOrToken = undefined) {
    this.baseUrl = baseUrl.replace(/\/+$/, "");
    if (typeof optionsOrToken === "string") {
      this.authToken = optionsOrToken;
    } else if (optionsOrToken && typeof optionsOrToken === "object") {
      this.authToken = optionsOrToken.authToken ?? optionsOrToken.auth_token ?? undefined;
    } else {
      this.authToken = undefined;
    }
  }

  _headers(extra = undefined) {
    const headers = extra ? { ...extra } : {};
    if (this.authToken) {
      headers["Authorization"] = `Bearer ${this.authToken}`;
    }
    return Object.keys(headers).length > 0 ? headers : undefined;
  }

  async _json(method, path, body) {
    const res = await fetch(`${this.baseUrl}${path}`, {
      method,
      headers: this._headers(
        body !== undefined ? { "Content-Type": "application/json" } : undefined
      ),
      body: body !== undefined ? JSON.stringify(body) : undefined,
    });
    if (!res.ok) {
      throw new Error(`HTTP ${res.status}: ${await res.text()}`);
    }
    if (res.status === 204) return null;
    return res.json();
  }

  health() {
    return this._json("GET", "/health");
  }

  openTab(opts = {}) {
    return this._json("POST", "/tabs", opts);
  }

  listTabs() {
    return this._json("GET", "/tabs");
  }

  closeTab(tabId) {
    return this._json("DELETE", `/tabs/${encodeURIComponent(tabId)}`);
  }

  hibernateTab(tabId) {
    return this._json("POST", `/tabs/${encodeURIComponent(tabId)}/hibernate`, {});
  }

  snapshot(tabId) {
    return this._json("GET", `/tabs/${encodeURIComponent(tabId)}/snapshot`);
  }

  async snapshotBinary(tabId) {
    const res = await fetch(
      `${this.baseUrl}/tabs/${encodeURIComponent(tabId)}/snapshot?format=binary`,
      { headers: this._headers() }
    );
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    const arr = new Uint8Array(await res.arrayBuffer());
    return parseSwe1Frame(arr);
  }

  navigate(tabId, url) {
    return this._json("POST", `/tabs/${encodeURIComponent(tabId)}/navigate`, { url });
  }

  act(tabId, batch, approvalToken) {
    const body = { batch };
    if (approvalToken) body.approval_token = approvalToken;
    return this._json("POST", `/tabs/${encodeURIComponent(tabId)}/act`, body);
  }

  run(request) {
    return this._json("POST", "/run", request);
  }

  async peek(tabId, handle, maxDim = 192) {
    const res = await fetch(
      `${this.baseUrl}/tabs/${encodeURIComponent(tabId)}/peek/${handle}?max_dim=${maxDim}`,
      { headers: this._headers() }
    );
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    return new Uint8Array(await res.arrayBuffer());
  }

  async setSiteLoadingMode(tabId, hostOrUrl, mode) {
    const res = await fetch(
      `${this.baseUrl}/tabs/${encodeURIComponent(tabId)}/loading_mode`,
      {
        method: "POST",
        headers: this._headers({ "Content-Type": "application/json" }),
        body: JSON.stringify({ host_or_url: hostOrUrl, mode }),
      }
    );
    if (!res.ok) throw new Error(`HTTP ${res.status}: ${await res.text()}`);
  }

  async configurePolicy(tabId, policy) {
    const res = await fetch(
      `${this.baseUrl}/tabs/${encodeURIComponent(tabId)}/policy`,
      {
        method: "POST",
        headers: this._headers({ "Content-Type": "application/json" }),
        body: JSON.stringify(policy),
      }
    );
    if (!res.ok) throw new Error(`HTTP ${res.status}: ${await res.text()}`);
  }

  approvePolicy(tabId, token) {
    return this._json("POST", `/tabs/${encodeURIComponent(tabId)}/policy/approve`, { token });
  }

  startTakeover(tabId) {
    return this._json("POST", `/tabs/${encodeURIComponent(tabId)}/takeover`, {});
  }

  async renderTakeoverHtml(token) {
    const res = await fetch(`${this.baseUrl}/takeover/${encodeURIComponent(token)}`, {
      headers: this._headers(),
    });
    if (!res.ok) throw new Error(`HTTP ${res.status}: ${await res.text()}`);
    return res.text();
  }

  async handbackTakeover(token, formKey = undefined) {
    let key = formKey;
    if (key === undefined) {
      const html = await this.renderTakeoverHtml(token);
      const match = html.match(/name="key"\s+value="([^"]+)"/);
      key = match ? match[1] : "";
    }
    const res = await fetch(`${this.baseUrl}/takeover/${encodeURIComponent(token)}/handback`, {
      method: "POST",
      headers: this._headers({ "Content-Type": "application/x-www-form-urlencoded" }),
      body: new URLSearchParams({ key }).toString(),
    });
    if (!res.ok) throw new Error(`HTTP ${res.status}: ${await res.text()}`);
    return res.text();
  }
}
