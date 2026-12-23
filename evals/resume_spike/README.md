# Spike: continue a saved task from the step that broke

Prototype of `run` ([blueprint §4.2](../../docs/V02_BLUEPRINT.md)) in Python over the v0.1.0 HTTP daemon. Run on 2026-12-21, macOS, model Claude Opus 5.6.

**Result: it did not pass.** It wrote to the wrong record when a table redrew just before a click, and it saved too few tokens.

```bash
cargo build --release
python3 evals/resume_spike/bench.py           # 84 runs and 10 refusal checks, about 4 minutes, no model
python3 evals/resume_spike/compare.py race    # redraw sweep; needs agent-browser and playwright-cli on PATH
python3 evals/resume_spike/compare.py race page_act    # only `page_act` with controls named by label, at every ms
```

## Page changes (`bench.py`, `results.json`)

4 flows, 3 runs each. The repairs come from fixed rules written for these pages, so this tests the mechanism and not how well a model repairs.

| Page change | Flows finished | Saved file then runs without help |
| :--- | :--- | :--- |
| None, reordered rows, 3 s delay | 12 of 12 | Never stopped |
| Button renamed | 4 of 4 | 4 of 4 |
| Look-alike button | 4 of 4 | 4 of 4 |
| Banner | 4 of 4 | 0 of 4: the format has no optional step |
| Result 8 s late | 4 of 4 | 0 of 4: the format has no longer wait |

No wrong or repeated writes. The table in these runs redraws 650 ms after typing, which is after the click.

## Table redraws just before the click (`compare.py race`)

The page filters its table 0–147 ms after typing and reuses the row elements. No model. Two sweeps of 100 runs per tool.

| Tool | Wrong record, first write | Wrong record, final submit (second sweep only) |
| :--- | :--- | :--- |
| `runner.py` | 22 of 200 | 0 of 100 |
| agent-browser 0.45.1 | 31 of 200 | 12 of 100 |
| playwright-cli 0.1.27 | 54 of 200 | 27 of 100 |
| `page_act` by label, 2026-12-22 | 17 of 1,800 | Not tested: its runs end at the first write |

- `runner.py` stopped before the final submit because the review page did not show the requested record.
- `page_act` was run later, on the v0.2 code: six sweeps of 300 runs, delays of 0–149 ms. 48 runs stopped without a write. In one more sweep, taking turns with the other three tools, it was 3 of 100.
- All of these ran six tabs at once. With one tab at a time, `page_act` made 0 wrong writes in 900 runs and stopped once. The other tools were not run that way.
- The agent-browser and Playwright files, written by hand for this test, have no such check. One could be added to them.

## Repair by a model (`compare.py`, `comparison.json`)

Six agents, 16 tasks per tool on changed pages, the same prompt apart from the tool's commands. agent-browser stopped in 8 of the 16 and pressed a wrong button without stopping in 2 more.

| | `runner.py` | agent-browser `batch --bail` | playwright-cli |
| :--- | :--- | :--- | :--- |
| Tasks with exactly the right writes | 16 of 16 | 14 of 16 | 16 of 16 |
| Saved file then runs without help | 8 of 16 | 16 of 16 | 16 of 16 |
| Median output tokens, all 16 | 604 | 672 | 950 |
| Median output tokens, the 10 where agent-browser also needed a repair | 646 | 937 | |

- On those 10, `runner.py` used 0.69 of agent-browser's tokens (95% range 0.45–0.95). The pass mark was 0.50.
- It also did less work: its agents left the file unchanged in all 8 banner and slow cases.
- agent-browser's two wrong writes came from pressing the first of two buttons with the same name.
- In this comparison agent-browser waited up to 25 s and the others 5 s. `compare.py` now gives all three 5 s; the agents were not run again.
- Tokens were counted from the agents' transcripts, without their final reports. `compare.py` does not count them.

The finished `run` is measured by [`evals/run_flows.py`](../run_flows.py), on the same pages.

## Not run

- Logged-in sites.
- relaywright: unreviewed third-party code.
- Playwright MCP: `playwright-cli` was used instead.
- iframes, virtualised tables, approval gates.

Known faults in `runner.py` are listed at the top of the file.
