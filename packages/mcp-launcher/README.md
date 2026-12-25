# `@semantic-web-engine/mcp`

Zero-compile Node MCP launcher for [**Semantic Web Engine**](https://github.com/cvnfinn/semantic-web-engine).

- Auto-detects locally installed Chrome / Brave / Chromium / Edge (zero 150 MB browser download on developer laptops, isolated profiles that never touch personal tabs).
- Resolves a local `swe` build (`target/release/swe`), `$PATH`, or downloads the matching GitHub Release binary from `https://github.com/cvnfinn/semantic-web-engine/releases` with fail-closed SHA-256 verification.
- Runs on macOS and Linux (x64 and arm64), and on Windows inside WSL.
- Offers the MCP tools `tab_open`, `tab_close`, `page_snapshot`, `page_act`, `run` and `takeover_start` over stdio, or all 14 with `--tools all`, and automatically binds a loopback server for interactive Live Human Takeover (`/takeover/{token}`).

## Usage from a Source Checkout

```json
{
  "mcpServers": {
    "semantic-web-engine": {
      "command": "node",
      "args": ["/path/to/semantic-web-engine/packages/mcp-launcher/bin/swe-mcp.mjs"]
    }
  }
}
```

## Usage via `npx` (Once Published to npm)

```json
{
  "mcpServers": {
    "semantic-web-engine": {
      "command": "npx",
      "args": ["-y", "@semantic-web-engine/mcp"]
    }
  }
}
```

### Optional Flags

- `--cdp-url http://127.0.0.1:9222` — attach to an already-running Chrome/Brave instance
- `--chrome-path /path/to/chrome` — use a specific Chromium binary
- `--data-dir <dir>` — override the OS user-private data directory for login profiles, run ledgers, and per-site settings
- `--policy policy.json` — which steps need the approval of a person
- `--flows-dir <dir>` — override where `run` keeps saved tasks (defaults to `<data_dir>/flows`)
- `--backend auto|chromium|harness` — select backend routing mode (default: `auto`)
- `--setup` — run `swe setup` to install latest Stable Chrome-for-Testing on headless servers/CI
