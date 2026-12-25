const WIRE_MAGIC = [0x53, 0x57, 0x45, 0x31]; // "SWE1"
const HEADER_LEN = 10;
const MAX_FRAME_BYTES = 16 * 1024 * 1024;
const VALID_FRAME_KINDS = new Set([1, 2, 3, 4]);
const DEFAULT_TIMEOUT_MS = 15_000;

export class SweHttpError extends Error {
  /**
   * @param {number} status
   * @param {string} statusText
   * @param {string} body
   */
  constructor(status, statusText, body) {
    super(`HTTP ${status}: ${body}`);
    this.name = "SweHttpError";
    this.status = status;
    this.statusText = statusText;
    this.body = body;
  }
}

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
   * @param {number} [overrideTimeoutMs]
   * @returns {{ signal: AbortSignal, cleanup: () => void }}
   */
  _signal(overrideSignal = undefined, overrideTimeoutMs = undefined) {
    const ms = overrideTimeoutMs ?? this.timeoutMs;
    if (!Number.isFinite(ms) || ms <= 0) {
      throw new Error(`Invalid timeoutMs: ${String(ms)}`);
    }
    const parent = overrideSignal ?? this.signal;
    if (!parent) {
      return { signal: AbortSignal.timeout(ms), cleanup: () => {} };
    }
    if (typeof AbortSignal.any === "function") {
      return {
        signal: AbortSignal.any([parent, AbortSignal.timeout(ms)]),
        cleanup: () => {},
      };
    }
    // Node 18 fallback combining parent AbortSignal + timeout cleanly without leaks.
    const ctrl = new AbortController();
    if (parent.aborted) {
      ctrl.abort(parent.reason);
      return { signal: ctrl.signal, cleanup: () => {} };
    }
    const onAbort = () => ctrl.abort(parent.reason);
    parent.addEventListener("abort", onAbort, { once: true });
    /** @type {any} */
    const timer = setTimeout(() => {
      ctrl.abort(new Error(`Request timed out after ${ms}ms`));
    }, ms);
    if (typeof timer?.unref === "function") timer.unref();
    return {
      signal: ctrl.signal,
      cleanup: () => {
        clearTimeout(timer);
        parent.removeEventListener("abort", onAbort);
      },
    };
  }

  /**
   * @param {string} url
   * @param {RequestInit & { timeoutMs?: number }} [init]
   * @returns {Promise<Response>}
   */
  async _fetch(url, init = {}) {
    const { timeoutMs, signal: overrideSignal, ...rest } = init;
    const { signal, cleanup } = this._signal(overrideSignal ?? undefined, timeoutMs);
    try {
      return await fetch(url, {
        ...rest,
        redirect: "error",
        signal,
      });
    } finally {
      cleanup();
    }
  }

  /**
   * @param {Response} res
   * @returns {Promise<never>}
   */
  async _throwHttpError(res) {
    const body = await res.text();
    throw new SweHttpError(res.status, res.statusText || "", body);
  }

  /**
   * @param {string} method
   * @param {string} path
   * @param {unknown} [body]
   * @param {boolean} [sendAuth]
   * @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts]
   * @returns {Promise<any>}
   */
  async _json(method, path, body = undefined, sendAuth = true, reqOpts = undefined) {
    const res = await this._fetch(`${this.baseUrl}${path}`, {
      method,
      headers: this._headers(
        body !== undefined ? { "Content-Type": "application/json" } : undefined,
        sendAuth
      ),
      body: body !== undefined ? JSON.stringify(body) : undefined,
      timeoutMs: reqOpts?.timeoutMs,
      signal: reqOpts?.signal,
    });
    if (!res.ok) {
      await this._throwHttpError(res);
    }
    if (res.status === 204) {
      await res.body?.cancel?.();
      return null;
    }
    return res.json();
  }

  /** @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts] */
  health(reqOpts = undefined) {
    return this._json("GET", "/health", undefined, false, reqOpts);
  }

  /**
   * @param {Record<string, any>} [opts]
   * @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts]
   */
  openTab(opts = {}, reqOpts = undefined) {
    return this._json("POST", "/tabs", opts, true, reqOpts);
  }

  /** @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts] */
  listTabs(reqOpts = undefined) {
    return this._json("GET", "/tabs", undefined, true, reqOpts);
  }

  /**
   * @param {string} tabId
   * @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts]
   */
  async closeTab(tabId, reqOpts = undefined) {
    return this._json("DELETE", `/tabs/${encodeSegment("tabId", tabId)}`, undefined, true, reqOpts);
  }

  /**
   * @param {string} tabId
   * @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts]
   */
  async hibernateTab(tabId, reqOpts = undefined) {
    return this._json("POST", `/tabs/${encodeSegment("tabId", tabId)}/hibernate`, {}, true, reqOpts);
  }

  /**
   * @param {string} tabId
   * @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts]
   */
  async snapshot(tabId, reqOpts = undefined) {
    return this._json("GET", `/tabs/${encodeSegment("tabId", tabId)}/snapshot`, undefined, true, reqOpts);
  }

  /**
   * @param {string} tabId
   * @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts]
   */
  async snapshotText(tabId, reqOpts = undefined) {
    const res = await this._fetch(
      `${this.baseUrl}/tabs/${encodeSegment("tabId", tabId)}/snapshot?format=text`,
      { headers: this._headers(), timeoutMs: reqOpts?.timeoutMs, signal: reqOpts?.signal }
    );
    if (!res.ok) await this._throwHttpError(res);
    return res.text();
  }

  /**
   * @param {string} tabId
   * @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts]
   */
  async snapshotBinary(tabId, reqOpts = undefined) {
    const res = await this._fetch(
      `${this.baseUrl}/tabs/${encodeSegment("tabId", tabId)}/snapshot?format=binary`,
      { headers: this._headers(), timeoutMs: reqOpts?.timeoutMs, signal: reqOpts?.signal }
    );
    if (!res.ok) await this._throwHttpError(res);
    const arr = new Uint8Array(await res.arrayBuffer());
    return parseSwe1Frame(arr);
  }

  /**
   * Build the WebSocket URL for `tabId` (pass bearer auth via `Authorization: Bearer` header).
   * @param {string} tabId
   * @param {{ binary?: boolean, subscribe?: boolean }} [opts]
   * @returns {string}
   */
  wsUrl(tabId, opts = {}) {
    const parsed = new URL(this.baseUrl);
    parsed.protocol = parsed.protocol === "https:" ? "wss:" : "ws:";
    const basePath = parsed.pathname.replace(/\/+$/, "");
    parsed.pathname = `${basePath}/ws/${encodeSegment("tabId", tabId)}`;
    parsed.search = "";
    if (opts.binary) parsed.searchParams.set("binary", "true");
    if (opts.subscribe !== undefined) {
      parsed.searchParams.set("subscribe", opts.subscribe ? "true" : "false");
    }
    return parsed.toString();
  }

  /**
   * @param {string} tabId
   * @param {string} url
   * @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts]
   */
  async navigate(tabId, url, reqOpts = undefined) {
    return this._json("POST", `/tabs/${encodeSegment("tabId", tabId)}/navigate`, { url }, true, reqOpts);
  }

  /**
   * @param {string} tabId
   * @param {any[]} batch
   * @param {string} [approvalToken]
   * @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts]
   */
  async act(tabId, batch, approvalToken = undefined, reqOpts = undefined) {
    /** @type {Record<string, any>} */
    const body = { batch };
    if (approvalToken) body.approval_token = approvalToken;
    return this._json("POST", `/tabs/${encodeSegment("tabId", tabId)}/act`, body, true, reqOpts);
  }

  /**
   * @param {Record<string, any>} request
   * @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts]
   */
  async run(request, reqOpts = undefined) {
    /** @type {Record<string, any>} */
    const cleaned = {};
    for (const [k, v] of Object.entries(request || {})) {
      if (v !== undefined && v !== null) {
        cleaned[k] = v;
      }
    }
    return this._json("POST", "/run", cleaned, true, reqOpts);
  }

  /**
   * @param {string} tabId
   * @param {number} handle
   * @param {number} [maxDim]
   * @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts]
   */
  async peek(tabId, handle, maxDim = 192, reqOpts = undefined) {
    const tid = encodeSegment("tabId", tabId);
    const h = validateU32("handle", handle);
    const dim = validateU32("maxDim", maxDim);
    const res = await this._fetch(
      `${this.baseUrl}/tabs/${tid}/peek/${h}?max_dim=${dim}`,
      { headers: this._headers(), timeoutMs: reqOpts?.timeoutMs, signal: reqOpts?.signal }
    );
    if (!res.ok) await this._throwHttpError(res);
    return new Uint8Array(await res.arrayBuffer());
  }

  /**
   * @param {string} tabId
   * @param {string} hostOrUrl
   * @param {string} mode
   * @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts]
   */
  async setSiteLoadingMode(tabId, hostOrUrl, mode, reqOpts = undefined) {
    const res = await this._fetch(
      `${this.baseUrl}/tabs/${encodeSegment("tabId", tabId)}/loading_mode`,
      {
        method: "POST",
        headers: this._headers({ "Content-Type": "application/json" }),
        body: JSON.stringify({ host_or_url: hostOrUrl, mode }),
        timeoutMs: reqOpts?.timeoutMs,
        signal: reqOpts?.signal,
      }
    );
    if (!res.ok) await this._throwHttpError(res);
    await res.body?.cancel?.();
  }

  /**
   * @param {string} tabId
   * @param {Record<string, any>} policy
   * @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts]
   */
  async configurePolicy(tabId, policy, reqOpts = undefined) {
    const res = await this._fetch(
      `${this.baseUrl}/tabs/${encodeSegment("tabId", tabId)}/policy`,
      {
        method: "POST",
        headers: this._headers({ "Content-Type": "application/json" }),
        body: JSON.stringify(policy),
        timeoutMs: reqOpts?.timeoutMs,
        signal: reqOpts?.signal,
      }
    );
    if (!res.ok) await this._throwHttpError(res);
    await res.body?.cancel?.();
  }

  /**
   * @param {string} tabId
   * @param {string} token
   * @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts]
   */
  async approvePolicy(tabId, token, reqOpts = undefined) {
    return this._json(
      "POST",
      `/tabs/${encodeSegment("tabId", tabId)}/policy/approve`,
      { token },
      true,
      reqOpts
    );
  }

  /**
   * @param {string} tabId
   * @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts]
   */
  async startTakeover(tabId, reqOpts = undefined) {
    return this._json("POST", `/tabs/${encodeSegment("tabId", tabId)}/takeover`, {}, true, reqOpts);
  }

  /**
   * @param {string} token
   * @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts]
   */
  async renderTakeoverHtml(token, reqOpts = undefined) {
    const res = await this._fetch(
      `${this.baseUrl}/takeover/${encodeSegment("token", token)}`,
      { headers: this._headers(undefined, false), timeoutMs: reqOpts?.timeoutMs, signal: reqOpts?.signal }
    );
    if (!res.ok) await this._throwHttpError(res);
    return res.text();
  }

  /**
   * @param {string} token
   * @param {string} [formKey]
   * @param {{ timeoutMs?: number, signal?: AbortSignal }} [reqOpts]
   */
  async handbackTakeover(token, formKey = undefined, reqOpts = undefined) {
    const tok = encodeSegment("token", token);
    let key = formKey;
    if (key === undefined) {
      const html = await this.renderTakeoverHtml(token, reqOpts);
      const match = html.match(/name="key"\s+value="([^"]+)"/);
      key = match ? match[1] : "";
    }
    const res = await this._fetch(`${this.baseUrl}/takeover/${tok}/handback`, {
      method: "POST",
      headers: this._headers({ "Content-Type": "application/x-www-form-urlencoded" }, false),
      body: new URLSearchParams({ key }).toString(),
      timeoutMs: reqOpts?.timeoutMs,
      signal: reqOpts?.signal,
    });
    if (!res.ok) await this._throwHttpError(res);
    return res.text();
  }
}
