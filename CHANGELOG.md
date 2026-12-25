# Changelog

All notable changes to **Semantic Web Engine** will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `run` (MCP, `POST /run`, both SDKs) saves a task done in a tab as a JSON file, does it again for other values without a model, and continues it from the step where it stopped. A click that sends something is recorded on disk first and never sent again by the agent. Before it, the values filled in and the ones the page has to show are read again. Secrets come from the environment and are masked in what the page says.
- `page_act` has `fill_form`: all fields by label, or none unless each fits exactly one control. It submits nothing. A field that belongs to another site, such as a card number, is left to a person.
- A step can carry `dialog`, the question that the page will ask, to have it answered with yes.
- `--policy <file>` for `swe daemon` and `swe mcp`, and buttons on the takeover page to approve or deny a step.
- `--flows-dir` for `swe daemon` and `swe mcp`.
- The release workflow publishes the npm launcher. It needs the secret `NPM_TOKEN`.
- `page_act` ops can name a control instead of giving its `#id`: `{"op": "click", "target": {"role": "button", "label": "Credit", "row": {"Invoice": "INV-10"}, "under": "Open invoices"}}`. Works over HTTP, MCP and both SDKs.
  - The whole page is searched, including what is scrolled out of view. Rows that a long list has not drawn yet are not, so scroll or filter it first. Unless exactly one control fits, the batch stops and returns the possible targets.
  - Right before the click or the first key, the click position or the keyboard focus is checked and the matched text is read again. A click checks once more while the mouse is down, and if something changed, lets go outside the page. If anything changed before that, the control is found again, for up to 0.6 s.
  - If the page takes the control out while the mouse is down, Chrome sends no click. The step then stops and says that the control may not have been clicked.
  - A step after another one waits up to 0.6 s for its control to appear.
  - Two new halt reasons: `target_not_unique`, with the possible targets in `candidates`, and `target_kept_changing`.
  - An approval for such an op names the control's whole row and its heading, and is refused if they have changed. A step that is refused before it acts does not use the approval up.
- The MCP schema of `page_act` lists every op and field. Its replies say what needs approval, which step of a batch is invalid, and the whole reason when a step stops.

### Changed
- `swe mcp` offers 6 tools. `--tools all` brings back the others.
- A message or question of the page (`alert`, `confirm`, `prompt`) stops the batch with the halt reason `dialog` and its text. A question used to be answered with no while the click was reported as done.
- Approvals for payments, deletions and logins also cover `click_at` and Enter or Space, by the button that they press.
- Asking again for the same step gives the same approval token, so a person sees one question.
- A policy with an unknown field is refused. A typing error used to turn the gate off without a word.
- Options of lists that the page draws itself are `menu_item`s that can be clicked, and the button of such a list shows what is chosen.
- `fill`, `select` and `check` read the control afterwards and report an error if it does not hold what was asked. They used to report success. `fill` compares numbers as numbers: `1,234` is 1234, but `1250` is not 12.50. Phone numbers and codes may be divided in another way.
- `select` needs the whole text or value of an option, or a long text as the page map cuts it off, with its `…`. `US` used to select Australia.
- `fill` is refused on checkboxes, radio buttons, ranges, files, dates, colours, buttons and native selects, which it only clicked. `check` is refused on controls without a checked state.
- `fill` and `check` by `#id` stop with `not found in active document` if the page takes the control out as the field before it loses the focus, `fill` also as its own field gets it. They used to act on whatever was in its place, which could be another row. Name the control with `target` to have it found again.
- `key_press` refuses unknown names like `Control+Enter`, which arrived as an empty key.
- `page_act` refuses `role`, `label`, `row` or `under` next to `id`, and `action` together with `batch`, instead of ignoring one of them.
- A `#id` is not given out again after a page load, so an old one never stands for something else. On pages loaded from a server, `#id`s from before `tab_hibernate` stop working.
- Links, buttons and fields inside a heading, link or button (`<h3><a>`) now get their own `#id`.
- Python SDK: the text of a raised `HTTPError` includes the daemon's error message.

