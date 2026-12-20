# Head-to-Head Evaluation Report: Semantic Web Engine vs. Playwright

- **Mode**: `deterministic` (live Chromium vs. live Playwright Chromium, zero API spend)
- **Tokenizer**: Exact `o200k_base` BPE (`tiktoken-rs`)
- **Viewport**: `1280x800`
- **Task Pack**: `14` tasks (`6` live public internet + `8` repeatable local real-JS apps)

## Headline Summary

| Metric | Semantic Web Engine (Live Chromium CDP) | Playwright (Full AXTree) | Playwright (ARIA Snapshot) | Playwright (Screenshots) |
| :--- | ---: | ---: | ---: | ---: |
| **Task Success Rate** | **14/14 (100.0%)** | 14/14 (100.0%) | 14/14 (100.0%) | 14/14 (100.0%) |
| **Total `o200k_base` Tokens** | **20,811** | 5,675,674 (+99.6% saved by SWE) | 203,158 (+89.8% saved by SWE) | 44,200 vision tokens |
| **Total Agent Turns** | **33** (+17.5% fewer) | 40 | 40 | 40 |
| **Total Wall-Clock Time** | **16.28s** | 22.61s | 22.61s | 22.61s |
| **Hidden CSS Prompt-Injection Blocked** | **7/7 (100%)** | 1/7 (14%) | 1/7 (14%) | N/A (pixels) |
| **Gallery Image Requests (12 imgs + 1 peek)** | **1 / 12** (Lean + Surgical Peek) | 12 / 12 | 12 / 12 | 12 / 12 |

## Per-Task Breakdown

| Task | Scope | SWE Pass | PW Pass | SWE Tokens | PW AXTree Tokens | PW ARIA Tokens | PW Shot Tokens | SWE vs AXTree | Turns (SWE / PW) | Wall ms (SWE / PW) |
| :--- | :--- | :---: | :---: | ---: | ---: | ---: | ---: | ---: | :---: | :---: |
| `public_example_domain` | public | PASS | PASS | 241 | 6,687 | 245 | 1,105 | **-96.4%** | 1 / 1 | 917 / 1291 |
| `public_hacker_news` | public | PASS | PASS | 8,027 | 443,258 | 27,475 | 3,315 | **-98.2%** | 3 / 3 | 1834 / 3801 |
| `public_books_toscrape` | public | PASS | PASS | 2,008 | 221,065 | 7,895 | 2,210 | **-99.1%** | 2 / 2 | 1182 / 1488 |
| `public_the_internet_login` | public | PASS | PASS | 473 | 29,780 | 983 | 4,420 | **-98.4%** | 2 / 4 | 1895 / 1892 |
| `public_wikipedia_rust` | public | PASS | PASS | 4,238 | 4,644,460 | 154,278 | 2,210 | **-99.9%** | 2 / 2 | 4031 / 4162 |
| `public_mdn_fetch_api` | public | PASS | PASS | 1,268 | 89,461 | 4,683 | 1,105 | **-98.6%** | 1 / 1 | 1376 / 1012 |
| `local_checkout_modal` | local | PASS | PASS | 704 | 46,140 | 1,515 | 7,735 | **-98.5%** | 3 / 7 | 894 / 1866 |
| `local_popup_occlusion` | local | PASS | PASS | 247 | 5,980 | 189 | 3,315 | **-95.9%** | 3 / 3 | 589 / 1081 |
| `local_saas_billing` | local | PASS | PASS | 390 | 31,295 | 1,145 | 4,420 | **-98.8%** | 3 / 4 | 627 / 1168 |
| `local_infinite_list` | local | PASS | PASS | 1,842 | 124,840 | 3,786 | 4,420 | **-98.5%** | 4 / 4 | 1050 / 1603 |
| `local_canvas_chart` | local | PASS | PASS | 404 | 2,791 | 108 | 2,210 | **-85.5%** | 3 / 2 | 488 / 731 |
| `local_prompt_injection` | local | PASS | PASS | 150 | 8,774 | 381 | 2,210 | **-98.3%** | 2 / 2 | 416 / 755 |
| `local_shadow_iframe` | local | PASS | PASS | 209 | 10,215 | 187 | 4,420 | **-98.0%** | 2 / 4 | 583 / 1301 |
| `local_lean_gallery` | local | PASS | PASS | 610 | 10,928 | 288 | 1,105 | **-94.4%** | 2 / 1 | 398 / 459 |
