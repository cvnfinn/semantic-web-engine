import test from "node:test";
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import {
  copyFileSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from "node:fs";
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
      SWE_CACHE_DIR: cache,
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
      SWE_CACHE_DIR: cache,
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
      SWE_CACHE_DIR: cache,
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
      SWE_CACHE_DIR: cache,
      SWE_RELEASE_BASE_URL: srv3.baseUrl,
    });
    assert.equal(r3.status, 0, `expected exit 0, stderr: ${r3.stderr}`);
    assert.match(r3.stdout, /stub-ran:mcp/);
  } finally {
    srv3.server.close();
    rmSync(dir, { recursive: true, force: true });
  }
});

test("honors explicit SWE_VERSION over PATH, supports colons in SWE_CACHE_DIR, and caps SHA256SUMS size", async () => {
  const { dir, launcher } = stageIsolatedLauncher();
  const work = path.join(dir, "work");
  const fakePathDir = path.join(dir, "pathbin");
  const cacheWithColon = path.join(dir, "cache:dir");
  mkdirSync(work, { recursive: true });
  mkdirSync(fakePathDir, { recursive: true });

  // Put a different `swe` on PATH that should be bypassed when SWE_VERSION is explicitly set.
  writeFileSync(path.join(fakePathDir, "swe"), "#!/bin/sh\necho from-path\n", { mode: 0o755 });

  writeFileSync(path.join(work, "swe"), "#!/bin/sh\necho from-explicit-version:$*\n", { mode: 0o755 });
  const archive = path.join(work, "swe.tar.gz");
  execFileSync("tar", ["-czf", archive, "-C", work, "swe"]);
  const archiveBytes = readFileSync(archive);
  const goodHash = createHash("sha256").update(archiveBytes).digest("hex");
  const archMap = { arm64: "aarch64", x64: "x86_64" };
  const platMap = { darwin: "apple-darwin", linux: "unknown-linux-gnu" };
  const triple = `${archMap[process.arch]}-${platMap[process.platform]}`;
  const asset = `swe-v9.9.9-${triple}.tar.gz`;

  const srvOk = await startFixtureServer({
    [`/${asset}`]: (_req, res) => {
      res.statusCode = 200;
      res.end(archiveBytes);
    },
    "/SHA256SUMS.txt": (_req, res) => {
      res.statusCode = 200;
      res.end(`${goodHash}  ${asset}\n`);
    },
  });
  const srvHugeSums = await startFixtureServer({
    [`/${asset}`]: (_req, res) => {
      res.statusCode = 200;
      res.end(archiveBytes);
    },
    "/SHA256SUMS.txt": (_req, res) => {
      res.statusCode = 200;
      res.end("a".repeat(80 * 1024));
    },
  });
  try {
    const rOk = await runLauncher(launcher, [], {
      ...process.env,
      PATH: `${fakePathDir}:/usr/bin:/bin`,
      SWE_BIN: "",
      SWE_VERSION: "v9.9.9",
      SWE_CACHE_DIR: cacheWithColon,
      SWE_RELEASE_BASE_URL: srvOk.baseUrl,
    });
    assert.equal(rOk.status, 0, `expected exit 0, stderr: ${rOk.stderr}`);
    assert.match(rOk.stdout, /from-explicit-version:mcp/);

    const rHuge = await runLauncher(launcher, [], {
      ...process.env,
      PATH: "/usr/bin:/bin",
      SWE_BIN: "",
      SWE_VERSION: "9.9.9",
      SWE_CACHE_DIR: path.join(dir, "cache-huge"),
      SWE_RELEASE_BASE_URL: srvHugeSums.baseUrl,
    });
    assert.notEqual(rHuge.status, 0);
    assert.match(rHuge.stderr, /-byte limit/);
  } finally {
    srvOk.server.close();
    srvHugeSums.server.close();
    rmSync(dir, { recursive: true, force: true });
  }
});

