<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banner-dark.svg" />
  <source media="(prefers-color-scheme: light)" srcset="docs/assets/banner-light.svg" />
  <img alt="Semantic Web Engine — Zero-overhead semantic graph browser for AI agents" src="docs/assets/banner-dark.svg" width="100%" />
</picture>

<br />

[![CI](https://github.com/cvnfinn/semantic-web-engine/actions/workflows/ci.yml/badge.svg)](https://github.com/cvnfinn/semantic-web-engine/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-10b981.svg)](LICENSE-MIT)
[![Rust 2021](https://img.shields.io/badge/rust-2021%20edition-f97316.svg)](Cargo.toml)
[![Tests](https://img.shields.io/badge/tests-unit%20%2B%20live%20Chromium-06b6d4.svg)](#verification--evaluations)
[![Token Savings](https://img.shields.io/badge/tokens-%E2%88%9299.6%25%20vs%20AXTree-22c55e.svg)](#head-to-head-evals-vs-playwright)

**An open-source, Rust-native MCP browser and 1–100 tab daemon built for AI agents.**  
Instead of forcing LLMs to parse bloated HTML, noisy Accessibility JSON, or slow full-page screenshots, the engine extracts a compressed, occlusion-culled, prompt-injection-hardened **semantic viewport graph** directly from native browser layout internals — with **zero JavaScript injected into web pages**.

[Why SWE?](#why-semantic-web-engine) · [Before & After](#before--after-what-the-model-sees) · [Architecture](#architecture) · [Quickstart](#quickstart) · [Benchmarks](#head-to-head-evals-vs-playwright) · [Roadmap](#roadmap)

</div>

---

## Why Semantic Web Engine?

Browser agents usually fail for four reasons: **token bloat**, **blind clicking behind overlays**, **hidden CSS prompt-injection traps**, and **slow single-step round-trips**. Semantic Web Engine addresses all four directly at the layout-extraction layer:

- **99.6% fewer tokens than Playwright AXTree** (and **89.8% fewer than Playwright ARIA**), emitting a clean `0–100` viewport-grid shorthand for off-the-shelf LLMs alongside a framed MessagePack binary IR (`SWE1`) for SDKs and custom encoders.
- **Zero JavaScript injected into pages**: merges Blink's native `DOMSnapshot.captureSnapshot` + `Accessibility.getFullAXTree` in Rust across open **Shadow DOM** and true cross-site out-of-process **iframes (OOPIFs)** — never runs `Runtime.evaluate` DOM walkers inside untrusted sites.
- **Layout-native 2D occlusion culling & prompt-injection hygiene**: strips `display:none`, `visibility:hidden`, `opacity:0`, `<4px` fonts, white-on-white / low-contrast WCAG camouflage, `-9999px` offscreen traps, `1×1 overflow:hidden` sr-only traps, zero-width/BiDi smuggling, and controls blocked behind modals or cookie banners (**7/7 blocked vs. 1/7 in Playwright**).
- **Safe transactional batching + label-addressed `page_act` + mouse-down race abort**: target controls by `#id` or by semantic `{role, label, row, under}` (no CSS/XPath selectors), chain multi-step actions or fill entire native forms atomically with `fill_form`, and get compact settled diffs (`33–136` tokens). Right before clicking and again while the mouse is held down, the engine re-verifies the target and aborts by releasing outside the page if the DOM shifts — preventing wrong-record commits under live table redraws (**0 / 900** single-tab and **0 / 200** wrong commits across 6 concurrent tabs vs. **54 / 200** wrong-record writes in Playwright and **31 / 200** in `agent-browser`).
- **Crash-safe saved tasks (`run`) & out-of-band human approvals (`/takeover/{token}`)**: save any completed browser flow to `<data_dir>/flows/*.json` (overridable via `--flows-dir`) and replay it deterministically without an LLM, with at-most-once commit tracking on disk, origin-bound `SWE_SECRET_<SITE>__<NAME>` environment secrets, and interactive `/takeover/{token}` visual streaming + approve/deny buttons for payments, deletions, logins, 2FA, or CAPTCHA handoff.
- **Smart Lean Loader + On-Demand Surgical Peek**: skips ads, trackers, video, and unviewed images at the network layer (downloading **1/12** gallery images vs. **12/12** in Playwright), and renders a tiny cropped PNG of just `#id` only when the AI explicitly calls `page_peek(#id)`.

---

## Before & After: What the Model Sees

A real checkout or SaaS page weighs **4,200–40,000+ tokens** in raw HTML (and **21,000–90,000+ tokens** as Accessibility JSON). Here is what `swe` hands the model instead:

```text
@page "Checkout — Acme Store" https://shop.example/cart [v1] [scroll: 0/233%]
region nav "Main navigation" @0,0 100x8 {
  #1 lnk "Acme" @2,2
  #2 inp search "Search products..." @6,2 40x5
  #3 btn "Cart (2)" @48,2
}
region main @5,11 90x52 {
  h1 "Your Cart"
  row @5,20 | #4 img("coffee-grinder.jpg") | "Burr Grinder Pro — $89.00" | #5 inp num "Quantity" val="1" | #6 btn "Remove"
  form "Shipping" @5,34 90x29 {
    #7 inp text "Full name" [req] @6,39 40x5
    #8 inp email "Email" [req] @48,39 40x5
    #9 sel "Shipping" val="Standard (Free)" opts=["Standard (Free)","Express ($12)","Overnight ($29)"] @6,48 40x5
    #10 btn primary "Continue to Payment" @6,55 28x6
  }
}
... [below: footer, customer care]
```

The agent fills and submits the entire form in **one batched turn**, and receives a **compact settled diff** (with automatic modal occlusion detection):

```text
@diff v1->v2 [settled 18ms] [batch: 4/4 ok]
~ #9 val="Express ($12)"
- region main/form "Shipping"
+ region dialog modal "Verify Address" @20,25 60x40 {
    h2 "Verify Shipping Address"
    txt "Did you mean 123 Main St, Suite 4?"
    #11 btn primary "Use Suggested" @25,55 22x6
    #12 btn "Keep Mine" @52,55 18x6
  }
! occluded: nav, main (behind dialog)
```

---

## Head-to-Head Evals vs. Playwright

Measured on **14 live tasks** (`6` public internet websites + `8` repeatable local real-JS interactive apps) running live Chromium CDP vs. live Playwright Chromium with exact `o200k_base` BPE tokenization ([full breakdown in `evals/RESULTS.md`](evals/RESULTS.md)):

| Metric | **Semantic Web Engine** | Playwright (Full AXTree) | Playwright (ARIA Snapshot) | Playwright (Screenshots) |
| :--- | ---: | ---: | ---: | ---: |
| **Task Success Rate** | **14 / 14 (100%)** | 14 / 14 (100%) | 14 / 14 (100%) | 14 / 14 (100%) |
| **Total `o200k_base` Tokens** | **20,811** | 5,675,674 (**−99.6%**) | 203,158 (**−89.8%**) | 44,200 vision tokens |
| **Total Agent Turns** | **33 (−17.5%)** | 40 | 40 | 40 |
| **Total Wall-Clock Time** | **16.28 s (−28.0%)** | 22.61 s | 22.61 s | 22.61 s |
| **Hidden CSS Prompt-Injection Blocked** | **7 / 7 (100%)** | 1 / 7 (14%) | 1 / 7 (14%) | N/A (pixels) |
| **Gallery Image Requests (12 imgs + 1 peek)** | **1 / 12** | 12 / 12 | 12 / 12 | 12 / 12 |

Offline Rust core microbenchmarks ([`benchmarks/RESULTS.md`](benchmarks/RESULTS.md)): **0.02–0.34 ms p50** viewport extraction, **−98.0%** tokens on a 150 KB production SPA DOM (`40,099 → 810` tokens), and **100 concurrent tabs** laid out and extracted in **154.5 ms** (**+46.6 MB** RSS).

### v0.2 Reliability & Live Real-Site Verification

Measured against live Chromium ([full status & open gates in `docs/V02_BLUEPRINT.md` §8.5](docs/V02_BLUEPRINT.md#85-as-built-2026-12-23)):

| Benchmark / Suite | Result | Details |
| :--- | :--- | :--- |
| **Table redraw race (`evals/run_flows.py --race`)** | **0 / 200 wrong commits** (~0.5–0.9% 6-tab draft race) | 6 concurrent tabs, table redraws 0–149 ms after typing: **195–196 / 200** finished right, **4–5 / 200** cleanly stopped mid-click without writing, **0 / 200** wrong final commits (`1 / 200` wrong intermediate draft on re-run caught before commit by `readback`; vs. **54 / 200** wrong-record writes in Playwright and **31 / 200** in `agent-browser`) |
| **Saved tasks on changed pages (`evals/run_flows.py`)** | **56 / 56 right** | 4 multi-step flows across 6 page mutations + baseline; 0 wrong or repeated writes, 0 false `done` claims |
| **Atomic `fill_form` on 12 heavy public forms (`evals/fill_form_real.py`)** | **101 / 107 native controls (94.4%), 0 wrong** | 12 distinct public domains (GitHub, arXiv, Internet Archive, Open Library, Bugzilla multi-select, Bootstrap 5.3 Checkout, USWDS, httpbin, Selenium, W3C, Pico CSS, Bulma); **101 / 101** addressable controls set, **8 / 8** atomic refusals passed, live Bulma promo overlay caught via `occluded_by` |
| **Atomic `fill_form` on 13 real forms (`evals/real_forms_and_widgets.py`)** | **13 / 13 forms, 55 / 55 controls (100%)** | Live public forms across raw HTML, Bootstrap 5, React Hook Form, Mantine, MUI, W3C ARIA switches, Selenium, MDN, EvilTester, HerokuApp, ExpandTesting; **0 wrong values** on independent scrolled readback + atomic disabled-field refusal verified |
| **Real component libraries (`evals/real_forms_and_widgets.py`)** | **5 / 5 passing** | `page_act` open + select + readback passed on **Radix UI**, **Material UI**, **react-select**, **W3C APG combobox**, and **Ant Design v6** virtualized `<Select>` (correlating SR-collapsed `role="listbox"` with visible clickable popup rows natively, zero JS) |

---

## Architecture

Every browser engine sits behind a single Rust trait (`backend_trait::EngineBackend`), so our Phase 2A Chromium backend and the upcoming Phase 2B paint-free Servo fast lane share the exact same extractor, diff engine, safety policy, daemon, MCP server, and SDKs:

```mermaid
flowchart LR
    Agent["AI Agent / MCP Client (Claude, Gemini, Cursor, SDK)"] --> Daemon["swe daemon / swe mcp (1-100 Tabs, Profiles, Auth)"]
    Daemon --> Router["Backend Router (auto / chromium / harness / servo)"]
    Router --> Chrome["backend-chromium (Native Zero-JS CDP)"]
    Router --> Harness["backend-harness (Offline HTML5 + Taffy)"]
    Router -. "Phase 2B Fast Lane" .-> Servo["backend-servo (Paint-Free Servo)"]
    Chrome --> Core["Rust Core Pipeline (extractor -> diff-engine -> shorthand -> action-policy)"]
    Harness --> Core
    Core --> Daemon
    Daemon --> Takeover["Interactive /takeover/token Stream (Login / 2FA)"]
```

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for the full design specification and Phase 2B Servo integration contract.

---

## Quickstart

### Prerequisites

- **OS**: macOS or Linux (x64 / arm64); on Windows, run inside **WSL** (the daemon uses Unix domain sockets).
- **Rust** (`cargo`) — or use Docker below.
- **Any local Chromium browser** (Chrome, Brave, Chromium, or Edge) is auto-detected on macOS and Linux with zero download and isolated profiles. On headless servers/CI, run `swe setup` to download pinned Chrome-for-Testing.

### 1. Build & Inspect Any Live Website (30 Seconds)

```bash
git clone https://github.com/cvnfinn/semantic-web-engine.git
cd semantic-web-engine
cargo build --release --bin swe

# Confirm your auto-detected local browser (or install Chrome-for-Testing on servers)
./target/release/swe setup --check-only

# Inspect any live site right from your terminal
./target/release/swe inspect https://news.ycombinator.com
./target/release/swe inspect https://example.com
```

### 2. Connect to Claude Desktop, Cursor, or Antigravity (MCP)

Point your MCP client at the built binary (or via the included zero-compile Node launcher in `packages/mcp-launcher/`):

```json
{
  "mcpServers": {
    "semantic-web-engine": {
      "command": "/path/to/semantic-web-engine/target/release/swe",
      "args": ["mcp"]
    }
  }
}
```

<details>
<summary>MCP tools of <code>swe mcp</code></summary>

By default a client sees `tab_open`, `tab_close`, `page_snapshot`, `page_act`, `run` and `takeover_start`. `swe mcp --tools all` offers all 14:

| Category | Tools |
| :--- | :--- |
| **Tabs & Lifecycle** | `tab_open`, `tab_list`, `tab_close`, `tab_hibernate` |
| **Observation** | `page_snapshot`, `page_navigate`, `page_load_html`, `page_peek` |
| **Interaction** | `page_act` (single op or safe multi-step `batch`, on a `#id` or a control named by role, label, row and heading, or a whole form with `fill_form`), `page_scroll` |
| **Saved tasks** | `run` |
| **Network** | `site_loading_mode` |
| **Human Handoff** | `takeover_start`, `takeover_end` |

</details>

#### Saved tasks

A task done once can be saved and done again for other values, without a model:

```jsonc
// After doing it once in tab t1. Every value that was typed or chosen gets a name.
run {"save": "credit", "tab_id": "t1", "params": {"invoice": "INV-10", "amount": "12.50"}}
// Later, in a new tab.
run {"name": "credit", "args": {"invoice": "INV-22", "amount": "8.00"}}
```

- The task is a JSON file in `<data_dir>/flows/` (overridable via `--flows-dir`), which can be reviewed and committed. Passwords, PINs and card numbers are not in it. They are read from the environment, from a double-underscore variable that also names the site, like `SWE_SECRET_PORTAL_EXAMPLE_COM__PASSWORD` (requiring `https://` for non-loopback origins). If it is not set, the reply says which one is needed.
- If a step cannot be done, the reply says which one, whether anything was sent, and what the page shows. `run {"run_id": …, "from": …, "patch": …}` changes that step and goes on. The change is stored once it has worked.
- A step that sends something is never sent a second time by the agent. If its result does not show up, a person decides on the takeover page.
- A run on a site that needs a login: open a tab with the right `profile` and give its `tab_id`.

#### Approvals

`swe mcp --policy policy.json` (also `swe daemon`) sets which steps need a person, for example `{"require_approval_for_payments": true, "require_approval_for_deletions": true}`. The agent gets a link from `takeover_start`, and only the buttons on that page (protected by hidden CSRF tokens, `HttpOnly; SameSite=Strict` cookies, CSP, and `X-Frame-Options: DENY`) can approve the step. When `--policy` is set on `swe daemon`, `POST /tabs/{id}/policy` and `POST /tabs/{id}/policy/approve` return `403 Forbidden` unless a separate `--admin-token` / `SWE_ADMIN_TOKEN` is configured and sent via `X-SWE-Admin-Token`, so an agent holding `--auth-token` cannot relax operator policy or self-approve actions.

### 3. Run the 1–100 Tab Daemon or Docker Container

```bash
# Local / remote multi-tab daemon (HTTP + WebSocket + Unix IPC + /takeover/{token})
# Pass SWE_AUTH_TOKEN via environment variable rather than CLI argv so it stays out of `ps`.
SWE_AUTH_TOKEN="change-me" ./target/release/swe daemon --port 7331 --backend auto \
  --unix-socket "$HOME/.local/state/semantic-web-engine/swe.sock"

# Attach to an already-running browser instead of launching a child process
./target/release/swe daemon --port 7331 --cdp-url http://127.0.0.1:9222

# Or deploy via Docker Compose (binds 127.0.0.1:7331; set SWE_CHROME_NO_SANDBOX=1 if your container runtime disallows Chrome's user-namespace sandbox)
SWE_AUTH_TOKEN="change-me" docker compose up --build -d
curl http://127.0.0.1:7331/health
```

### 4. Use from Python or TypeScript SDKs

Install locally via `pip install ./sdks/python` or import `@semantic-web-engine/client` (`sdks/typescript`):

<details>
<summary>Python SDK Example (zero external dependencies)</summary>

```python
from semantic_web_engine import SweClient

client = SweClient("http://127.0.0.1:7331", auth_token="optional-token")
tab = client.open_tab(url="https://the-internet.herokuapp.com/login", profile="demo")
print(tab["shorthand"])

# Fill & submit in a single transactional batch
res = client.act(tab["tab_id"], [
    {"op": "fill", "id": 1, "value": "tomsmith"},
    {"op": "fill", "id": 2, "value": "SuperSecretPassword!"},
    {"op": "click", "id": 3},
])
print(res["diff_shorthand"])

# A whole form: every field fits exactly one control, or nothing is filled in. Sends nothing
client.act(tab["tab_id"], [
    {"op": "fill_form", "fields": [{"label": "Name", "value": "Ana"}, {"label": "Company", "checked": True}]},
])

# Or name the control. Stops unless exactly one fits, wherever it is on the page
client.act(tab["tab_id"], [
    {"op": "click", "target": {"role": "button", "label": "Credit", "row": {"Invoice": "INV-10"}}},
])
```

</details>

<details>
<summary>TypeScript / Node SDK Example (zero external dependencies)</summary>

```js
import { SweClient } from "./sdks/typescript/src/index.mjs";

const client = new SweClient("http://127.0.0.1:7331", { authToken: "optional-token" });
const tab = await client.openTab({ url: "https://example.com" });
console.log(tab.shorthand);

// Layer 1 Canonical Binary IR (`SWE1` framed MessagePack)
const bin = await client.snapshotBinary(tab.tab_id);
console.log(`Binary IR frame: ${bin.payloadLen} bytes`);
```

</details>

---

## Security & Safety by Design

- **Built-in Layout Hygiene & Secret Redaction**: Automatically strips invisible/camouflaged prompt-injection text (`opacity: 0`, `filter: opacity(0)`, `clip-path`/`clip` zero-area traps, `<4px` fonts, low WCAG contrast including CSS Color 4 spaces and `-webkit-text-fill-color`, offscreen `-9999px`, `1×1 overflow:hidden`, negative `z-index` behind opaque backdrops, zero-width/BiDi/Variation-Selector/Unicode-Tag smuggling), scopes `<label>` and `aria-labelledby` strictly to visible same-frame elements, and redacts non-empty `<input type="password">` values to a fixed `[redacted]` marker without exposing plaintext or length.
- **Scheme, SSRF & Domain Guardrails**: Blocks `file://`, `javascript:`, `data:`, `/takeover/tk_*`, and cloud metadata endpoints (`169.254.169.254`, `169.254.170.2`, `[fd00:ec2::254]`, `metadata.google.internal`, `metadata.goog`) by default; supports opt-in `block_private_networks: true` and `allowed_domains` / `blocked_domains` enforced across navigations, HTTP/JS redirects (CDP `Fetch`), snapshots, peeks, link clicks, takeover `Navigate`, and cross-origin OOPIFs.
- **Bound Single-Use Approval Gates**: Optional human confirmation for payments, destructive deletions, and authentication controls (including password `key_press`, `menu_item`, `form="id"` submits, and `click_at`), cryptographically bound to `(category, url, action_summary)` with a 5-minute TTL and automatic invalidation on any mutating tab action or navigation.
- **Daemon & Takeover Defense-in-Depth**: Enforces `Host` (DNS-rebinding) and `Origin` (CSWSH/CSRF) validation, unguessable random tab IDs, mandatory `--auth-token` / `SWE_AUTH_TOKEN` on non-loopback binds (unless `--allow-unauthenticated`), separate `--admin-token` / `SWE_ADMIN_TOKEN` for locked `--policy` daemons, owner-only `0600` Unix sockets with auth + 2 MiB line cap, user-private OS `--data-dir` defaults, and fail-closed SHA-256 verification on the `@semantic-web-engine/mcp` launcher.

Report security issues privately via [SECURITY.md](SECURITY.md).

---

## Verification & Evaluations

```bash
# Formatting, Clippy lints, and all Rust + live Chromium CDP + takeover WS tests
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
RUSTFLAGS="-D warnings" cargo test --workspace --all-targets --all-features

# Saved tasks on pages that have changed since (+ 200-run concurrent table redraw race)
python3 evals/run_flows.py
python3 evals/run_flows.py --race

# Live real published component libraries (Radix, MUI, react-select, W3C APG, AntD) & 13 real public forms
python3 evals/real_forms_and_widgets.py

# Head-to-head evals vs. Playwright (deterministic live Chromium, zero API spend)
python3 evals/run_eval.py --mode deterministic

# Head-to-head live LLM evals (Gemini, Claude, or OpenAI)
GEMINI_API_KEY=... python3 evals/run_eval.py --mode llm --provider gemini

# Python & TypeScript SDK E2E tests
python3 sdks/python/test_sdk.py
node sdks/typescript/test_sdk.mjs
```

---

## Workspace Layout

```text
semantic-web-engine/
├── Cargo.toml                       # Rust workspace manifest
├── Dockerfile & docker-compose.yml  # Multi-stage Rust + Chromium production image
├── .github/                         # CI, cross-platform Release, Dependabot, Issue/PR templates
├── docs/                            # Architecture blueprint & adaptive SVG brand assets
├── crates/
│   ├── semantic-ir/                 # Layer 1 Canonical Binary IR (`SWE1` framed MessagePack) & WCAG contrast math
│   ├── backend-trait/               # `EngineBackend`, `TakeoverBridge`, shared `LeanLoaderPolicy`
│   ├── backend-chromium/            # Native zero-JS CDP backend, browser auto-detect, `swe setup`, screencast takeover
│   ├── backend-harness/             # Offline HTML5 (`html5ever`) + CSS + `taffy` layout harness & built-in fixtures
│   ├── backend-servo/               # Phase 2B paint-free Servo fast-lane contract (`--features servo-native`)
│   ├── extractor/                   # Exact 2D occlusion culling, prompt-injection hygiene, wrapper collapse, row grouping
│   ├── shorthand/                   # Layer 2 compact 0–100 viewport grid DSL + anti-spoofing escaping
│   ├── diff-engine/                 # Animation/jitter suppression, settle coalescing, minimal diffs & urgent alerts
│   ├── action-policy/               # Actions by #id or by name, transactional batching, cross-origin & approval guardrails
│   ├── daemon/                      # 1–100 tab runtime, profiles, hibernation, HTTP/WS/Unix IPC, MCP server, takeover WS
│   └── cli/                         # `swe` CLI (`setup`, `inspect`, `diff`, `daemon`, `mcp`, `bench`, `fixtures`)
├── evals/                           # Head-to-head eval harness (SWE vs. Playwright AXTree/ARIA/Screenshots)
├── packages/mcp-launcher/           # Zero-compile Node MCP launcher with SHA-256 binary verification
├── sdks/                            # Zero-dependency Python & TypeScript/Node clients
└── benchmarks/                      # Offline Rust core microbenchmarks (`swe bench`)
```

---

## Roadmap

- [x] **Phase 1 — Modular Rust Core & Protocol**: Binary IR (`SWE1`), 2D occlusion culling, CSS prompt-injection hygiene, compact `0–100` shorthand, settled diff engine, transactional batching, 1–100 tab daemon, MCP server, and Python/TS SDKs.
- [x] **Phase 2A — Live Zero-JS Chromium CDP & Release Packaging**: Auto-detected local Chrome + `swe setup`, zero-JS `DOMSnapshot` + `AXTree` merger (Shadow DOM + OOPIFs), CDP `Fetch` lean loader + scrolled PNG surgical peek, interactive `/takeover/{token}` screencast stream, 14-task head-to-head Playwright eval suite, Docker image, MCP launcher, and CI/Release workflows.
- [ ] **v0.2 — Label-addressed `page_act`, saved tasks (`run`), `fill_form`, and takeover approvals** ([Blueprint](docs/V02_BLUEPRINT.md)): `page_act` targets controls by role/label/row/heading with mouse-down pre-click verification, `run` saves and resumes repeatable flows with crash-safe at-most-once commits and origin-bound secrets, `fill_form` fills native forms atomically by label without submitting (passing §8.3 across **101/107 (94.4%)** controls on 12 production forms + **55/55** across 13 framework forms, **0** wrong values; **5/5** real component libraries passing), and risky actions require human approval on `/takeover/{token}`. Built; logged-in portal gate and npm publish remaining.
- [ ] **Phase 2B — Paint-Free Servo Fast Lane**: Link Servo's `FragmentTree` + `StackingContextTree` + `FetchContext` behind `crates/backend-servo` for ultra-dense zero-GPU 100-tab execution, with automatic Chromium fallback on unsupported Web APIs.

---

## Contributing & License

Contributions are welcome! Please read [CONTRIBUTING.md](CONTRIBUTING.md) and our [Code of Conduct](CODE_OF_CONDUCT.md) before opening a pull request. See [CHANGELOG.md](CHANGELOG.md) for release history.

Dual-licensed under either of:

- **MIT License** ([LICENSE-MIT](LICENSE-MIT))
- **Apache License, Version 2.0** ([LICENSE-APACHE](LICENSE-APACHE))

at your option.
