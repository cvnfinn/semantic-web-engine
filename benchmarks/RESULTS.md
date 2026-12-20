# Semantic Web Engine — Phase 1 Benchmark Results

Token counts measured with real BPE tokenizers (`tiktoken-rs`: `o200k_base` & `cl100k_base`). Screenshot baseline uses standard 1280×800 high-detail tile formula (1,105 tokens).

| Workload | Raw HTML (o200k) | Cleaned HTML (o200k) | Full AXTree JSON (o200k) | Screenshot Est. | **Shorthand (o200k)** | **Settled Diff (o200k)** | **vs Raw HTML** | **vs AXTree** | **Binary IR (B)** | **Extract p50 / p95** |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| E-Commerce Checkout | 4207 | 3439 | 21707 | 1105 | **355** | **133** | **-91.6%** | **-98.4%** | 4115 B | 0.02 / 0.03 ms |
| GitHub Pull Request | 3968 | 3405 | 23977 | 1105 | **757** | **106** | **-80.9%** | **-96.8%** | 9135 B | 0.05 / 0.05 ms |
| SaaS Analytics Dashboard | 2838 | 2259 | 20806 | 1105 | **685** | **33** | **-75.9%** | **-96.7%** | 8952 B | 0.04 / 0.05 ms |
| Flight Booking Search | 2432 | 1968 | 13015 | 1105 | **680** | **44** | **-72.0%** | **-94.8%** | 8332 B | 0.04 / 0.04 ms |
| Production SPA Console | 40099 | 29381 | 90588 | 1105 | **810** | **136** | **-98.0%** | **-99.1%** | 11162 B | 0.34 / 0.38 ms |

- **100 Concurrent Live Tabs**: opened + laid out + extracted in **154.5 ms** total (**1.54 ms/tab** average).
- **100-Tab Process RSS Memory**: **+46.6 MB** delta (**477 KB/tab**), **131.4 MB** total process RSS.
