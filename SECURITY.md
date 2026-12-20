# Security Policy

## Supported Versions

Semantic Web Engine is currently in active pre-1.0 development. Security fixes are applied directly to `main` and released on the latest `0.1.x` tag.

| Version | Supported |
| :--- | :---: |
| `main` / latest `0.1.x` | Yes |
| Older snapshots | No |

## Scope of Security Issues

Because Semantic Web Engine bridges untrusted web pages and AI agents with action capabilities, we treat the following classes of bugs as security vulnerabilities:

- **Prompt-injection hygiene bypasses**: hidden, zero-opacity, tiny-font, camouflaged-contrast, clipped, offscreen, negative `z-index`, or AXTree-leaked text escaping `extractor` into the shorthand stream.
- **Shorthand / protocol spoofing**: untrusted webpage strings injecting fake `@page`, `@diff`, `#id`, or `! occluded:` lines.
- **Scheme / domain / OOPIF policy escapes**: unauthorized access to `file://`, `javascript:`, `data:`, trailing-dot FQDN bypasses, or unguarded actions inside cross-origin iframes.
- **Approval token or auth bypasses**: cross-action approval token reuse, bearer-token validation flaws, or unauthorized access to `/takeover/{token}` sessions.
- **Archive extraction or profile path traversal**: directory escape in `swe setup`, `packages/mcp-launcher`, or named profile storage.

## Reporting a Vulnerability

**Please do not report security vulnerabilities through public GitHub issues.**

Instead, please report them privately using GitHub Security Advisories:

- Open a private advisory at: https://github.com/cvnfinn/semantic-web-engine/security/advisories/new

Please include:
1. A concise description of the vulnerability and its impact.
2. Minimal reproduction HTML, CLI/MCP command, or test case.
3. Any suggested fix or mitigation if you have one.

We aim to acknowledge reports within **72 hours** and coordinate a fix and disclosure timeline with you promptly.
