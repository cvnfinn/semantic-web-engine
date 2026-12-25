import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { parseSwe1Frame, SweClient, SweHttpError } from "./src/index.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..", "..");
const sweBin = path.join(repoRoot, "target", "release", "swe");

function findHandle(shorthand, needle) {
  for (const line of shorthand.split("\n")) {
    for (const seg of line.split("|")) {
      const t = seg.trim();
      if (t.startsWith("#") && t.includes(needle)) {
        return Number.parseInt(t.slice(1).split(/\s+/)[0], 10);
      }
    }
  }
  throw new Error(`handle for ${needle} not found in:\n${shorthand}`);
}

async function main() {
  assert.ok(fs.existsSync(sweBin), `missing binary ${sweBin}`);
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "swe-ts-sdk-"));
  const port = 17332;
  const secret = "ts-sdk-env-bearer-secret-99";
  const proc = spawn(sweBin, ["daemon", "--port", String(port), "--data-dir", tmpDir], {
    stdio: "ignore",
    env: { ...process.env, SWE_AUTH_TOKEN: secret },
  });

  try {
    const unauthClient = new SweClient(`http://127.0.0.1:${port}`);
    const wrongClient = new SweClient(`http://127.0.0.1:${port}`, { authToken: "bad-token" });
    const client = new SweClient(`http://127.0.0.1:${port}`, { authToken: secret });

    // /health MUST remain accessible without bearer token
    let ready = false;
    for (let i = 0; i < 40; i++) {
      try {
        const h = await unauthClient.health();
        if (h.status === "ok") {
          ready = true;
          break;
        }
      } catch {
        await new Promise((r) => setTimeout(r, 50));
      }
    }
    assert.ok(ready, "daemon failed to start");

    // Protected routes MUST return 401 SweHttpError for missing or invalid bearer token
    await assert.rejects(
      () => unauthClient.listTabs(),
      (err) => err instanceof SweHttpError && err.status === 401,
    );
    await assert.rejects(
      () => wrongClient.listTabs(),
      (err) => err instanceof SweHttpError && err.status === 401,
    );

    const snap = await client.openTab({ url: "fixture://saas-dashboard", profile: "ts-test" });
    assert.ok(snap.shorthand.includes("Billing & Usage — MetricFlow"));

    const textSnap = await client.snapshotText(snap.tab_id, { timeoutMs: 5_000 });
    assert.ok(textSnap.includes("Billing & Usage — MetricFlow"));

    const wsUrl = client.wsUrl(snap.tab_id, { binary: true, subscribe: true });
    assert.equal(wsUrl, `ws://127.0.0.1:${port}/ws/${snap.tab_id}?binary=true&subscribe=true`);
    assert.ok(!wsUrl.includes("token="));

    const bin = await client.snapshotBinary(snap.tab_id);
    assert.equal(bin.kind, 1);
    assert.ok(bin.payloadLen > 100);

    const canvasId = findHandle(snap.shorthand, "revenue-chart");
    const png = await client.peek(snap.tab_id, canvasId, 160);
    assert.deepEqual(Array.from(png.slice(0, 8)), [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);

    const selId = findHandle(snap.shorthand, "Period");
    const act = await client.act(snap.tab_id, [{ op: "select", id: selId, value: "Last 90 days" }]);
    assert.equal(act.completed, 1);
    assert.ok(act.diff_shorthand.includes('val="Last 90 days"'));

    // Hibernation + lazy rehydration preserving live selected option!
    const hib = await client.hibernateTab(snap.tab_id);
    assert.equal(hib.lifecycle, "hibernated");
    const woke = await client.snapshot(snap.tab_id);
    assert.ok(woke.shorthand.includes('val="Last 90 days"'));
    assert.equal((await client.listTabs())[0].lifecycle, "active");

    // Live takeover render + handback MUST work without bearer token (UUID-secured)
    const tk = await client.startTakeover(snap.tab_id);
    const tkHtml = await unauthClient.renderTakeoverHtml(tk.token);
    assert.ok(tkHtml.includes("Hand Back to Agent"));
    const hbHtml = await unauthClient.handbackTakeover(tk.token);
    assert.ok(hbHtml.includes("Zero-paint lean mode restored"));

    const navSnap = await client.navigate(snap.tab_id, "fixture://github-pr");
    assert.ok(navSnap.shorthand.includes("Implement exact 2D occlusion culling"));

    // A request that `run` refuses says why (and strips top-level nulls + supports per-call timeoutMs).
    await assert.rejects(
      () => client.run({ name: "missing", patch: /** @type {any} */ (null) }, { timeoutMs: 5_000 }),
      (err) => err instanceof SweHttpError && err.status === 409 && /missing\.json/.test(err.body),
    );

    // Security: file:// MUST be rejected!
    await assert.rejects(() => client.openTab({ url: "file:///etc/hosts" }), /HTTP 400/);

    // Client-side SDK validation (non-http baseUrl, path traversal, peek handle, SWE1 frame)
    assert.throws(() => new SweClient("file:///etc/passwd"), /http/);
    await assert.rejects(() => client.snapshot(".."), /Invalid tabId/);
    await assert.rejects(() => client.snapshot("t1/../health"), /Invalid tabId/);
    await assert.rejects(() => client.peek(snap.tab_id, /** @type {any} */ ("../../t2/snapshot#")), /Invalid handle/);
    await assert.rejects(() => client.peek(snap.tab_id, -1), /Invalid handle/);
    assert.throws(() => parseSwe1Frame(new Uint8Array([0x53, 0x57, 0x45, 0x31, 99, 0, 0, 0, 0, 0])), /Unknown SWE1 frame kind/);
    assert.throws(() => parseSwe1Frame(new Uint8Array([0x53, 0x57, 0x45, 0x31, 1, 0, 2, 0, 0, 0])), /exceeds maximum/);

    await client.closeTab(snap.tab_id);
    assert.deepEqual(await client.listTabs(), []);
    console.log("TypeScript/JS SDK live daemon E2E test: PASS");
  } finally {
    proc.kill("SIGTERM");
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