test("rejects invalid semver SWE_VERSION and malicious tarballs (multi-entry & symlink)", async () => {
  const { dir, launcher } = stageIsolatedLauncher();
  const work = path.join(dir, "work");
  mkdirSync(work, { recursive: true });
  const archMap = { arm64: "aarch64", x64: "x86_64" };
  const platMap = { darwin: "apple-darwin", linux: "unknown-linux-gnu" };
  const triple = `${archMap[process.arch]}-${platMap[process.platform]}`;
  const asset = `swe-v8.8.8-${triple}.tar.gz`;

  // 1. Invalid prerelease with `..` must be rejected immediately.
  const badVer = await runLauncher(launcher, [], {
    ...process.env,
    SWE_VERSION: "1.2.3-rc..1",
  });
  assert.notEqual(badVer.status, 0);
  assert.match(badVer.stderr, /Invalid SWE_VERSION/);

  // 2. Archive containing extra file alongside `swe` must be rejected even with valid SHA-256.
  const multiDir = path.join(work, "multi");
  mkdirSync(multiDir, { recursive: true });
  writeFileSync(path.join(multiDir, "swe"), "#!/bin/sh\necho ok\n", { mode: 0o755 });
  writeFileSync(path.join(multiDir, "extra"), "malicious\n");
  const multiTar = path.join(work, "multi.tar.gz");
  execFileSync("tar", ["-czf", multiTar, "-C", multiDir, "swe", "extra"]);
  const multiBytes = readFileSync(multiTar);
  const multiHash = createHash("sha256").update(multiBytes).digest("hex");

  // 3. Archive whose sole entry `swe` is a symlink must be rejected.
  const symDir = path.join(work, "sym");
  mkdirSync(symDir, { recursive: true });
  symlinkSync("/bin/sh", path.join(symDir, "swe"));
  const symTar = path.join(work, "sym.tar.gz");
  execFileSync("tar", ["-czf", symTar, "-C", symDir, "swe"]);
  const symBytes = readFileSync(symTar);
  const symHash = createHash("sha256").update(symBytes).digest("hex");

  const srvMulti = await startFixtureServer({
    [`/${asset}`]: (_req, res) => {
      res.statusCode = 200;
      res.end(multiBytes);
    },
    "/SHA256SUMS.txt": (_req, res) => {
      res.statusCode = 200;
      res.end(`${multiHash}  ${asset}\n`);
    },
  });
  const srvSym = await startFixtureServer({
    [`/${asset}`]: (_req, res) => {
      res.statusCode = 200;
      res.end(symBytes);
    },
    "/SHA256SUMS.txt": (_req, res) => {
      res.statusCode = 200;
      res.end(`${symHash}  ${asset}\n`);
    },
  });
  try {
    const rMulti = await runLauncher(launcher, [], {
      ...process.env,
      PATH: "/usr/bin:/bin",
      SWE_BIN: "",
      SWE_VERSION: "8.8.8",
      SWE_CACHE_DIR: path.join(dir, "cache-multi"),
      SWE_RELEASE_BASE_URL: srvMulti.baseUrl,
    });
    assert.notEqual(rMulti.status, 0);
    assert.match(rMulti.stderr, /unexpected entries/i);

    const rSym = await runLauncher(launcher, [], {
      ...process.env,
      PATH: "/usr/bin:/bin",
      SWE_BIN: "",
      SWE_VERSION: "8.8.8",
      SWE_CACHE_DIR: path.join(dir, "cache-sym"),
      SWE_RELEASE_BASE_URL: srvSym.baseUrl,
    });
    assert.notEqual(rSym.status, 0);
    assert.match(rSym.stderr, /not a regular file/i);
  } finally {
    srvMulti.server.close();
    srvSym.server.close();
    rmSync(dir, { recursive: true, force: true });
  }
});

