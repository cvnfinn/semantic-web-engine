# Semantic Web Engine v0.2 Blueprint — Composable, Zero-LLM Agent Primitives

> **Status:** Draft Architecture & Implementation Plan (Post-v0.1.0, Pre-Implementation Review)  
> **Target Repository:** [`cvnfinn/semantic-web-engine`](https://github.com/cvnfinn/semantic-web-engine)  
> **Related Docs:** [`docs/ARCHITECTURE.md`](./ARCHITECTURE.md) · [`evals/RESULTS.md`](../evals/RESULTS.md) · [`benchmarks/RESULTS.md`](../benchmarks/RESULTS.md)

---

## 1. Executive Summary & Product Thesis

`semantic-web-engine` **v0.1.0** solved the **observation and safety layer** for browser agents: native zero-JS Chromium CDP extraction (`DOMSnapshot.captureSnapshot` + `Accessibility.getFullAXTree`), exact 2D occlusion culling, 7/7 CSS prompt-injection hygiene, 33–136 token settled diffs (`−99.6%` tokens vs. Playwright AXTree), safe transactional action batches (`execute_batch`), CDP `Fetch` lean asset loading + `surgical_peek`, and live `/takeover/{token}` human handoff.

**v0.2** attacks the next bottleneck: **agents still re-discover the same websites on every run using slow, linear `snapshot → click → snapshot` loops.**

Rather than adding a kitchen sink of unrelated features or embedding paid LLM APIs inside the browser runtime, v0.2 fuses ten validated mechanisms into **one cohesive 3-layer stack** exposed as **four composable MCP/SDK verbs**:

1. **`converge(target)`** — Declarative, fixed-point reconciliation for messy conditional web forms (literals or opaque RAM handles) using zero-click `DOMSnapshot`/AX constraints, format-tolerant readback, interactive ARIA comboboxes, and strict abstain-on-ambiguity.
2. **`run_lock(skill, args)`** — Zero-internal-LLM execution of human-readable, git-diffable `swe.lock.json` workflows captured automatically from Run 1, with URL templates, ordered dependency-safe steps, bounded `repeat(max_iters)` pagination, dynamic CDP domain jailing, and mandatory pre-commit readback guards.
3. **`resume(trap_id, mode, ...)`** — **Caller-delegated paused-tab coroutine recovery.** On UI drift, ambiguity, surprise modals, or MFA, `swe` freezes the live authenticated tab in place and yields a ~60-token `SWE1` interrupt (`AmbiguousTarget`, `UnexpectedState`, `HumanTakeover`) back to the calling MCP agent (or `/takeover/{token}`), cleanly separating **transient detours** (dismiss a one-off banner without polluting the lockfile) from **permanent hot-patches** (`mode: "harden"`).
4. **`warp(intent, params)`** — Pure-Rust BM25 + frecency lateral teleporting across authenticated dashboards via a portable, git-committable `.sweatlas` (`{id}` URL templates with strict tenant/mode-prefix pinning + 1-hop read-only modal/tab edges + ~50-token single-hop drift healing).

### Why This Exact Moat (2026 Competitive Landscape)

| Incumbent | What It Owns Today | The Structural Gap v0.2 Targets |
| :--- | :--- | :--- |
| **`vercel-labs/agent-browser`** (Rust, ~56k★) | Compact snapshots, `batch --bail`, `--capture flow` / `flow run --param`, encrypted auth vault, `--allowed-domains`, `--confirm-actions`, WebMCP | Saved flows return flat failure statuses (`drifted`, `auth_expired`) rather than suspending a live tab mid-execution for caller-delegated recovery; imperative flows lack read-before-write desired-state form convergence (`converge`). |
| **`browserbase/stagehand`** (TS/Py, ~26k★) | Cached `act()`/`observe()` replay with internal LLM self-healing | v4 removed local `cacheDir` in favor of hosted Browserbase `serverCache`, archived self-hostable `mcp-server-browserbase`, and couples self-healing to an embedded LLM/cloud runtime. |
| **`Skyvern` / `Midscene` / `workflow-use`** | Compiled/cached scripts with AI drift fallback | All embed paid internal LLM/VLM keys inside the automation runtime rather than inverting recovery back across MCP to the caller's already-authenticated agent. |
| **`microsoft/playwright-mcp` & `chrome-devtools-mcp`** | Official accessibility/CDP MCP servers with single-pass `fill_form` | Single-pass ref filling breaks on conditional reveals/resets; multi-step execution relies on unsandboxed JS (`browser_run_code_unsafe`). |
| **W3C `WebMCP`** | Declarative HTML form schemas for agents | Requires site-owner opt-in and explicitly notes in `agentic-forms.md` that *Highly Dependent Fields* break static declarative schemas. |
| **`unbrowse-ai/unbrowse`** (Rust, ~980★) | Local BoringSSL capture/replay of direct first-party HTTP/JSON APIs | Operates at the HTTP API layer rather than DOM/CSRF/widget-coupled workflows requiring live browser layout & interactive recovery. |

### Hard Non-Negotiable Constraints

Every architectural decision in this blueprint obeys seven hard engineering guardrails derived from prior-art analysis and CDP protocol constraints:

1. **Zero mandatory paid LLM APIs inside `swe`:** All local execution, matching, coercion, BM25 ranking, and trapping run deterministically in Rust for free; reasoning on drift is delegated strictly to the external calling MCP client (or `/takeover` human).
2. **Zero JavaScript injected into web pages:** All extraction, constraint reading, and input dispatch continue using native Blink CDP (`DOMSnapshot`, `Accessibility`, `Input`, `Network`, `Fetch`).
3. **No blanket non-GET / WebSocket write-fencing on live SPAs:** Modern SPAs (GraphQL, Salesforce Aura, Linear, Next.js Server Actions, OAuth refresh, coupon/tax calculators) routinely issue `POST` requests for read-only views and hydration. Network telemetry is **observational by default**, using baseline read-request allowlists captured at record time and explicit pre-commit action gating rather than aborting every non-GET request.
4. **No shadow-tab cookie+`localStorage` cloning of live modals/wizards:** CDP cannot clone V8/React JS heap, drops `sessionStorage`/`IndexedDB`, and risks invalidating single-use CSRF or rotating OAuth refresh tokens.
5. **No live `Fetch.requestPaused` parking across LLM/human think turns:** Holding live HTTP requests paused trips 10–30s client fetch timeouts and breaks multi-request submits; all approval/yield pauses happen cleanly **between actions while the page is idle**.
6. **No "no-BAA HIPAA compliance" claims:** Handle vaulting and echo redaction are explicitly positioned as **defense-in-depth PII minimization and zero-transcription-error transfer**, never a legal substitute for BAA/ZDR/VPC controls.
7. **No Day-100 cold-start YAML authoring wall:** Every reusable artifact (`swe.lock.json`, `.sweatlas`) is captured passively or from a single exploratory run / `/takeover` walkthrough—never requiring users to hand-write a bespoke DSL before seeing value.

---

## 2. Unified 3-Layer System Architecture

v0.2 adds four focused workspace crates directly atop v0.1's `semantic-ir`, `backend-trait`, `extractor`, `diff-engine`, `action-policy`, `backend-chromium`, and `daemon`, keeping `EngineBackend` clean so Phase 2B (`backend-servo`) inherits all v0.2 primitives automatically:

```mermaid
flowchart TB
    Client["MCP Client / SDK / CLI (Claude, Cursor, Python, TS)"]

    subgraph Daemon["crates/daemon (McpServer, Axum HTTP/WS, TabManager)"]
        MCP["MCP Tools: existing 15 + warp, converge, run_lock, resume, handle_capture"]
        Capture["Passive Trace & Atlas Recorder"]
        Suspended["Suspended Trap Registry (trap_id -> pinned live tab + continuation)"]
        Takeover["Existing /takeover/{token} Screencast Bridge"]
    end

    subgraph V02["New v0.2 Rust Crates"]
        Flow["Layer 3: crates/flow-runtime\n(swe.lock.json compiler, bounded VM, yield/resume, detour vs harden)"]
        Reconciler["Layer 2: crates/reconciler\n(3-pass fixed-point converge, ARIA combobox, format-tolerant readback)"]
        Vault["Layer 2b: crates/handle-vault\n(RAM $h/$row handles, formatters, exact-value echo redaction & peek taint)"]
        Atlas["Layer 1: crates/atlas\n(.sweatlas {id} URL templates, prefix pinning, BM25 + frecency warp)"]
    end

    subgraph V01["Existing v0.1.0 Core Pipeline"]
        Policy["crates/action-policy (execute_batch, SafetyPolicy, dynamic domain jail)"]
        Core["crates/extractor + diff-engine + shorthand + semantic-ir"]
        Backend["crates/backend-chromium (Zero-JS CDP) / backend-harness / backend-servo"]
    end

    Client --> MCP
    MCP --> Flow
    MCP --> Reconciler
    MCP --> Atlas
    MCP --> Vault
    Flow --> Atlas
    Flow --> Reconciler
    Flow --> Suspended
    Flow --> Policy
    Suspended -. "HumanTakeover" .-> Takeover
    Reconciler --> Vault
    Reconciler --> Policy
    Atlas --> Policy
    Policy --> Core
    Core --> Backend
    Backend -. "Passive SWE1 + NetworkTelemetry" .-> Capture
    Capture -.-> Atlas
    Capture -.-> Flow
```

### Workspace Layout Delta (`Cargo.toml`)

```text
crates/
├── semantic-ir/        # [extend] additive HTML5/ARIA constraint fields, Combobox role, NetworkTelemetry
├── backend-trait/      # [extend] RawLayoutBox constraint attrs, passive network observation hook
├── backend-chromium/   # [extend] zero-JS constraint harvest in snapshot.rs, CDP navigation domain jail, observational Network tap
├── extractor/          # [extend] preserve Combobox/Listbox/Option semantics & section ancestry
├── diff-engine/        # [unchanged core] feeds settled diffs straight to reconciler & yield traps
├── action-policy/      # [extend] dynamic redirect confinement + hook into flow-runtime guards
├── atlas/              # [NEW - Slice 2] .sweatlas persistence, URL parameterization, BM25 + frecency warp
├── reconciler/         # [NEW - Slice 1] fixed-point converge(), abstain-on-ambiguity, format-tolerant readback
├── handle-vault/       # [NEW - Slice 3] RAM handle store, formatters, echo redaction, surgical_peek taint
├── flow-runtime/       # [NEW - Slice 1] capture -> swe.lock.json, bounded runner, paused-tab yield/resume
├── daemon/             # [extend] TabSession trap registry, auto-exposed locked MCP tools, REST routes
└── cli/                # [extend] `swe lock`, `swe warp`, `swe converge` subcommands
```

---

## 3. Prerequisites in Existing v0.1.0 Crates

Before building Slice 1, four minimal, backward-compatible extensions are required in the existing core:

### 3.1 Zero-JS Constraint & Combobox Harvesting (`semantic-ir`, `backend-trait`, `backend-chromium`)

`crates/backend-chromium/src/snapshot.rs` already queries `DOMSnapshot.captureSnapshot` and `Accessibility.getFullAXTree` with zero injected JS. Extend `RawLayoutBox`, `SemanticNode`, and `NodeState` additively (`#[serde(default, skip_serializing_if = ...)]` so `SWE1` wire compatibility is preserved):

- **From `DOMSnapshot` node attributes (zero extra CDP round-trips):**
  - `autocomplete: Option<String>` (e.g., `"billing postal-code"`, `"email"`, `"tel"`)
  - `pattern: Option<String>`, `min: Option<String>`, `max: Option<String>`, `maxlength: Option<u32>`
  - `aria_controls: Option<String>`, `aria_haspopup: Option<String>`, `aria_errormessage: Option<String>`
- **From `Accessibility.getFullAXTree` (`AxNodeInfo` in `snapshot.rs`):**
  - `invalid: bool` (`AXPropertyName::Invalid` where value != `"false"`)
  - `errormessage_text: Option<String>` (resolved via `AXPropertyName::Errormessage` `relatedNodes`)
  - `autocomplete_mode: Option<String>` (`AXPropertyName::Autocomplete`: `"inline" | "list" | "both"`)
  - Explicit `SemanticRole::Combobox` + `RegionKind::ListBox` / `SemanticRole::Option` so custom React/Radix/MUI dropdowns are cleanly distinguished from native `<select>` elements.

### 3.2 Observational Network Telemetry (`backend-trait`, `backend-chromium`)

Do **not** expand `Fetch.enable` to block non-GET traffic. Instead, listen passively to `Network.requestWillBeSent` (already lightweight over the existing tab CDP session) and attach a rolling per-action `NetworkActivitySummary` to `RawLayoutFrame`:

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkRequestStamp {
    pub method: String,          // GET, POST, PUT, PATCH, DELETE
    pub host: String,
    pub path_template: String,   // normalized path without query secrets
    pub graphql_op: Option<String>, // parsed only when JSON body has `operationName` + `query` starts with `query `
    pub is_tracker: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkActivitySummary {
    pub inflight_count: u32,
    pub requests_since_last_action: Vec<NetworkRequestStamp>,
}
```

This powers two critical behaviors without breaking GraphQL or OAuth SPAs:
1. **Network-quiet cascade settling** inside `converge` (waiting up to a tight cap, e.g. `400ms`, when a field change kicks off an async dependent-field fetch).
2. **Auto-save mutation detection** inside `converge` (halting cleanly if filling a field fires an unexpected non-baseline `PUT`/`PATCH`/`DELETE` or non-query `POST` before the user intends to commit).

### 3.3 Dynamic Navigation Domain Confinement (`backend-chromium`, `action-policy`)

Currently `SafetyPolicy::check_url` validates explicit `ActionOp::Navigate` URLs and current/iframe origins, but a `Click` can trigger an HTTP `302` or JS `window.location` redirect to an unauthorized host before the next step runs. Add a lightweight `Page.frameRequestedNavigation` / document-stage `Fetch` guard (active **only** when `SafetyPolicy::allowed_domains` or `blocked_domains` is non-empty, targeting `resourceType: "Document"` only) so locked flows cannot be redirected out of their domain jail mid-execution.

---

## 4. Slice 1 (Weeks 1–2 — Core Wedge): `crates/reconciler` + `crates/flow-runtime`

Slice 1 delivers the headline differentiator on its own and must pass empirical kill-criteria before Slices 2–3 begin.

### 4.1 `crates/reconciler` — Desired-State Conditional Form Reconciler (`converge`)

#### Public MCP / REST Contract
- **MCP Tool:** `page_converge`
- **HTTP Endpoint:** `POST /tabs/{id}/converge`

```json
{
  "tab_id": "t_01",
  "scope": "form \"Billing Details\"",
  "target": {
    "plan": "Pro",
    "country": "United States",
    "state": "California",
    "postal_code": "94107",
    "billing_cycle": "Annual",
    "agree_terms": true
  },
  "field_hints": {
    "postal_code": "#14"
  },
  "baseline_read_endpoints": ["POST /graphql#GetStates"],
  "max_passes": 3,
  "halt_on_autosave": true
}
```

#### Algorithm (3-Pass Fixed-Point Reconciliation)

1. **Scope Resolution:** If `scope` is provided, restrict candidate nodes to the matching `Region` (`Form`, `Dialog`, `Section`, `Main`) via `SemanticFrame::semantic_path`. If omitted and multiple forms exist with colliding labels, abstain rather than guess.
2. **Pass `p ∈ 1..=max_passes`:**
   - Capture live `SemanticFrame` (including zero-click `autocomplete`, `pattern`, `required`, `invalid`, `options`).
   - **Deterministic Section-Scoped Binding (Strict Abstain-on-Ambiguity):**
     - Priority 1: Explicit caller `field_hints[key]` (`#handle` or semantic path).
     - Priority 2: Exact HTML `autocomplete` token match (e.g. `postal-code`, `email`, `country-name`).
     - Priority 3: Exact normalized label / `aria-label` / `name` / `placeholder` match inside `scope`.
     - Priority 4: Controlled token-overlap match (`score >= 0.85` AND runner-up margin `>= 0.20`).
     - **Hard Safety Rule:** If ≥2 visible controls tie within the margin (e.g., `"Billing ZIP"` vs `"Shipping ZIP"` when caller passed `"zip"`), **never guess**—record `Abstain::Ambiguous { key, candidates }` and leave both controls untouched.
   - **Idempotent Delta Check (Format-Tolerant Readback):**
     - Compare each bound control's live AX/DOM value against desired `target[key]` using deterministic type-aware normalizers:
       - Currency/Number: strip currency symbols, thousands separators, trailing `.00` (`"1000"` ≡ `"$1,000.00"`).
       - Phone: strip formatting punctuation / compare E.164 / local digits (`"4155551234"` ≡ `"(415) 555-1234"`).
       - Date: parse common ISO / US / month-name projections (`"2026-07-14"` ≡ `"07/14/2026"` ≡ `"Jul 14, 2026"`).
       - Alias / Option Display vs Value: canonical ISO-2/ISO-3/full-name country & US-state tables (`"US"` ≡ `"United States"`), plus exact case-insensitive match against native `<select>` `SelectOptionInfo` (`text` or `value`).
     - Already-converged controls are **skipped with zero clicks** (preventing checkbox double-toggling and redundant `onChange` cascades).
   - **Execution & Interactive ARIA Combobox Handling:**
     - Native inputs/selects/checkboxes/radios dispatch through `action_policy::execute_batch`.
     - For `SemanticRole::Combobox` whose options are not mounted until opened: click anchor → wait for `settled_diff` listbox/portal (`role="listbox"` / `role="option"` anywhere in the top stacking layer, not only inside the form subtree!) → match option (or type filter text if `aria_autocomplete` is `list`/`both` and re-settle) → click exact matching option → verify readback. If popup fails to mount or has no unambiguous option, press `Escape` only if focus is inside the combobox listbox (never inside a parent modal without verifying the listbox owns focus) and mark `UnsupportedWidget`.
   - **Cascade & Auto-Save Guard:**
     - After mutations in pass `p`, wait for `SettleDiffEngine` settle + `NetworkActivitySummary::inflight_count == 0` (capped at `400ms`).
     - If `halt_on_autosave == true` and an unexpected non-baseline `PUT`/`PATCH`/`DELETE` or non-query `POST` fires during fill, halt immediately and return `status: "halted_autosave"` with the observed request stamp so the caller can decide whether to add it to `baseline_read_endpoints` or stop.
   - **Fixed-Point Termination:**
     - Re-read all targeted controls after settle.
     - If any previously set field was **clobbered/reset** by a sibling cascade (e.g., changing `country` wiped `state`) or a previously `Unmatched` target key **just mounted** in the DOM, continue to pass `p + 1`.
     - If all bound keys match desired state and no new target keys mounted, break early!
3. **Post-Convergence Audit (Pre-Submit):**
   - Scan `scope` for any `required && empty` or `aria_invalid` controls not in `target` and return them explicitly under `missing_required` and `validation_errors`.
   - **Never auto-clicks Submit.**

#### Deliberate v1 Cut
- **No route-keyed topological dependency cache in v1.** Caching unconditional `reveals`/`resets` edges per URL breaks on SPAs hosting multiple modals per route and on value-dependent branches (`US → State` vs `DE → VAT ID`), while 2–3 local CDP passes take <250 ms next to a single LLM turn.

---

### 4.2 `crates/flow-runtime` — Zero-Config Capture, `swe.lock.json`, & Paused-Tab Coroutine (`yield` / `resume`)

#### Zero-Config Capture Pipeline (No Hand-Authored YAML Wall)
1. Agent (or developer via `/takeover`) runs a normal exploratory session with `flow_capture_start(tab_id, skill_id, sample_args)` (or `swe mcp --auto-capture`).
2. `TabManager` passively appends every successful `page_navigate`, `page_act`, `page_converge`, and `page_scroll` alongside its pre/post `SemanticFrame` landmark hash, semantic target descriptor `(role, normalized_label, section_path, occurrence_idx)`, and `NetworkActivitySummary`.
3. Calling `flow_capture_freeze(tab_id, skill_id)` deterministically compiles the recorded trace into a **human-readable, git-diffable `swe.lock.json`** (zero LLM calls):
   - Lifts observed `sample_args` occurrences into `{{arg}}` parameter slots across URLs (`url_template`), `fill`/`select` values, and dynamic row predicates (`row_match: { contains: "{{invoice_id}}" }`).
   - Collapses adjacent single-screen form edits into an ordered `Converge` step (preserving dependency order observed during capture).
   - Records observed read-only XHR/GraphQL patterns as `baseline_read_endpoints`.
   - Attaches a mandatory `pre_commit_readback` guard automatically before any step classified by `SafetyPolicy` (or final submit click) so a drifted or laggy search table can never click `"Refund"` on the wrong entity!
   - Optionally registers the frozen skill dynamically in `McpServer` (`tools/list`) when listed under `.swe/locks/*.lock.json` (opt-in `--expose-locks` flag so `tools/list` never bloats by default).

#### `swe.lock.json` Schema (v1, Bounded & Non-Turing-Complete)

```json
{
  "schema_version": 1,
  "skill_id": "stripe_issue_partial_refund",
  "allowed_domains": ["dashboard.stripe.com"],
  "baseline_read_endpoints": ["POST /v1/graphql#ChargeDetails"],
  "params": {
    "charge_id": { "type": "string", "required": true },
    "amount_cents": { "type": "number", "required": true },
    "reason": { "type": "string", "default": "requested_by_customer" }
  },
  "steps": [
    {
      "pc": 0,
      "op": "navigate_template",
      "url_template": "https://dashboard.stripe.com/payments/{{charge_id}}",
      "expect_landmark": { "url_prefix": "https://dashboard.stripe.com/payments/", "heading_contains": "Payment" }
    },
    {
      "pc": 1,
      "op": "guarded_click",
      "target": { "role": "button", "label": "Refund", "section": "region main" },
      "expect_change": { "modal_opened": true }
    },
    {
      "pc": 2,
      "op": "converge",
      "scope": "region dialog \"Refund payment\"",
      "target": {
        "amount": "{{amount_cents}}",
        "reason": "{{reason}}"
      },
      "field_hints": {}
    },
    {
      "pc": 3,
      "op": "commit_click",
      "target": { "role": "button", "label": "Refund", "section": "region dialog \"Refund payment\"" },
      "pre_commit_readback": [
        { "section": "region dialog \"Refund payment\"", "contains": "{{charge_id}}" }
      ],
      "require_approval": true
    }
  ]
}
```

Supported bounded ops (statically verified by Rust before execution — zero arbitrary JS, guaranteed termination):
- `navigate_template` (checked against `allowed_domains` + dynamic CDP redirect jail)
- `warp` *(wired in Slice 2)*
- `guarded_click` / `guarded_row_click` (semantic `role + label + section` or parameterized row predicate `contains: "{{id}}"`, verified unobstructed via `extractor::check_target_occlusion`)
- `converge` (delegates to `crates/reconciler`, supporting both literals and Slice 3 `$h` handles)
- `repeat_bounded` (`max_iters <= 50`, cycle-checked by `SWE1` structural hash + cursor/page progress check — stops immediately on no-op or duplicate page)
- `extract` (pulls structured fields or Slice 3 `$row` handles from matching region/table)
- `commit_click` (requires `pre_commit_readback` verification + `SafetyPolicy` approval gate if configured)

#### Paused-Tab Coroutine: `yield` → `resume(detour | harden)`

When `flow_run(tab_id, lock_path, args)` runs locally in Rust:
- **Happy Path:** Executes every step natively over CDP with **0 LLM tokens** and returns `{ status: "completed", completed_steps, extracted, diff_shorthand }`.
- **Interrupt Path (Live Tab Suspended In Place):**
  - On any guard failure, `converge` abstention, unexpected modal/cookie banner, MFA/CAPTCHA screen, or domain-jail alert, `flow-runtime` **halts atomically before the failing step**, keeps the live authenticated tab parked in `TabSession` bound to a single-use `trap_id` (default idle TTL: `300s`, configurable), and returns a **~60-token typed interrupt**:

```json
{
  "status": "yielded",
  "trap_id": "trp_8f3a2c",
  "tab_id": "t_01",
  "skill_id": "stripe_issue_partial_refund",
  "pc": 1,
  "interrupt": "unexpected_state",
  "reason": "modal opened: \"What's new in Billing\" occluding button \"Refund\"",
  "diff_shorthand": "@diff v4->v5 [settled 14ms]\n+ region dialog modal \"What's new in Billing\" { #21 btn \"Dismiss\" }\n! occluded: main (behind dialog)",
  "takeover_url": null
}
```

The three closed interrupt variants:
1. **`AmbiguousTarget`**: Multiple controls match `(role, label)` or `converge` abstained on a key; includes the candidate `#id` handles + semantic paths.
2. **`UnexpectedState`**: Landmark missing, modal/banner occluding target, pre-commit readback mismatch, or unexpected auto-save write.
3. **`HumanTakeover`**: Login/2FA/CAPTCHA detected or `SafetyPolicy::RequireApproval` triggered; automatically arms `/takeover/{token}` and returns `takeover_url` (or `approval_token`).

**Resuming Without Poisoning `swe.lock.json`:**
Calling `flow_resume(trap_id, mode, ...)` supports two explicit modes:
- **`mode: "detour"` (Transient — Never Touches Lockfile):** Executes one-off `ops` (e.g., `[{"op":"click","id":21}]` to dismiss a promo/cookie banner, or waits for `/takeover` handback), verifies the occlusion cleared, and **retries step `pc` identically** using the untouched `swe.lock.json`.
- **`mode: "harden"` (Permanent Structural Drift Hot-Patch):** Applies a typed structural patch (`rebind_target`, `add_field_hint`, `update_url_template`, or `allow_baseline_read`), executes step `pc` live to verify it succeeds, and **atomically rewrites only that step in `swe.lock.json`** (returning a unified JSON diff for Git review) before continuing execution through `pc + 1..end` at zero tokens!

---

## 5. Slice 2 (Week 3): `crates/atlas` — Pure-Rust `.sweatlas` & `warp`

Once Slice 1 passes its kill-criteria, Slice 2 adds lateral SPA navigation memory with **zero ML runtime dependencies** (pure-Rust BM25 + frecency; no 22 MB ONNX weights hurting binary size or Docker images).

### Data Model (`.sweatlas.json` — Per-Origin, Git-Committable)
- **Strict Tenant / Mode Prefix Pinning:** Origins configure or detect mode/environment prefixes (e.g., `/test/` vs `/` on Stripe, `/sandbox/` vs `/prod/`) so `warp` **never** silently jumps across live/test or tenant boundaries.
- **Safe URL Parameterization (Avoiding Slug Collisions):** Passive URL templating ONLY parameterizes segments that match high-entropy ID shapes (UUIDs, numeric IDs, prefixed Stripe/Jira tokens like `cus_*`, `ch_*`, `PROJ-123`) OR segments explicitly observed varying across ≥2 distinct values in the same structural landmark position—preventing `/{owner}/{repo}` from colliding with static routes like `/settings/profile`.
- **Nodes:** `{ route_id, url_template, required_params, mode_prefix, landmark_title, landmark_headings, visible_region_labels, frecency_score, last_verified_ms }`.
- **Read-Only 1-Hop Edges:** Only edges triggered by `Link`, `Tab`, `MenuItem`, or `Nav` buttons whose `NetworkActivitySummary` contained zero non-baseline write requests (covering non-URL modal drawers and settings tabs one click past a URL anchor).

### Seeding & Execution (`page_warp` / `POST /tabs/{id}/warp`)
- **60-Second Cold-Start Seeding (Solves Day-1 Empty Atlas):** In addition to passive browsing accumulation, `atlas_seed(tab_id)` harvests all visible `<nav>` / sidebar `<a href>` links zero-click on the current authenticated page, and any `/takeover/{token}` human walkthrough automatically populates `.sweatlas` with zero LLM cost.
- **Query & Margin-Gated Abstention:** `warp(tab_id, intent, params?)` runs pure-Rust BM25 over `(route_id, url_template, landmark_title, landmark_headings, visible_region_labels)` weighted by frecency:
  - If top-1 score clears the confidence margin over top-2 AND all `required_params` are bound (explicitly or extracted from the active tab's URL under matching `mode_prefix`): executes the `{id}` URL jump (+ optional 1-hop read-only click), verifies destination landmarks, and returns the settled frame.
  - On ambiguous margin or missing param: **abstains cleanly**, returning the top-3 candidate routes (~80 tokens) so the calling LLM picks in one turn.
  - On drifted landmark (~50-token diff): returns the diff and triggers single-hop healing without mutating any form.

---

## 6. Slice 3 (Week 4): `crates/handle-vault` — Opaque RAM Handles & Echo Redaction

Slice 3 plugs directly into `crates/reconciler` and `crates/flow-runtime` to serve **sandboxed no-codegen MCP agents** and **cross-portal data transfers** where raw customer rows or credentials should not traverse LLM prompts or suffer digit transposition.

### Design & Security Boundaries (Honest Positioning)
- **Explicit Scope:** Defense-in-depth PII minimization and zero-transcription-error cross-tab actuation—**NOT** a legal replacement for HIPAA BAAs, ZDR endpoints, or VPC isolation.
- **Handle Minting (`handle_capture`):**
  - Mints RAM-only typed handles (`$h_<id>` for scalars, `$row_<id>.<col>` for paginated table rows or local JSON profiles) tagged with immutable provenance `(source_origin, data_class, allow_egress_origins)`.
  - Returns **only** column names, inferred shape masks (`"***@***.***"`, `"####-##-##"`), and row count (~40 tokens) to the LLM.
- **Deterministic Formatters & Composable Execution:**
  - `converge` and `swe.lock.json` accept `"$h_12"` or `"$row.dob | date:MM/DD/YYYY"` directly alongside literal strings; Rust dereferences handles strictly inside `backend.execute(EngineCommand::Fill/Select)` after checking `allow_egress_origins` against both tab origin and enclosing `frame_origin`.
  - Bulk cross-portal loops (`repeat_bounded` over `$rows`) support deterministic `where`-clause row partitioning (for conditional form variants) and enforce a **mandatory 1-row canary** with post-submit readback assertion before streaming rows `2..N`, writing per-row JSONL receipts and redacted `{row_idx, pc, settled_diff}` dead-letters on traps.
- **Bidirectional Exact-Value Echo Redaction & `surgical_peek` Tainting:**
  - Any tab that received a vaulted handle registers every dereferenced value AND its generated formatter derivatives (e.g., `4155551234`, `(415) 555-1234`, `415-555-1234`) into a tab-scoped `RedactionSet`.
  - Before emitting any subsequent `SemanticFrame`, `SemanticDiff`, or `shorthand` string on that tab, Rust scrubs exact matches of `RedactionSet` back to `{{$h_<id>}}`.
  - `surgical_peek` rejects or masks any PNG crop whose bounding box intersects a tainted input/node unless the caller explicitly sets `allow_tainted_peek: true`.
  - **Known Residual Limitation (Documented Upfront):** Server-originated PII that was *never* captured into a handle (e.g., pre-existing medical notes or account balances rendered by Portal B) is not in `RedactionSet` and is not scrubbed by best-effort regexes.

---

## 7. Deliberate Cuts & Non-Goals (Lessons Kept From Prior Critique)

| Cut Candidate | Why It Is Explicitly Excluded From v0.2 |
| :--- | :--- |
| **Active cookie-cloned shadow probing (`swe-tomograph` active half)** | Cloning live authenticated SPAs into shadow contexts breaks on modal-only forms and POST GraphQL/RPC reads; zero-click `DOMSnapshot`/AX extraction inside `converge` captures static constraints at zero risk. |
| **Zero-Chrome JS-less `.swetwin` / `swe-sim` / `swe-distill`** | Real React/Vue/Next.js widgets (`fill`/`select`/`check`/comboboxes) do not commute without JS execution; cutting Chrome saves ~1–2s against 30–60s LLM latency while causing off-policy false failures. `swe`'s warm Docker Chromium + HAR/staging fixtures remain the sound CI path. |
| **Vanilla `reqwest` HTTP pagination JIT** | `unbrowse-ai/unbrowse` already ships local Rust + Chrome-shaped BoringSSL API capture/replay; vanilla `reqwest` trips WAF JA3/JA4 checks and cannot teleport a frozen Chromium cursor tab mid-loop. |
| **SIMT 50-tab live stall clustering (`swe-simt`)** | 50 concurrent authenticated tabs on one origin hit 429/WAF bans, over-merged diff hashes risk destructive broadcasts, and Slice 3's **1-row canary + durable `harden=true` lockfile** strictly dominates parking 50 crashed tabs. |
| **Embedded SQLite `$t1` table silo (`swe-pipe` SQLite variant)** | Trapping scraped tables inside the browser daemon blocks joining against REST APIs/Postgres/CSV; `context-mode` / local CSV/JSONL export strictly beat a siloed query engine. |
| **Day-100 standalone YAML linter / IDE LSP (`swe-check`, `swe-lsp`)** | Cold-start trap on an unowned format; Playwright's `toMatchAriaSnapshot` + `click({ trial: true })` already covers Page-1 static assertions, while `swe-yield` catches drift live at execution time. |
| **`if`/`then` MCP tool `inputSchema` synthesis (`swe-mold`)** | Rejected with HTTP 400 by OpenAI and ignored by Gemini tool-calling APIs. |

---

## 8. Phased Delivery Plan & Empirical Kill-Criteria

Each slice is gated by a concrete empirical benchmark **before** moving to the next slice. If a gate fails, we reshape or cut rather than accumulating speculative code.

### Slice 1 — Core Wedge (`reconciler` + `flow-runtime`, Target: Weeks 1–2)
- **Deliverables:**
  1. Additive constraint/combobox fields in `semantic-ir`, `backend-trait`, `backend-chromium/src/snapshot.rs` + observational `NetworkActivitySummary` + dynamic document-redirect domain jail.
  2. `crates/reconciler` (`page_converge` + `/tabs/{id}/converge`) with 3-pass fixed-point loop, format-tolerant readback, interactive ARIA comboboxes, abstain-on-ambiguity, and passive auto-save halt.
  3. `crates/flow-runtime` (`flow_capture_start`, `flow_capture_freeze`, `flow_run`, `flow_resume` + REST equivalents) with `swe.lock.json` v1, paused-tab `TrapRegistry`, `detour` vs `harden` resume, and `/takeover/{token}` integration.
  4. Four new deterministic real-JS eval apps in `evals/apps/`:
     - `conditional_billing.html` (country → state reset + plan → tax-ID reveal + formatted currency/phone readback + ARIA combobox)
     - `modal_drift.html` (random promo banner occlusion + renamed CTA button + dynamic row table for `detour` vs `harden` testing)
     - `autosave_settings.html` (inline PATCH auto-save vs. baseline GraphQL POST read hydration)
     - `paginated_records.html` (bounded `repeat_bounded` loop with cycle detection & duplicate-row guard)
- **Go / No-Go Gate (Must Pass Before Slice 2):**
  - **Gate 1A (`converge`):** Across 10–15 real-world conditional SaaS billing/filter forms + `conditional_billing.html`, `converge` resolves **≥60%** of target fields in 1 call with **0 silent mis-fills** and **0 false clobber-retry loops**. *(If abstention exceeds 40% due to custom non-ARIA widgets, demote `converge` to explicit-hint batch mode and focus Slice 1 strictly on `swe.lock.json` + `yield`/`resume`.)*
  - **Gate 1B (`yield`/`resume`):** Across 20 repeat runs on 3 real live portals (plus injected banner and renamed-button drift), locked flows achieve **≥60% zero-token full completion**, **100% clean `detour` recovery** without lockfile corruption, and **100% zero-token Run N+1** after `harden=true`. *(If live SaaS noise triggers interrupts on >40% of runs despite parameterized row locators and detours, tighten landmark/row matching before shipping.)*

### Slice 2 — Navigation Memory (`atlas`, Target: Week 3)
- **Deliverables:** `crates/atlas`, `.sweatlas.json`, `page_warp`, `atlas_seed` (`<nav>` + `/takeover` seeding), strict `mode_prefix` pinning, `warp` opcode inside `swe.lock.json`.
- **Go / No-Go Gate:** Across 5 real authenticated dashboards, ≥80% top-1 or top-3 recall with **0 cross-environment (`/test/` vs live) or slug-collision misjumps**.

### Slice 3 — Blind Data Plane (`handle-vault`, Target: Week 4)
- **Deliverables:** `crates/handle-vault`, `handle_capture`, formatter pipeline, `allow_egress_origins` enforcement, 1-row canary loop in `flow-runtime`, `RedactionSet` echo scrubbing on `SemanticFrame`/`SemanticDiff`/`shorthand`, and `surgical_peek` bounding-box tainting.
- **Go / No-Go Gate:** On `cross_tab_invoice.html` + 2 real multi-step portal transfers, 0 raw vaulted bytes or format derivatives appear in returned `SWE1` frames/diffs or untainted peeks, and 1-row canary catches schema mismatches before row 2 executes.

---

## 9. Open Risks & Pressure Points (For Adversarial Review)

The following six unresolved tensions are intentionally surfaced here for critical review prior to writing Slice 1 code:

1. **The "30-Line Script" Substitution Threat:** When a developer uses Claude Code or Cursor over MCP, why will they freeze a `swe.lock.json` coroutine instead of asking Claude Code to explore once via `swe` and write a plain 30-line Python/Playwright script with real conditionals, error handling, and git review? Where specifically does `swe.lock.json` + paused-tab `yield`/`resume` decisively win—and where does it lose?
2. **Real-World `converge` Widget Ceiling:** Modern SaaS billing and ERP forms heavily use React-Select, Radix/MUI portaled comboboxes, Stripe cross-origin payment iframes, masked date inputs, and custom `div` toggle groups. Will strict abstain-on-ambiguity keep `converge` useful (>60% field convergence), or will it abstain so often that agents fall back to turn-by-turn clicks?
3. **MCP Tool-Surface Discipline & Ruff/uv Entry Ergonomics:** `swe mcp` already exposes 15 tools; adding `page_converge`, `flow_capture_start`, `flow_capture_freeze`, `flow_run`, `flow_resume`, `page_warp`, `atlas_seed`, and `handle_capture` pushes it to ~23 tools (plus optional auto-exposed locked skills). Can this surface be collapsed further without sacrificing clarity, so a new user gets an immediate 60-second "aha" moment?
4. **Live-Tab Statefulness vs. Stateless MCP Clients:** `flow_resume(trap_id, ...)` assumes the live tab stays parked in `TabManager` across turns. How should it degrade under serverless/multi-worker deployments, client restarts, session timeouts, or an LLM calling `page_act` manually on a yielded tab instead of `flow_resume`?
5. **Dynamic Row & Entity Drift in `swe.lock.json`:** Lifting Run 1's trace into `guarded_row_click` (`contains: "{{invoice_id}}"`) and `pre_commit_readback` must handle asynchronous search debouncing, sorted/paginated tables where row 1 changes, and partial matches (`INV-10` matching `INV-100`). Is exact substring + word-boundary matching enough, or is there a cleaner structural predicate?
6. **Slice Ordering & Scope Creep:** Is building both `reconciler` (`converge`) AND `flow-runtime` (`swe.lock.json` + `yield`/`resume`) together in Slice 1 still too much surface for a 2-week solo milestone—or are they genuinely load-bearing for each other?
