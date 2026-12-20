## Summary

- What changed and why?

## Related Issues

- Closes #

## Verification Checklist

- [ ] `cargo fmt --all -- --check` passes
- [ ] `cargo clippy --workspace --all-targets --all-features -- -D warnings` passes
- [ ] `RUSTFLAGS="-D warnings" cargo test --workspace --all-targets --all-features` passes
- [ ] Zero JavaScript injected into untrusted pages in `crates/backend-chromium`
- [ ] Regression tests added for new behavior or bug fixes
- [ ] Docs / `CHANGELOG.md` updated if user-facing behavior changed
