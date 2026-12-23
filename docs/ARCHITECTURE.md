# Architecture Blueprint — Dual-Backend Engine (Phase 2A Chromium → Phase 2B Servo)

## 1. Core Pipeline

Every backend implements `backend_trait::EngineBackend` and feeds a `RawLayoutFrame` into the exact same Rust core pipeline:

```text
EngineBackend (backend-harness | backend-chromium | backend-servo)
  -> extractor (hygiene + exact 2D occlusion culling + wrapper collapse + spatial row grouping)
  -> diff-engine (jitter/oscillation suppression + settle coalescing + urgent alerts)
  -> shorthand (compact 0–100 viewport grid DSL + anti-spoofing escaping)
  -> action-policy (controls by `#id` or by name, pre-step visibility/occlusion/layout-shift checks + cross-origin & approval guardrails)
  -> daemon (1–100 tabs, profiles, hibernation, HTTP/WS/Unix IPC, MCP stdio, interactive /takeover/{token}/ws)
```

### Locked Design Decisions

1. **Dual-Backend Path**:
   - **Phase 2A (`backend-chromium`)**: Live web compatibility on 100% of real websites today using native Blink CDP (`DOMSnapshot.captureSnapshot` + `Accessibility.getFullAXTree` + `Fetch` + `Input` + `Page.captureScreenshot` + `Page.startScreencast`) with **zero JavaScript injected into web pages**.
   - **Phase 2B (`backend-servo`)**: Paint-free embedded Servo fast lane (Stylo + Layout 2020 + SpiderMonkey) for ultra-dense 100-tab workloads with automatic Chromium fallback for unsupported web APIs.
   - **Offline Harness (`backend-harness`)**: Real `html5ever` + CSS cascade + `taffy` layout for instant `fixture://` benchmarks and offline deterministic tests.
   - `RouterBackend` (`--backend auto|chromium|harness|servo`) transparently routes `fixture://` to `backend-harness` and `http(s)://` to `backend-chromium`.
2. **Browser Discovery, Profiles & Isolation**:
   - Priority order: `--cdp-url` / `SWE_CDP_URL` (attach without killing) → `--chrome-path` / `SWE_CHROME_PATH` → `swe setup` pinned Chrome-for-Testing → local system Chrome / Brave / Chromium / Edge.
   - Ephemeral tabs use isolated disposable CDP `BrowserContext`s (`Target.createBrowserContext`); named profiles launch a shared Chromium instance with `--user-data-dir=<data_dir>/profiles/<name>/chrome` so login sessions persist across tabs and restarts without touching personal browser profiles.
3. **Zero-JS Native Layout & Semantics Extraction**:
   - `DOMSnapshot.captureSnapshot` supplies computed styles, exact Blink `paintOrders`, `stackingContexts`, `blendedBackgroundColors`, `scrollRects`/`clientRects`, `isClickable`, live form values (`inputValue`, `textValue`, `inputChecked`, `optionSelected`), open Shadow DOM (`#document-fragment`), and nested/cross-origin iframes (`contentDocumentIndex`).
   - `Accessibility.getFullAXTree` supplies WAI-ARIA roles and live `focused`/`disabled`/`readonly`/`required`/`modal`/`expanded`/`checked`/`selected` states linked via `backendDOMNodeId`, merged carefully so camouflaged/hidden text children never bypass `extractor`'s hygiene filter.
   - Cross-origin iframes carry `frame_origin`, enforced by `action-policy`'s `allowed_domains` / `blocked_domains` rules.
4. **Smart Lean Loader & Surgical Peek**:
   - Under `LoadingMode::Lean`, targeted `Fetch.enable` patterns intercept only `Image`, `Media`, `Font`, and known tracker domains (leaving site HTML/CSS/JS/XHR unintercepted for zero network overhead).
   - `surgical_peek(#id, max_dim_px)` temporarily allowlists only that single image URL, reloads it natively via `DOM.setAttributeValue` (zero JS), captures a clipped `Page.captureScreenshot`, and downscales in Rust via `png`.
5. **Saved tasks (`run`, `crates/daemon/src/tab_manager/run.rs`)**:
   - Every finished op is kept per tab with the control it named and what the page said before it. `run` with `save` turns them into `.swe/flows/NAME.json`.
   - A stopped run stays in its tab (`LastRun`). What was sent is also in `<data-dir>/runs/RUN_ID.json`, written before the click, so that a new daemon does not send it again.
   - Tabs that a run opened close 15 minutes after it stopped.

6. **Interactive Live Human Takeover (`/takeover/{token}` + `/takeover/{token}/ws`)**:
   - Calling `start_takeover` switches just that tab to `LoadingMode::Full`, starts `Page.startScreencast`, primes an immediate JPEG frame, and exposes a lock-free `TakeoverBridge`.
   - `/takeover/{token}` renders an interactive `<canvas>` + live semantic view over `/takeover/{token}/ws`, forwarding human pointer, wheel, keyboard, and navigation input straight into that single Chromium tab via CDP `Input.*`.
   - Handback calls `Page.stopScreencast` and immediately restores the tab's prior loading mode (`Lean` or per-site override).

## 2. Adding the Phase 2B Paint-Free Servo Fast Lane

Every downstream crate depends strictly on `backend_trait::EngineBackend`:

1. Link Servo's `libservo` / `layout_2020` / `net` / `script` crates in `crates/backend-servo` under feature `servo-native`.
2. Populate `RawLayoutFrame` directly by traversing Servo's `FragmentTree` + `StackingContextTree` right before WebRender display-list submission.
3. Wire `backend_trait::LeanLoaderPolicy::decide(...)` into Servo's `FetchContext` to block trackers/video and defer unviewed images until `surgical_peek`.
4. Plug `ServoBackend` into `RouterBackend` as the fast lane with automatic `ChromiumBackend` fallback — zero changes needed in `extractor`, `diff-engine`, `shorthand`, `action-policy`, `daemon`, MCP, SDKs, or `evals/`.
