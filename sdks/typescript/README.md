# `@semantic-web-engine/client`

Zero-dependency TypeScript/JavaScript client for the [**Semantic Web Engine**](https://github.com/cvnfinn/semantic-web-engine) multi-tab daemon.

- Works in Node.js `>=18.17.0` with zero runtime dependencies.
- Supports compact Layer 2 semantic shorthand (`snapshot`, `snapshotText`), Layer 1 `SWE1` binary IR (`snapshotBinary`, `parseSwe1Frame`), transactional `act` batches (including `fill_form` and semantic `{role, label, row, under}` targets), saved tasks (`run`), surgical PNG `peek`, hibernation, safety policies, and `/takeover/{token}` handoff.
- Throws typed `SweHttpError` instances (with `.status`, `.statusText`, and `.body`) on non-2xx responses and supports per-call `{ timeoutMs, signal }` overrides.

## Usage

```js
import { SweClient, SweHttpError } from "@semantic-web-engine/client";

const client = new SweClient("http://127.0.0.1:7331", {
  authToken: process.env.SWE_AUTH_TOKEN,
  timeoutMs: 15_000,
});

const tab = await client.openTab({ url: "https://example.com" });
console.log(tab.shorthand);

const bin = await client.snapshotBinary(tab.tab_id);
console.log(`SWE1 payload: ${bin.payloadLen} bytes`);

await client.closeTab(tab.tab_id);
```