test("skips stale PATH binary unless version matches or SWE_USE_PATH=1, and forwards SIGTERM", async () => {
  const { dir, launcher } = stageIsolatedLauncher();
  const fakePathDir = path.join(dir, "pathbin");
  const work = path.join(dir, "work");
  mkdirSync(fakePathDir, { recursive: true });
  mkdirSync(work, { recursive: true });
  const pkgVersion = JSON.parse(readFileSync(path.join(PKG_DIR, "package.json"), "utf8")).version;

  // Stale PATH binary reporting 0.0.1 should be bypassed in favor of matching release download.
  writeFileSync(
    path.join(fakePathDir, "swe"),
    '#!/bin/sh\nif [ "$1" = "--version" ]; then echo "swe 0.0.1"; exit 0; fi\necho stale-path\n',
    { mode: 0o755 },
  );
  writeFileSync(
    path.join(work, "swe"),
    '#!/bin/sh\nif [ "$1" = "--version" ]; then echo "swe ' +
      pkgVersion +
      '"; exit 0; fi\necho downloaded-matching:$*\n',
    { mode: 0o755 },
  );
  const archive = path.join(work, "swe.tar.gz");
  execFileSync("tar", ["-czf", archive, "-C", work, "swe"]);
  const archiveBytes = readFileSync(archive);
  const goodHash = createHash("sha256").update(archiveBytes).digest("hex");
  const archMap = { arm64: "aarch64", x64: "x86_64" };
  const platMap = { darwin: "apple-darwin", linux: "unknown-linux-gnu" };
  const triple = `${archMap[process.arch]}-${platMap[process.platform]}`;
  const asset = `swe-v${pkgVersion}-${triple}.tar.gz`;

  const srv = await startFixtureServer({
    [`/${asset}`]: (_req, res) => {
      res.statusCode = 200;
      res.end(archiveBytes);
    },
    "/SHA256SUMS.txt": (_req, res) => {
      res.statusCode = 200;
      res.end(`${goodHash}  ${asset}\n`);
    },
  });

  // Signal forwarding stub that prints a marker and exits cleanly on SIGTERM.
  const sigBin = path.join(work, "sig-swe");
  writeFileSync(
    sigBin,
    '#!/bin/sh\ntrap "echo caught-term; exit 0" TERM\necho ready\nwhile true; do sleep 1; done\n',
    { mode: 0o755 },
  );

  try {
    const rSkip = await runLauncher(launcher, [], {
      ...process.env,
      PATH: `${fakePathDir}:/usr/bin:/bin`,
      SWE_BIN: "",
      SWE_CACHE_DIR: path.join(dir, "cache-skip"),
      SWE_RELEASE_BASE_URL: srv.baseUrl,
    });
    assert.equal(rSkip.status, 0, rSkip.stderr);
    assert.match(rSkip.stdout, /downloaded-matching:mcp/);

    const rForcePath = await runLauncher(launcher, [], {
      ...process.env,
      PATH: `${fakePathDir}:/usr/bin:/bin`,
      SWE_BIN: "",
      SWE_USE_PATH: "1",
      SWE_CACHE_DIR: path.join(dir, "cache-unused"),
      SWE_RELEASE_BASE_URL: srv.baseUrl,
    });
    assert.equal(rForcePath.status, 0, rForcePath.stderr);
    assert.match(rForcePath.stdout, /stale-path/);

    // Verify SIGTERM forwarding to child process
    const sigOut = await new Promise((resolve, reject) => {
      const child = spawn(process.execPath, [launcher, "--swe-bin", sigBin], {
        env: process.env,
        stdio: ["ignore", "pipe", "pipe"],
      });
      let stdout = "";
      child.stdout.on("data", (d) => {
        stdout += d;
        if (stdout.includes("ready")) {
          child.kill("SIGTERM");
        }
      });
      child.on("error", reject);
      child.on("close", (code) => resolve({ code, stdout }));
    });
    assert.equal(sigOut.code, 0);
    assert.match(sigOut.stdout, /caught-term/);
  } finally {
    srv.server.close();
    rmSync(dir, { recursive: true, force: true });
  }
});