### Security
- **Supply-chain & launcher hardening**: `@semantic-web-engine/mcp` (`swe-mcp.mjs`) now fails closed on missing/mismatched `SHA256SUMS.txt`, enforces HTTPS for remote downloads (including `[::1]` loopback handling and no retries on non-429 4xx), validates archive entries and strict semver versions before atomic extraction, verifies `$PATH` binary version parity (unless `SWE_USE_PATH=1`), and forwards signals cleanly; `swe setup` validates Chrome-for-Testing versions/URLs (including every redirect hop and 16 MiB manifest cap), runs a three-pass symlink-chain containment verifier, never skips verification when `--sha256` is explicitly set, and enforces non-symlink/ownership/permission checks on managed browser manifests.
- **Password & secret redaction**: Non-empty `<input type="password">` values are redacted to a fixed `[redacted]` marker across snapshots, diffs, and shorthand (no plaintext or length leak); `run` secret env vars use unambiguous double-underscore `SWE_SECRET_<SITE>__<NAME>`, require `https://` for non-loopback secrets, reject inline HTML origin spoofing (`load_html`) on both Chromium and Harness backends, re-verify live document origin inside the poll loop, redact fill-verification errors, and mask short/percent-encoded/formatted secrets across snapshots, `BatchHalt`, and `run` stop replies.
- **Daemon, WebSocket, Unix IPC & Takeover hardening**: Random unguessable tab IDs (`t_<12hex>`); strict `Host` (rejecting missing/duplicate/rebound hosts) and `Origin` (mandatory same-origin on `/takeover/{token}/ws`, removing `?token=` WS query auth) validation; non-loopback binds refuse startup without `--auth-token`/`SWE_AUTH_TOKEN` (unless `--allow-unauthenticated`); `--policy` locks `POST /tabs/{id}/policy` and `/policy/approve` behind a separate `--admin-token`/`SWE_ADMIN_TOKEN` (`403` without it); `/takeover/{token}` binds `/run` confirmations to `(run_id, step)`, enforces hidden CSRF keys on `/handback`, `HttpOnly; SameSite=Strict` cookies, strict `connect-src 'self'` CSP/`Referrer-Policy`/`Cache-Control`/`nosniff`/`X-Frame-Options: DENY` headers, and policy URL checks on takeover `Navigate` and `GoBack`; Unix sockets enforce `0600` perms, `0700` parent dirs, `is_socket()` checks, auth tokens, and a 2 MiB line cap; `--data-dir` defaults to OS user-private directories (`0700`/`0600`) with `<data_dir>/flows` default for saved tasks.
- **SSRF, Policy, Wire & Layout Hygiene hardening**: Always block cloud metadata SSRF endpoints (`169.254.169.254`, `169.254.170.2`, `[fd00:ec2::254]`, `metadata.google.internal`, `metadata.goog`) with opt-in `block_private_networks: true` (including IPv4-compatible IPv6 and NAT64) enforced across main-frame CDP `Fetch` redirects, snapshots, peeks, link clicks, and batches; 5-minute approval TTL + invalidation on mutating ops/navigations + `fill_form` dry-run mutation tracking + `click_at` raw rendered box inspection + `key_press` password gate + `MenuItem` payment/auth risk + `form="id"` submit detection; `SWE1` wire decoder validates `flags == 0`, exact payload consumption, `ir_id`, and tree acyclicity; frame- and shadow-scoped `<label>`/`aria-labelledby`, `visibility: visible` inside hidden parents, `position: fixed`/top-layer clip escapes, `clip-path`/`clip`/`filter`/`-webkit-text-fill-color`/CSS Color 4/Variation Selector hygiene, and bounded `.sr-only` icon/form-label rescue.
- **Concurrency, Lifecycle, CLI & SDK polish**: Transactional `ProfileStore::update`, per-flow file locks, `in_flight` run locking, fail-closed `none_sent` ledger verification, RAII guards for mouse-down / `<select>` size / dialog expectation / screencast viewers / WS subscribers / run policy restore, bounded blocking pool & MCP concurrent stdio dispatch, clean `SIGINT`/`SIGTERM` shutdown across daemon and MCP, hibernated tab cap & uncommitted run cleanup, installable Python `pyproject.toml` + `snapshot_text`/`ws_url`/per-call `timeout_s`, and TypeScript `SweHttpError` + `snapshotText`/`wsUrl`/per-call `{ timeoutMs, signal }` + `README.md`.

### Removed
- The MCP tools `policy_approve` and `policy_configure`, with which an agent could approve its own steps. HTTP and the SDKs keep them.
- The npm launcher no longer asks for a Windows build, which never existed.

