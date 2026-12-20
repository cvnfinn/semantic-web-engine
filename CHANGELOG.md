# Changelog

All notable changes to **Semantic Web Engine** will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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
