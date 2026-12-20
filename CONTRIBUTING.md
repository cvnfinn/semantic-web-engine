# Contributing to Semantic Web Engine

Thank you for your interest in contributing! Whether you are fixing a real-world layout edge case, hardening prompt-injection hygiene, adding an eval task, or helping build the Phase 2B paint-free Servo backend, contributions are very welcome.

## Design Invariants

Before opening a PR, please keep these core invariants in mind:

1. **Zero JavaScript injected into untrusted pages**: `crates/backend-chromium` must rely exclusively on native Chrome DevTools Protocol (`DOMSnapshot`, `Accessibility`, `DOM`, `Fetch`, `Input`, `Page`, `Target`) — never `Runtime.evaluate`, `Page.addScriptToEvaluateOnNewDocument`, or `Runtime.callFunctionOn`.
2. **Backend-agnostic core**: All extraction, occlusion culling, hygiene, diffing, shorthand encoding, and safety policy logic belongs behind `backend_trait::EngineBackend` so Phase 2A Chromium, Phase 1 Harness, and Phase 2B Servo share identical behavior.
3. **Strict security boundaries**: Never loosen URL scheme blocking (`file://`, `javascript:`, `data:`), invisible-text hygiene, OOPIF origin propagation, or bound approval tokens.
4. **No compiler or lint warnings**: Every crate must pass `cargo fmt`, `cargo clippy -D warnings`, and `RUSTFLAGS="-D warnings"`.

## Local Development Setup

```bash
git clone https://github.com/cvnfinn/semantic-web-engine.git
cd semantic-web-engine

# Verify local Chromium auto-detection (or install pinned Chrome-for-Testing)
cargo build --release --bin swe
./target/release/swe setup --check-only
```

## Running the Full Verification Suite

Run these checks before opening a pull request:

```bash
# 1. Formatting & Clippy
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings

# 2. All Rust unit, integration, live Chromium CDP, and daemon concurrency tests
RUSTFLAGS="-D warnings" cargo test --workspace --all-targets --all-features

# 3. Python & TypeScript SDK E2E tests
python3 sdks/python/test_sdk.py
node sdks/typescript/test_sdk.mjs

# 4. Head-to-head deterministic evals (if Playwright is installed)
python3 evals/run_eval.py --mode deterministic --category local
```

## Opening a Pull Request

- Keep PRs focused on a single bug fix, feature, or crate boundary.
- Add regression tests for any layout, occlusion, hygiene, CDP, or policy fix (in `crates/extractor`, `crates/backend-harness/tests/`, `crates/backend-chromium/tests/live_chrome.rs`, or `crates/daemon/tests/daemon_integration.rs`).
- Update `README.md`, `docs/ARCHITECTURE.md`, or `CHANGELOG.md` when changing user-facing behavior or CLI/MCP interfaces.

## Licensing

By submitting a contribution, you agree that your work is dual-licensed under the [MIT License](LICENSE-MIT) and the [Apache License, Version 2.0](LICENSE-APACHE), without any additional terms or conditions.