### Fixed
- Text on a background in `oklch()`, `oklab()`, `lch()` or `lab()` could be missing from the page map.
- If a page loaded another one while a request was open, clicks on that tab took 3 to 10 s from then on.
- A click on a link that wraps over two lines goes to the longer part, not between the two.
- Clicks and fills inside frames from another site were off by the frame's border and padding, and when the frame was scaled or turned.
- In frames from another site without a background of their own, dark text was missing from the page map, and light text on a light page was shown although nobody can see it. The colour behind the frame now decides. Behind a gradient or picture, all text is shown.
- On pages scrolled sideways, controls left of the view were taken for hidden ones.
- A click reaches a control that moves because the field before it loses the focus.
- `fill` replaces the old text in fields that block every key but digits.
- `select` fires one `change`, for the option that was asked for.
- After a page had opened another tab, every click took 5 s.
- F1 to F12 and Insert had the key codes of letters, and `.` that of Delete.
- Icon buttons with text only for screen readers had no name.
- On macOS, every browser start left a copy of Chrome's app in the temp folder, and starting several at once failed now and then.
- Headless Chrome no longer keeps running after `swe daemon` or `swe mcp` is stopped by a signal, killed, or crashes.
- `run` atomic file writes now use a unique temp filename in the target directory instead of a shared `.new` sibling, preventing concurrent-save races.
- `fill_form` now accepts `<select>` options by `<option value="...">` (as well as visible text and `…`-truncated labels), matching `select`.
- `fill_form` `target_not_unique` candidate lists are now deduplicated and omit unrelated 0-match role fallbacks when multiple controls match.
- Chromium AX roles `ListBoxOption` / `option` and DOM `aria-selected` are now preserved during snapshot extraction.

## [0.1.0] - 2026-12-20

### Added
- **Modular Rust Core (Phase 1)**:
  - `semantic-ir`: Layer 1 Canonical Binary IR (`SWE1` framed MessagePack), exact pixel rects, `0–100` grid quantization, and WCAG contrast utilities.
  - `extractor`: Exact 2D stacking-order occlusion culling, wrapper collapsing, spatial row/card grouping, offscreen summarization, and CSS prompt-injection hygiene (`display:none`, `visibility:hidden`, `opacity:0`, `<4px` fonts, low-contrast camouflage, `-9999px` offscreen, `1×1 overflow:hidden`, zero-width/BiDi/Unicode-Tag smuggling).
  - `shorthand`: Pluggable Layer 2 compact viewport-grid DSL with strict anti-spoofing escaping and inline `row`/`card` formatting.
  - `diff-engine`: Animation/micro-jitter suppression, burst settle coalescing, minimal `+ / ~ / -` diffs, and urgent event alerts.
  - `action-policy`: Node-ID semantic actions, `<canvas>` coordinate fallback, transactional multi-step batching with pre-step visibility/occlusion/layout-shift verification, URL/domain guardrails, and bound single-use approval tokens.
  - `backend-harness`: Offline paint-free HTML5 (`html5ever`) + CSS + `taffy` backend and built-in benchmark fixtures (`swe bench`).
  - `backend-servo`: Phase 2B paint-free Servo backend contract behind `EngineBackend` (`--features servo-native`).
- **Live Zero-JS Chromium CDP Backend (Phase 2A)**:
  - `backend-chromium`: Auto-detection of local Chrome/Brave/Chromium/Edge with isolated incognito ephemeral tabs and persistent named profiles, `--cdp-url` attach (`ws://`/`wss://`), and `swe setup` pinned Chrome-for-Testing installer.
  - Zero-JS native extraction merging `DOMSnapshot.captureSnapshot` + `Accessibility.getFullAXTree` across open Shadow DOM and cross-site OOPIFs.
  - CDP `Fetch` Smart Lean Loader (tracker/media/image skipping with per-site `Full` fallback) and scrolled document-space PNG `surgical_peek(#id)`.
  - Interactive Live Human Takeover (`/takeover/{token}` + `/takeover/{token}/ws`) streaming live Chromium visuals and forwarding clicks, typing, scrolling, and clipboard paste.
- **Multi-Tab Daemon, MCP Server, SDKs, Evals & Packaging**:
  - Per-tab concurrent 1–100 tab daemon with background idle throttling, tab hibernation/rehydration, optional bearer-token authentication (`--auth-token` / `SWE_AUTH_TOKEN`), HTTP + WebSocket (live text/binary push alerts) + Unix IPC, and stdio MCP JSON-RPC 2.0 server (`swe mcp`).
  - Zero-dependency Python and TypeScript/Node SDKs.
  - 14-task head-to-head evaluation suite vs. Playwright (`evals/run_eval.py`, deterministic + Gemini/Claude/OpenAI LLM modes).
  - Production `Dockerfile`, `docker-compose.yml`, zero-compile `packages/mcp-launcher`, and GitHub Actions CI + cross-platform Release workflows.
