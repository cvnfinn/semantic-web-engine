import test from "node:test";
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const PKG_DIR = path.resolve(__dirname, "..");

function stageIsolatedLauncher() {
  const dir = mkdtempSync(path.join(tmpdir(), "swe-mcp-isolated-"));
  mkdirSync(path.join(dir, "bin"), { recursive: true });
  copyFileSync(path.join(PKG_DIR, "package.json"), path.join(dir, "package.json"));
  copyFileSync(path.join(PKG_DIR, "bin", "swe-mcp.mjs"), path.join(dir, "bin", "swe-mcp.mjs"));
  return { dir, launcher: path.join(dir, "bin", "swe-mcp.mjs") };
}

function runLauncher(launcher, args, env) {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [launcher, ...args], {
      env,
      stdio: ["ignore", "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (d) => (stdout += d));
    child.stderr.on("data", (d) => (stderr += d));
    child.on("error", reject);
    child.on("close", (status) => resolve({ status, stdout, stderr }));
  });
}

function startFixtureServer(routes) {
  return new Promise((resolve) => {
    const server = http.createServer((req, res) => {
      const handler = routes[req.url];
      if (!handler) {
        res.statusCode = 404;
        res.end("not found");
        return;
      }
      handler(req, res);
    });
    server.listen(0, "127.0.0.1", () => {
      const { port } = server.address();
      resolve({ server, baseUrl: `http://127.0.0.1:${port}` });
    });
  });
}

test("rejects empty --swe-bin= value", async () => {
  const { dir, launcher } = stageIsolatedLauncher();
  try {
    const res = await runLauncher(launcher, ["--swe-bin="], process.env);
    assert.notEqual(res.status, 0);
    assert.match(res.stderr, /non-empty path/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("rejects non-HTTPS non-loopback release base URL", async () => {
  const { dir, launcher } = stageIsolatedLauncher();
  const cache = path.join(dir, "cache");
  try {
    const res = await runLauncher(launcher, [], {
      ...process.env,
      PATH: "",
      SWE_BIN: "",
      SWE_MCP_CACHE_DIR: cache,
      SWE_RELEASE_BASE_URL: "http://evil.example/releases",
    });
    assert.notEqual(res.status, 0);
    assert.match(res.stderr, /HTTPS/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("fails closed when SHA256SUMS.txt is missing or mismatched and accepts valid checksum", async () => {
  const { dir, launcher } = stageIsolatedLauncher();
  const work = path.join(dir, "work");
  const cache = path.join(dir, "cache");
  mkdirSync(work, { recursive: true });
  const binStub = path.join(work, "swe");
  writeFileSync(binStub, "#!/bin/sh\necho stub-ran:$*\n", { mode: 0o755 });
  const archive = path.join(work, "swe.tar.gz");
  execFileSync("tar", ["-czf", archive, "-C", work, "swe"]);
  const archiveBytes = readFileSync(archive);
  const wrongHash = "0".repeat(64);
  const pkgVersion = JSON.parse(readFileSync(path.join(PKG_DIR, "package.json"), "utf8")).version;
  const archMap = { arm64: "aarch64", x64: "x86_64" };
  const platMap = { darwin: "apple-darwin", linux: "unknown-linux-gnu" };
  const triple = `${archMap[process.arch]}-${platMap[process.platform]}`;
  const asset = `swe-v${pkgVersion}-${triple}.tar.gz`;

  // 1. Missing SHA256SUMS.txt -> must fail closed!
  const srv1 = await startFixtureServer({
    [`/${asset}`]: (_req, res) => {
      res.statusCode = 200;
      res.end(archiveBytes);
    },
  });
  try {
    const r1 = await runLauncher(launcher, [], {
      ...process.env,
      PATH: "/usr/bin:/bin",
      SWE_BIN: "",
      SWE_MCP_CACHE_DIR: cache,
      SWE_RELEASE_BASE_URL: srv1.baseUrl,
    });
    assert.notEqual(r1.status, 0);
    assert.match(r1.stderr, /SHA256SUMS\.txt|checksum/i);
  } finally {
    srv1.server.close();
  }

  // 2. Mismatched SHA256SUMS.txt -> must fail closed!
  const srv2 = await startFixtureServer({
    [`/${asset}`]: (_req, res) => {
      res.statusCode = 200;
      res.end(archiveBytes);
    },
    "/SHA256SUMS.txt": (_req, res) => {
      res.statusCode = 200;
      res.end(`${wrongHash}  ${asset}\n`);
    },
  });
  try {
    const r2 = await runLauncher(launcher, [], {
      ...process.env,
      PATH: "/usr/bin:/bin",
      SWE_BIN: "",
      SWE_MCP_CACHE_DIR: cache,
      SWE_RELEASE_BASE_URL: srv2.baseUrl,
    });
    assert.notEqual(r2.status, 0);
    assert.match(r2.stderr, /SHA-256 mismatch/i);
  } finally {
    srv2.server.close();
  }

  // 3. Valid SHA256SUMS.txt -> succeeds and executes binary with `mcp` subcommand!
  const goodHash = createHash("sha256").update(archiveBytes).digest("hex");
  const srv3 = await startFixtureServer({
    [`/${asset}`]: (_req, res) => {
      res.statusCode = 200;
      res.end(archiveBytes);
    },
    "/SHA256SUMS.txt": (_req, res) => {
      res.statusCode = 200;
      res.end(`${goodHash}  ${asset}\n`);
    },
  });
  try {
    const r3 = await runLauncher(launcher, [], {
      ...process.env,
      PATH: "/usr/bin:/bin",
      SWE_BIN: "",
      SWE_MCP_CACHE_DIR: cache,
      SWE_RELEASE_BASE_URL: srv3.baseUrl,
    });
    assert.equal(r3.status, 0, `expected exit 0, stderr: ${r3.stderr}`);
    assert.match(r3.stdout, /stub-ran:mcp/);
  } finally {
    srv3.server.close();
    rmSync(dir, { recursive: true, force: true });
  }
});
