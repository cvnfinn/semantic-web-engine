# `@semantic-web-engine/mcp`

Zero-compile Node MCP launcher for [**Semantic Web Engine**](https://github.com/cvnfinn/semantic-web-engine).

- Auto-detects locally installed Chrome / Brave / Chromium / Edge (zero 150 MB browser download on developer laptops, isolated profiles that never touch personal tabs).
- Resolves a local `swe` build (`target/release/swe`), `$PATH`, or downloads the matching signed GitHub Release binary from `https://github.com/cvnfinn/semantic-web-engine/releases` with SHA-256 verification.
- Exposes all 15 Semantic Web Engine MCP tools over stdio (`tab_open`, `page_snapshot`, `page_act`, `page_peek`, `takeover_start`, `takeover_end`, etc.) and automatically binds a loopback server for interactive Live Human Takeover (`/takeover/{token}`).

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
- `--data-dir ~/.swe-data` — persist saved login profiles and per-site settings
- `--backend auto|chromium|harness` — select backend routing mode (default: `auto`)
- `--setup` — run `swe setup` to install pinned Chrome-for-Testing on headless servers/CI
