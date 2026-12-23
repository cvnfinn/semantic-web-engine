# Semantic Web Engine v0.2 Blueprint: Controls Addressed by Name

> **Status:** 2026-12-23. Everything in §3.1, §4 and §5 is built. The spike for saved tasks (`run`, §4.2) **did not pass** on 2026-12-21 (§8.1), and `run` was not to be built on that evidence. The maintainer decided to build it all the same. The faults that the spike found are fixed, but the gates of §8 that need real portals, other tools or other people **have not been run** (§8.5). Where the code differs from the design, §8.5 says so. The rest of this document is the design as it stood.
> **Target Repository:** [`cvnfinn/semantic-web-engine`](https://github.com/cvnfinn/semantic-web-engine)
> **Related Docs:** [`docs/ARCHITECTURE.md`](./ARCHITECTURE.md) · [`evals/RESULTS.md`](../evals/RESULTS.md) · [`benchmarks/RESULTS.md`](../benchmarks/RESULTS.md)

---

## 1. Thesis

`semantic-web-engine` **v0.1.0** covers observation and safety: zero-JS Chromium CDP extraction (`DOMSnapshot.captureSnapshot` + `Accessibility.getFullAXTree`), 2D occlusion culling, CSS prompt-injection hygiene, settled diffs, action batches that stop on popups (`execute_batch`), lean asset loading with `surgical_peek`, and `/takeover/{token}` human handoff.

**The base of v0.2: `page_act` finds a control by what it says, and checks that again right before the click (§4.1).**

On top of it, `run` is to finish a half-done task without repeating any of it:

- A task the agent performed once is saved and replayed with no model calls.
- When a step breaks, `swe` reports which step, whether its input was already sent, and which steps are done.
- The calling agent fixes that step in the open tab, and the remaining steps run.
- The fix is a one-step change to a JSON file that can be committed.

**Target workload:** a repeated multi-step change in a third-party portal with no API, where an earlier step cannot be repeated and an approval or MFA step may interrupt the run.

### What Others Do When a Saved Task Breaks (checked 2026-12-21)

| Tool | Behaviour today |
| :--- | :--- |
| **`vercel-labs/agent-browser`** (56.7k★, v0.45.1) | Flows replay the site's JSON requests first and UI commands last. On failure the tab stays open and the docs tell the agent to finish by hand and save again. No resume from a step. |
| **`microsoft/playwright-mcp`** | The test runner pauses on failure but cannot resume. An agent can hand-write the remaining lines with `browser_run_code_unsafe`, which runs arbitrary code and saves nothing. |
| **`chrome-devtools-mcp`** | Single-pass `fill_form`. No saved replay in its tool list. |
| **`browserbase/stagehand`** | v4 removed the local cache in favour of a hosted one. v3 still replays from a local cache and heals with its own model. |
| **`browser-use`** 1.0 | Removed history replay. The separate `workflow-use` project has a no-AI replay mode. |
| **`Skyvern`** | Its MCP primitives use no Skyvern LLM and turn caller actions into Playwright code, in cloud sessions only. |
| **`unbrowse-ai/unbrowse`** | Replays API requests, not UI steps, and re-learns a broken route itself. |
| **`relaywright`** (0★) | Closest match. Over MCP it replays, stops, patches one step's target, continues, and saves a new version. It repairs only targets it cannot find. No tracking of whether a click was already sent was found. |

None of this is hard to copy. The bet is fewer wrong or repeated actions, plus distribution.

### Hard Non-Negotiable Constraints

Every architectural decision in this blueprint obeys seven hard engineering guardrails derived from prior-art analysis and CDP protocol constraints:

1. **Zero mandatory paid LLM APIs inside `swe`:** All local execution and matching run deterministically in Rust for free; reasoning on drift is left to the calling MCP client (or a `/takeover` human).
2. **Zero JavaScript injected into web pages:** All extraction, constraint reading, and input dispatch continue using native Blink CDP (`DOMSnapshot`, `Accessibility`, `Input`, `Network`, `Fetch`).
3. **No blanket non-GET / WebSocket write-fencing on live SPAs:** Modern SPAs (GraphQL, Salesforce Aura, Linear, Next.js Server Actions, OAuth refresh, coupon/tax calculators) routinely issue `POST` requests for read-only views and hydration. Any network telemetry is **observational**. Commit steps are gated before the click, and no request is aborted for being non-GET.
4. **No shadow-tab cookie+`localStorage` cloning of live modals/wizards:** CDP cannot clone V8/React JS heap, drops `sessionStorage`/`IndexedDB`, and risks invalidating single-use CSRF or rotating OAuth refresh tokens.
5. **No live `Fetch.requestPaused` parking across LLM/human think turns:** Holding live HTTP requests paused trips 10–30s client fetch timeouts and breaks multi-request submits; all approval and stop pauses happen **between actions while the page is idle**.
6. **No "no-BAA HIPAA compliance" claims:** Secret parameters and echo masking reduce what the model sees. They are never a legal substitute for BAA/ZDR/VPC controls.
7. **No Day-100 cold-start YAML authoring wall:** A saved flow is written from actions the agent already performed. Users never have to hand-write one.

---

## 2. Architecture

No new crates. `run` lives in `daemon`. The search for a named control is in `extractor`; the op, the retries and the approval text are in `action-policy`; the check right before the input is in `backend-chromium`.

```mermaid
flowchart TB
    Client["MCP client / SDK / CLI"] --> MCP["crates/daemon: McpServer (6 default tools)"]
    MCP --> Run["crates/daemon: run (save, replay, resume)"]
    MCP --> Batch["crates/action-policy: execute_batch (label targets, row rule, policy)"]
    Run --> Batch
    Run <--> Session["TabSession: recent actions + last_run"]
    Run <--> File[".swe/flows/NAME.json"]
    Batch --> Core["extractor + diff-engine + shorthand + semantic-ir"]
    Core --> Backend["backend-chromium (zero-JS CDP) / harness / servo"]
    MCP --> Takeover["/takeover/{token}: handoff and approval"]
```

| Crate | Change |
| :--- | :--- |
| `action-policy` | `target` on ops, scrolling to the match, finding it again when the page changes (built). `dialog` and `expect` fields |
| `backend-chromium` | The check before and after an op, exact select (built). Dialog text and accept, option rows and current value, unparsed background colours |
| `extractor` | Match counting on the raw layout, whole-cell row rule (built). `listbox` as a container, `option` as a clickable item |
| `daemon` | `run`, recent actions per tab, `last_run`, idle close, approve button on the takeover page |
| `cli` | `--tools all`, `--policy <file>` |

---

## 3. Prerequisites in v0.1.0

### 3.1 Faults on the Replay Path

Each was reproduced on the v0.1.0 binary unless marked *read*.

| Fault | Where | Fix |
| :--- | :--- | :--- |
| When no option matches exactly, `select` takes the first substring hit and reports success ("US" chose Australia) | `backend-chromium/src/input.rs:287` | Built: only a whole text or value counts |
| `confirm()` is auto-dismissed and the click is reported as done | `backend-chromium/src/cdp.rs:637` | Clear the message before each op, stop with the text if one appears, and accept only when the step's `dialog` text matches |
| ARIA popups expose no clickable options and no current value (Radix, react-select, MUI Select, AntD) | `extractor/src/lib.rs:1137`, `backend-chromium/src/snapshot.rs:941` | `listbox` becomes a container, `option` a clickable item, and the value is read for `combobox`. Retest all four; AntD may still fail |
| Light text on an `oklch()` or `lab()` background loses its label | `backend-chromium/src/snapshot.rs:1930` | Skip the contrast check when the background cannot be parsed |
| `fill`, `select` and `check` never wait for the page | `backend-chromium/src/lib.rs:639` | Built: a named op waits up to 0.6 s for its control. Each step waits for its own `expect` (§4.2) |
| If a page navigates before a response body is read, the in-flight counter never returns to 0. That click waits 10 s and later clicks on the tab wait 3 s, or 10 s if they navigate | `backend-chromium/src/cdp.rs:708`, `lib.rs:384` | Drop the old document's requests from the counter when the main frame navigates |
| The approval token is returned to the agent, which also has `policy_approve` (*read*) | `action-policy/src/lib.rs:417`, `daemon/src/mcp.rs:671` | §4.3 |

### 3.2 Network Telemetry (deferred)

`NetworkActivitySummary` is not needed by `run`. Revisit it with `fill_form` (§4.4).

### 3.3 Domain Check

`execute_batch` already checks the current URL against the policy before every step. `run` sets the allowed domain from the saved flow's `origin`, so a redirected tab stops at the next step. Blocking the redirect itself is a later change.

### 3.4 Release

There is no install path today: the v0.1.0 release run was cancelled, the npm package does not exist, and `release.yml` has no npm step. The launcher also asks for a Windows build that `release.yml` never makes; add it or drop it.

---

## 4. Slice 1: `run`

### 4.1 Ops Addressed by Label

Built in `page_act`, HTTP, MCP and both SDKs. A numeric `id` stays valid.

```json
{ "op": "click",
  "target": { "role": "button", "label": "Issue credit", "row": { "Invoice": "INV-10" } } }
```

`dialog` is a field of every op. `commit` and `expect` are fields of the steps in a flow file.

- **Matching:** role and whole label, ignoring case and spaces. Matches are counted in the raw layout, including what is scrolled out of view. Zero or several matches stop the batch and return up to 8 possible targets, the closest first. `under` names the last heading before the control, or the next one if the control comes before the title of its own card. Rows that a long list has not drawn yet cannot be counted.
- **Rows:** `row` gives column header and whole cell text, so `INV-10` never matches `INV-100`. Case counts in the cell text. An empty cell is `""`, and a column without a header is `"1"`, `"2"` and so on. `{}` is a control outside table rows. Exactly one row of the table must fit, also if the other fitting row has no such control.
- **Before acting:** scroll to the control, find it again, then focus it or move the mouse to it. Act only if the click or the keys go to that control and the control, its cells and its heading still say the same. Otherwise find it again, for up to 0.6 s. A click reads the texts once more while the mouse is down, and if they changed, lets go outside the page. If the page took the control out by then, Chrome sends no click, and the step stops and says so. All of it is one engine request. When these were separate requests, a table that redrew in between made the spike write to the wrong record (§8.1).
- **After acting:** `fill`, `select` and `check` read the control and stop if it does not hold what was asked. `select` and `check` give the page half a second for that. A field may add signs, a unit or zeros in front, but `1250` is not `12.50`. In doubt the op stops.
- **What is left:** a short gap between the last read and the key or the release of the mouse. In the redraw test of §8.1 no write went to the wrong record in 900 runs with one tab at a time, and 17 in 1,800 with six tabs at once. A page that already acts when the mouse goes down does so before the second read.
- **Approvals:** an approval names the whole row and heading, and all of that is read again before the op. If other cells of the row keep changing, use `id`. A step that is refused before it acts does not use the approval up.
- **Schema:** `page_act` declares every op and field.

### 4.2 `run`

| Call | Effect |
| :--- | :--- |
| `run(save, from, to, params)` | Writes `.swe/flows/NAME.json` from the tab's recent actions and returns the numbered steps with their `commit` marks |
| `run(name, args)` | Replays. Returns `done`, or a stop |
| `run(run_id, from, patch?)` | Continues a stopped run on the same tab |

A stop looks like this:

```json
{ "stopped_at": 4, "of": 6, "run_id": "r_1", "step_state": "not_sent",
  "reason": "no button \"Submit\"", "candidates": ["Send for approval"], "done": [1, 2, 3] }
```

**Saving**
- Every typed value becomes a parameter. Password, one-time-code and card fields are never stored and are marked `secret`.
- Every click is a `commit` unless it is a link, tab or menu item, or the file says `repeatable: true`.
- A `commit` with no visible result cannot be saved, and two parameters may not share a value, because the file could not tell them apart.
- `expect` is text still on the page once it stops changing. The first new text can be a progress label such as "Submitting".
- A step may be marked `optional` (dismiss a banner if there is one) and may set its own wait. Without these, half of the spike's repairs could not be saved.
- Password fields are recognised by their type as well as their label.
- A takeover inside the saved range becomes an explicit `handoff` step.
- The origin and path prefix stay literal, so `/test/` can never become a parameter.

**Running**
- `step_state` is `not_sent` or `sent_unconfirmed`. It is `not_sent` only when nothing was dispatched to the page.
- Each step waits for its own `expect`, which must equal a whole piece of page text. In the spike, looking for the words "Verification" anywhere was satisfied by a button "Go to verification".
- Every stop lists the visible controls. A banner can hide the next page's heading, so a click that worked looks unconfirmed.
- For a `commit` step, `expect` must be false before the click; otherwise an old "Submitted" message would confirm a click that did nothing.
- `sent_unconfirmed` is written to disk just before a `commit` is sent, so a crash cannot lead to a second send.
- Before a `commit`, every field filled since the last one is read again, because a page can reset a field after it was filled.
- `pre_commit_readback` lists values that must be visible as whole words before a `commit` step. It includes the amount as typed, not only the record id. Units are never converted.

**Continuing**
- `last_run` on the tab holds `run_id`, file hash, args hash, document id, next step and `step_state`. A mismatch in any of the first four refuses the call with the reason.
- `not_sent`: run the step, with the patch if given.
- `sent_unconfirmed`: check `expect` first. If it now holds, the step is done and the run moves on. If it does not and the step is a `commit`, refuse to send it again; only a human handoff can clear it.
- Only one caller can continue a run at a time.
- `from` may skip a step only when that step's `expect` holds now and did not hold when the run stopped.
- For a banner, dismiss it with `page_act`, then continue without a patch.
- A patch may change only `target` and `expect`, and is written to the file only after the patched step's `expect` is seen. Values copied from the stop keep their `{{name}}`.

**Losing the tab**
- A closed, hibernated or crashed tab, or a client restart, returns `tab_lost` with the completed steps. A restart from step 1 is refused if any `commit` was sent, including one whose result was never seen.
- Idle stopped tabs close after 15 minutes.
- Serverless or multi-worker setups are unsupported unless every worker reaches the same daemon.

### 4.3 Tools and Approval

- **Default tools:** `tab_open`, `page_snapshot`, `page_act`, `run`, `takeover_start`, `tab_close`. The rest need `--tools all`.
- `policy_approve` and `policy_configure` leave MCP. Policy loads from a file at startup, and the takeover page gets approve and deny buttons that show the exact action.
- Payment and deletion gates must also cover `click_at` and Enter, which skip them today.
- This prevents mistakes. It does not stop an agent that has a shell.

### 4.4 After Slice 1: `fill_form`

`converge` becomes a `fill_form` op inside `page_act`, in weeks 3–4. It keeps exact binding, format-tolerant readback, refusal on ambiguity, and never submitting. It drops the fuzzy match and the autosave stop. It never fills cross-origin payment frames; it returns `blocked_frame` and offers takeover.

---

## 5. URL Templates

Saved flows may use a parameter in a URL path segment or query value, for example `/invoices/{{invoice}}`. Nothing else from the atlas design is kept (§7).

---

## 6. Secret Parameters

- `secret` parameters are read from the environment by name. The value is never returned to the agent or written to a flow file.
- Exact echoes of values with 6 or more characters are masked in page output. Shorter values are not masked, because replacing "CA" or "1" corrupts unrelated text.
- **Limit:** masking does nothing for personal data the server sends that was never a secret parameter, and it misses partial echoes such as "ending 4567".
- The full vault is deferred until 3 named users bring a real cross-portal transfer.

---

## 7. Deliberate Cuts & Non-Goals (Lessons Kept From Prior Critique)

| Cut Candidate | Why It Is Explicitly Excluded From v0.2 |
| :--- | :--- |
| **Active cookie-cloned shadow probing (`swe-tomograph` active half)** | Cloning live authenticated SPAs into shadow contexts breaks on modal-only forms and POST GraphQL/RPC reads; zero-click `DOMSnapshot`/AX extraction reads static constraints without touching the page. |
| **Zero-Chrome JS-less `.swetwin` / `swe-sim` / `swe-distill`** | Real React/Vue/Next.js widgets (`fill`/`select`/`check`/comboboxes) do not commute without JS execution; cutting Chrome saves ~1–2s against 30–60s LLM latency while causing off-policy false failures. `swe`'s warm Docker Chromium + HAR/staging fixtures remain the sound CI path. |
| **Vanilla `reqwest` HTTP pagination JIT** | `unbrowse-ai/unbrowse` already ships local Rust + Chrome-shaped BoringSSL API capture/replay; vanilla `reqwest` trips WAF JA3/JA4 checks and cannot teleport a frozen Chromium cursor tab mid-loop. |
| **SIMT 50-tab live stall clustering (`swe-simt`)** | 50 concurrent authenticated tabs on one origin hit 429/WAF bans, over-merged diff hashes risk destructive broadcasts, and fixing the saved flow once covers every later run. |
| **Embedded SQLite `$t1` table silo (`swe-pipe` SQLite variant)** | Trapping scraped tables inside the browser daemon blocks joining against REST APIs/Postgres/CSV; `context-mode` / local CSV/JSONL export strictly beat a siloed query engine. |
| **Day-100 standalone YAML linter / IDE LSP (`swe-check`, `swe-lsp`)** | Cold-start trap on an unowned format; Playwright's `toMatchAriaSnapshot` + `click({ trial: true })` already covers Page-1 static assertions, while `run` reports drift at execution time. |
| **`if`/`then` MCP tool `inputSchema` synthesis (`swe-mold`)** | Rejected with HTTP 400 by OpenAI and ignored by Gemini tool-calling APIs. |
| **`crates/atlas`, `page_warp`, `atlas_seed`** | URL templates and per-site route memory already ship in `unbrowse` and `faster-browser-agent`. The "varies across ≥2 values" rule turns `/settings/profile` and `/settings/billing` into `/settings/{x}`, and account or tenant may live in a cookie that prefix pinning cannot see. Revive only if ≥30% of steps in 50 real recordings are navigation a template would skip. |
| **`crates/handle-vault`, `handle_capture`, `$row` loops** | Deferred, see §6. |
| **`crates/reconciler`, `crates/flow-runtime` as crates** | The work fits in `action-policy` and `daemon`. |
| **`trap_id` registry, `detour` and `harden` modes** | Replaced by one `last_run` record per tab and an optional `patch` (§4.2). |
| **`repeat_bounded`, `--expose-locks`, `--auto-capture`** | Loops belong in the caller. Changing `tools/list` mid-session confuses clients. Saving after the fact needs no capture mode. |
| **0.85/0.20 fuzzy label match** | A near match is a wrong match on a page with two similar buttons. Exactly one match, or stop. |
| **`halt_on_autosave: true` by default** | Stopping on any unlisted `POST` conflicts with constraint 3. Report the request instead. |

---

## 8. Gates and Plan

### 8.1 Spike (48 hours, before any Rust)

Python over the existing HTTP daemon. Code: [`evals/resume_spike/`](../evals/resume_spike/).

- **Cases:** 4 local flows × 6 page changes (renamed button, banner, reordered rows, 3 s delay, duplicate label below the fold, click sent but result slow), 3 runs each.
- **Live:** 3 logged-in portals, 10 unchanged runs each.
- **Left out:** `confirm()` and whole-cell rows, which need Rust.
- **Compared with:** `agent-browser batch --bail`, Playwright MCP and relaywright, on the same model.

| Measure | Pass | If it fails |
| :--- | :--- | :--- |
| Wrong clicks, wrong values, repeated side effects | 0 | Stop and redesign |
| Changed-page cases finished with ≤2 agent calls after the stop | ≥20 of 24 | Fix matching and rerun once |
| Unchanged live runs with no model calls | ≥27 of 30 | Do not build `run` |
| Model output tokens per repair vs `batch --bail` | ≤50% | Ship label-addressed `page_act` only |
| Next 5 replays after a fix | 5 of 5 | Do not save patches |
| Cases finished vs relaywright | ≥4 more, or fewer repeats | Contribute there instead |

Zero errors in 24 distinct cases bounds the error rate at about 12%. It is a stop signal, not proof.

**Result, 2026-12-21** ([details](../evals/resume_spike/README.md)):

| Measure | Result | |
| :--- | :--- | :--- |
| Wrong clicks, wrong values, repeated side effects | 0 in the 24 cases. When a table redrew within 150 ms of typing, the first write went to the wrong record in 22 of 200 runs | Fail |
| Changed-page cases finished with ≤2 agent calls | 24 of 24, of which 8 never stopped | Pass |
| Unchanged live runs | Not run | Open |
| Model output tokens per repair | 69% of `batch --bail` (95% range 45–95%, 10 cases) | Fail |
| Next 5 replays after a fix | Renamed and duplicate buttons 8 of 8 cases; banner and slow result 0 of 8 | Fail |
| Cases finished vs relaywright | Not run | Open |

- The same redraw makes agent-browser (31 of 200) and Playwright (54 of 200) write to the wrong record too.
- With Playwright, the same model finished all 16 stopped tasks with no wrong write, and every file it repaired then ran without help. `run` finished 16 as well, but only 8 of its files did.
- By the table above, what remains is label-addressed `page_act` (§4.1) with find, check and click in one engine request. It is built. On 2026-12-22, with six tabs at once as in the runs above, its first write went to the wrong record in 17 of 1,800 runs (0.9%), and 48 stopped without a write. With one tab at a time: 0 of 900, and 1 stopped.

### 8.2 Slice 1 (14 days solo)

Written before the spike. Days 6–7 are done, and the exact `select` of days 3–5. Days 8–10 (`run`) do not start on its result.

| Days | Work |
| :--- | :--- |
| 1–2 | Finish the release and publish to npm |
| 3–5 | §3.1 fixes |
| 6–7 | §4.1 label ops, row rule, typed schema |
| 8–10 | §4.2 `run` |
| 11 | §4.3 approval out of MCP, approve button |
| 12 | Port the spike's cases into `evals/`, demo page |
| 13–14 | Unassigned |

**Gate:** on 3 logged-in portals over 5 separate days, 0 repeated side effects, 0 wrong targets, and ≥85% of unchanged runs finish without a model.

### 8.3 `fill_form` (weeks 3–4)

**Gate:** 0 wrong values and ≥85% of native controls set correctly across 12 real forms. Otherwise drop it.

### 8.4 Demand

5 outside developers bring their own task. If fewer than 2 rerun it unprompted a week later, stop investing in flows.

---

### 8.5 As Built (2026-12-23)

**Measured** with `evals/run_flows.py` (4 local flows, 6 page changes and none, fixed repair rules, no model), `evals/fill_form_real.py`, and `evals/real_forms_and_widgets.py` (live public websites in Chromium):

| Measure | Result |
| :--- | :--- |
| Runs that left exactly the expected writes (`evals/run_flows.py`) | 56 of 56, half of them after a repair without further help (independently re-verified 56 of 56) |
| Table redraws 0–149 ms after typing (`evals/run_flows.py --race`) | Initial run: 196 of 200 finished, 4 stopped without writing, 0 wrong or repeated. Re-runs: 195 of 200 finished, 5 stopped mid-click without writing (0 wrong); and 195 of 200 finished, 4 stopped mid-click, 1 wrong intermediate draft caught before final commit by `readback` (0 wrong commits). Six runs at once. 200 runs cannot rule out an error rate of about 1%, and `page_act` alone had 0.9% in 1,800 runs (§8.1) |
| §8.3 `fill_form` gate on 12 heavy public forms (`evals/fill_form_real.py`) | **Pass:** 12 distinct public domains (GitHub Advanced Search, arXiv, Internet Archive, Open Library, Mozilla Bugzilla multi-select, Bootstrap 5.3 Checkout, USWDS Address, httpbin, Selenium, W3C Survey, Pico CSS, Bulma), **101 of 107** supported native controls (94.4%, gate ≥85%; 101/101 uniquely addressable; 6 unaddressable due to duplicate/unlinked labels on Internet Archive and Bulma), **0** wrong values, **8 of 8** atomic refusal checks passed (disabled, readonly, time, date, file, color, range, duplicate placeholder); timed promo overlay on Bulma caught cleanly via `occluded_by` |
| §8.3 `fill_form` gate on 13 real forms (`evals/real_forms_and_widgets.py`) | **Pass:** 13 of 13 live public forms (httpbin, Selenium, EvilTester, HerokuApp, MDN, Bootstrap 5 Overview/Validation/Layout, React Hook Form, Mantine, Material UI TextField, ExpandTesting, W3C ARIA switches), **55 of 55** controls (100.0%) verified on independent post-fill scrolled readback, **0** wrong values, atomic refusal on disabled field verified |
| Real published component libraries (`evals/real_forms_and_widgets.py`) | **4 of 5 passed** (`page_act` open + pick + readback): **Radix UI Select** (`pointerdown` open/pick works cleanly with the mouse-down guard), **Material UI Select**, **react-select** (selected value renders in sibling `txt` while hidden combobox stays `val=""`), and **W3C APG select-only combobox**. **Ant Design v6** virtualized `<Select>` failed: trigger opens cleanly, but visible popup items render as plain `<div>`s with only `aria-disabled` and CSS classes (`role="option"` lives on a separate hidden screen-reader list), so options extract as `txt` instead of clickable `menu_item` |

**Different from the design above**
- `expect` may already be on the page if the step is in a table row, because another row can have the same status. Then it has to be there once more than before.
- A secret is read from `SWE_SECRET_<SITE>_<NAME>`. The page chooses the label of a field, so without the site one site could ask for the password of another. A secret is typed only on the exact origin of the flow, and a `patch` cannot move it.
- Values shorter than 3 characters are not used to find a row or as `readback`, unless they are the whole text. They are on too many pages by chance.
- Two runs with the same args cannot be open at once in one daemon. Two daemons that share a data directory only see what the other one has already sent.
- The buttons of the takeover page need a key that is only in the page, and `swe` does not open that page in its own tabs.
- `swe daemon` keeps its policy routes. Whoever has the bearer token can approve.
- `fill_form` leaves out dates, files and custom lists.

**Not run**
- §8.1: 3 logged-in portals, relaywright, model tokens per repair with the finished `run`.
- §8.2 gate: 5 separate days on real portals.
- §8.4: 5 outside developers.
- §3.4: nothing is published to npm. The release job needs the secret `NPM_TOKEN`.

---

## 9. Open Risks

1. **The 30-line script.** `run` loses to a script for sites with an API (including Stripe refunds), CI on your own app, branching on row data, bulk exports, and one-offs. It should win when an earlier step cannot be repeated, when approval or MFA interrupts, or when several agents share a fix.
2. **Copying.** agent-browser changes its flow code weekly, and an open pull request there adds automatic recording. Adding resume looks like a few hundred lines for them (estimate).
3. **Custom widgets.** Tested live against 5 published libraries (`evals/real_forms_and_widgets.py`): Radix UI, Material UI, react-select, and W3C APG combobox pass; **Ant Design v6** virtualized `<Select>` still fails because its visible popup items carry no ARIA `option` role (`role="option"` is placed on a separate hidden screen-reader list), and `react-select` keeps its combobox `val=""` while displaying the chosen option in sibling text.
4. **Repeated labels.** `under` depends on headings. Pages without them will stop more often.
5. **Not tested yet:** logged-in portals, real payment frames, and approvals by a person on the takeover page.
