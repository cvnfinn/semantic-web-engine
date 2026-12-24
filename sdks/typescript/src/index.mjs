const WIRE_MAGIC = [0x53, 0x57, 0x45, 0x31]; // "SWE1"
const HEADER_LEN = 10;
const MAX_FRAME_BYTES = 16 * 1024 * 1024;
const VALID_FRAME_KINDS = new Set([1, 2, 3, 4]);
const DEFAULT_TIMEOUT_MS = 15_000;

/**
 * @param {string} name
 * @param {string} value
 * @returns {string}
 */
function encodeSegment(name, value) {
  if (typeof value !== "string" || value.length === 0) {
    throw new Error(`Invalid ${name}: expected non-empty string`);
  }
  if (
    value === "." ||
    value === ".." ||
    /[\/\\?#\x00-\x1f\x7f]/.test(value)
  ) {
    throw new Error(`Invalid ${name}: ${JSON.stringify(value)}`);
  }
  return encodeURIComponent(value);
}

/**
 * @param {string} name
 * @param {number} value
 * @returns {number}
 */
function validateU32(name, value) {
  if (!Number.isInteger(value) || value < 0 || value > 0xffffffff) {
    throw new Error(`Invalid ${name}: expected u32 integer, got ${String(value)}`);
  }
  return value;
}

/**
 * @param {Uint8Array | ArrayBuffer} bytes
 * @returns {{ kind: number, flags: number, payloadLen: number, payload: Uint8Array }}
 */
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
  if (!VALID_FRAME_KINDS.has(kind)) {
    throw new Error(`Unknown SWE1 frame kind: ${kind}`);
  }
  const flags = view.getUint8(5);
  const payloadLen = view.getUint32(6, false);
  if (payloadLen > MAX_FRAME_BYTES) {
    throw new Error(`SWE1 payload length ${payloadLen} exceeds maximum allowed ${MAX_FRAME_BYTES}`);
  }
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
  /**
   * @param {string} [baseUrl]
   * @param {string | { authToken?: string, auth_token?: string, timeoutMs?: number, signal?: AbortSignal }} [optionsOrToken]
   */
  constructor(baseUrl = "http://127.0.0.1:7331", optionsOrToken = undefined) {
    let parsed;
    try {
      parsed = new URL(baseUrl);
    } catch {
      throw new Error(`Invalid baseUrl: ${JSON.stringify(baseUrl)}`);
    }
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      throw new Error(`baseUrl must use http:// or https://, got ${JSON.stringify(baseUrl)}`);
    }
    this.baseUrl = baseUrl.replace(/\/+$/, "");
    /** @type {string | undefined} */
    this.authToken = undefined;
    /** @type {number} */
    this.timeoutMs = DEFAULT_TIMEOUT_MS;
    /** @type {AbortSignal | undefined} */
    this.signal = undefined;

    if (typeof optionsOrToken === "string") {
      this.authToken = optionsOrToken;
    } else if (optionsOrToken && typeof optionsOrToken === "object") {
      this.authToken = optionsOrToken.authToken ?? optionsOrToken.auth_token ?? undefined;
      if (optionsOrToken.timeoutMs !== undefined) {
        if (!Number.isFinite(optionsOrToken.timeoutMs) || optionsOrToken.timeoutMs <= 0) {
          throw new Error(`Invalid timeoutMs: ${String(optionsOrToken.timeoutMs)}`);
        }
        this.timeoutMs = optionsOrToken.timeoutMs;
      }
      this.signal = optionsOrToken.signal;
    }
  }

  /**
   * @param {Record<string, string>} [extra]
   * @param {boolean} [sendAuth]
   * @returns {Record<string, string> | undefined}
   */
  _headers(extra = undefined, sendAuth = true) {
    /** @type {Record<string, string>} */
    const headers = extra ? { ...extra } : {};
    if (sendAuth && this.authToken) {
      headers["Authorization"] = `Bearer ${this.authToken}`;
    }
    return Object.keys(headers).length > 0 ? headers : undefined;
  }

  /**
   * @param {AbortSignal} [overrideSignal]
   * @returns {AbortSignal}
   */
  _signal(overrideSignal = undefined) {
    const timeoutSig = AbortSignal.timeout(this.timeoutMs);
    const parent = overrideSignal ?? this.signal;
    if (!parent) return timeoutSig;
    if (typeof AbortSignal.any === "function") {
      return AbortSignal.any([parent, timeoutSig]);
    }
    return parent;
  }

  /**
   * @param {string} url
   * @param {RequestInit} [init]
   * @returns {Promise<Response>}
   */
  async _fetch(url, init = {}) {
    return fetch(url, {
      ...init,
      redirect: "error",
      signal: this._signal(init.signal ?? undefined),
    });
  }

  /**
   * @param {string} method
   * @param {string} path
   * @param {unknown} [body]
   * @param {boolean} [sendAuth]
   * @returns {Promise<any>}
   */
  async _json(method, path, body = undefined, sendAuth = true) {
    const res = await this._fetch(`${this.baseUrl}${path}`, {
      method,
      headers: this._headers(
        body !== undefined ? { "Content-Type": "application/json" } : undefined,
        sendAuth
      ),
      body: body !== undefined ? JSON.stringify(body) : undefined,
    });
    if (!res.ok) {
      throw new Error(`HTTP ${res.status}: ${await res.text()}`);
    }
    if (res.status === 204) {
      await res.body?.cancel?.();
      return null;
    }
    return res.json();
  }

  health() {
    return this._json("GET", "/health", undefined, false);
  }

  /** @param {Record<string, any>} [opts] */
  openTab(opts = {}) {
    return this._json("POST", "/tabs", opts);
  }

  listTabs() {
    return this._json("GET", "/tabs");
  }

  /** @param {string} tabId */
  async closeTab(tabId) {
    return this._json("DELETE", `/tabs/${encodeSegment("tabId", tabId)}`);
  }

  /** @param {string} tabId */
  async hibernateTab(tabId) {
    return this._json("POST", `/tabs/${encodeSegment("tabId", tabId)}/hibernate`, {});
  }

  /** @param {string} tabId */
  async snapshot(tabId) {
    return this._json("GET", `/tabs/${encodeSegment("tabId", tabId)}/snapshot`);
  }

  /** @param {string} tabId */
  async snapshotBinary(tabId) {
    const res = await this._fetch(
      `${this.baseUrl}/tabs/${encodeSegment("tabId", tabId)}/snapshot?format=binary`,
      { headers: this._headers() }
    );
    if (!res.ok) throw new Error(`HTTP ${res.status}: ${await res.text()}`);
    const arr = new Uint8Array(await res.arrayBuffer());
    return parseSwe1Frame(arr);
  }

  /**
   * @param {string} tabId
   * @param {string} url
   */
  async navigate(tabId, url) {
    return this._json("POST", `/tabs/${encodeSegment("tabId", tabId)}/navigate`, { url });
  }

  /**
   * @param {string} tabId
   * @param {any[]} batch
   * @param {string} [approvalToken]
   */
  async act(tabId, batch, approvalToken = undefined) {
    /** @type {Record<string, any>} */
    const body = { batch };
    if (approvalToken) body.approval_token = approvalToken;
    return this._json("POST", `/tabs/${encodeSegment("tabId", tabId)}/act`, body);
  }

  /** @param {Record<string, any>} request */
  async run(request) {
    return this._json("POST", "/run", request);
  }

  /**
   * @param {string} tabId
   * @param {number} handle
   * @param {number} [maxDim]
   */
  async peek(tabId, handle, maxDim = 192) {
    const tid = encodeSegment("tabId", tabId);
    const h = validateU32("handle", handle);
    const dim = validateU32("maxDim", maxDim);
    const res = await this._fetch(
      `${this.baseUrl}/tabs/${tid}/peek/${h}?max_dim=${dim}`,
      { headers: this._headers() }
    );
    if (!res.ok) throw new Error(`HTTP ${res.status}: ${await res.text()}`);
    return new Uint8Array(await res.arrayBuffer());
  }

  /**
   * @param {string} tabId
   * @param {string} hostOrUrl
   * @param {string} mode
   */
  async setSiteLoadingMode(tabId, hostOrUrl, mode) {
    const res = await this._fetch(
      `${this.baseUrl}/tabs/${encodeSegment("tabId", tabId)}/loading_mode`,
      {
        method: "POST",
        headers: this._headers({ "Content-Type": "application/json" }),
        body: JSON.stringify({ host_or_url: hostOrUrl, mode }),
      }
    );
    if (!res.ok) throw new Error(`HTTP ${res.status}: ${await res.text()}`);
    await res.body?.cancel?.();
  }

  /**
   * @param {string} tabId
   * @param {Record<string, any>} policy
   */
  async configurePolicy(tabId, policy) {
    const res = await this._fetch(
      `${this.baseUrl}/tabs/${encodeSegment("tabId", tabId)}/policy`,
      {
        method: "POST",
        headers: this._headers({ "Content-Type": "application/json" }),
        body: JSON.stringify(policy),
      }
    );
    if (!res.ok) throw new Error(`HTTP ${res.status}: ${await res.text()}`);
    await res.body?.cancel?.();
  }

  /**
   * @param {string} tabId
   * @param {string} token
   */
  async approvePolicy(tabId, token) {
    return this._json("POST", `/tabs/${encodeSegment("tabId", tabId)}/policy/approve`, { token });
  }

  /** @param {string} tabId */
  async startTakeover(tabId) {
    return this._json("POST", `/tabs/${encodeSegment("tabId", tabId)}/takeover`, {});
  }

  /** @param {string} token */
  async renderTakeoverHtml(token) {
    const res = await this._fetch(
      `${this.baseUrl}/takeover/${encodeSegment("token", token)}`,
      { headers: this._headers(undefined, false) }
    );
    if (!res.ok) throw new Error(`HTTP ${res.status}: ${await res.text()}`);
    return res.text();
  }

  /**
   * @param {string} token
   * @param {string} [formKey]
   */
  async handbackTakeover(token, formKey = undefined) {
    const tok = encodeSegment("token", token);
    let key = formKey;
    if (key === undefined) {
      const html = await this.renderTakeoverHtml(token);
      const match = html.match(/name="key"\s+value="([^"]+)"/);
      key = match ? match[1] : "";
    }
    const res = await this._fetch(`${this.baseUrl}/takeover/${tok}/handback`, {
      method: "POST",
      headers: this._headers({ "Content-Type": "application/x-www-form-urlencoded" }, false),
      body: new URLSearchParams({ key }).toString(),
    });
    if (!res.ok) throw new Error(`HTTP ${res.status}: ${await res.text()}`);
    return res.text();
  }
}
