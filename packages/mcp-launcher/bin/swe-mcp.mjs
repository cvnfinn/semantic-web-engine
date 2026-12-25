#!/usr/bin/env node
/**
 * Zero-compile MCP launcher for Semantic Web Engine (`npx @semantic-web-engine/mcp`).
 *
 * Resolution order for the native `swe` binary:
 *   1. `--swe-bin <path>` flag or `SWE_BIN` environment variable
 *   2. If `SWE_VERSION` is explicitly set, download/use that exact release version
 *   3. Workspace build (`../../../target/release/swe` or `../../../target/debug/swe`)
 *   4. `swe` on `$PATH`
 *   5. Cached auto-downloaded release binary (with SHA-256 verification)
 *
 * All diagnostic logs go strictly to stderr so stdout remains 100% pure MCP JSON-RPC.
 */

import { spawn, spawnSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const pkg = JSON.parse(fs.readFileSync(path.join(__dirname, "..", "package.json"), "utf8"));
const EXPLICIT_VERSION = Boolean((process.env.SWE_VERSION || "").trim());
const RAW_VERSION = (process.env.SWE_VERSION || pkg.version || "").trim().replace(/^v/, "");
const SEMVER_RE = /^\d+\.\d+\.\d+(?:-[0-9A-Za-z]+(?:\.[0-9A-Za-z]+)*)?$/;
if (RAW_VERSION.length > 64 || !SEMVER_RE.test(RAW_VERSION)) {
  throw new Error(`Invalid SWE_VERSION "${RAW_VERSION}": expected semver (e.g. 0.2.0)`);
}
const VERSION = RAW_VERSION;
const MAX_ARCHIVE_BYTES = 100 * 1024 * 1024; // 100 MiB cap for downloaded release tarballs
const MAX_SUMS_BYTES = 64 * 1024; // 64 KiB cap for SHA256SUMS.txt
const DEFAULT_RELEASE_BASE = (
  process.env.SWE_RELEASE_BASE_URL ||
  `https://github.com/cvnfinn/semantic-web-engine/releases/download/v${VERSION}`
).replace(/\/+$/, "");

function log(msg) {
  process.stderr.write(`[swe-mcp] ${msg}\n`);
}

function isExecutable(filePath) {
  try {
    const st = fs.statSync(filePath);
    if (!st.isFile()) return false;
    fs.accessSync(filePath, fs.constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

function findInPath(binName) {
  const pathEnv = process.env.PATH || "";
  for (const dir of pathEnv.split(path.delimiter)) {
    if (!dir) continue;
    const candidate = path.join(dir, binName);
    if (isExecutable(candidate)) return candidate;
  }
  return null;
}

function targetTriple() {
  const p = process.platform;
  const a = process.arch;
  if (p === "darwin" && a === "arm64") return "aarch64-apple-darwin";
  if (p === "darwin" && a === "x64") return "x86_64-apple-darwin";
  if (p === "linux" && a === "x64") return "x86_64-unknown-linux-gnu";
  if (p === "linux" && a === "arm64") return "aarch64-unknown-linux-gnu";
  // The daemon needs Unix sockets, so there is no native Windows build. WSL counts as Linux.
  throw new Error(`Unsupported platform/arch: ${p}/${a}. Semantic Web Engine requires macOS, Linux, or Windows WSL.`);
}

function cacheDir() {
  if (process.env.SWE_CACHE_DIR) return process.env.SWE_CACHE_DIR;
  if (process.platform === "darwin") {
    return path.join(os.homedir(), "Library", "Caches", "semantic-web-engine", "bin");
  }
  return path.join(process.env.XDG_CACHE_HOME || path.join(os.homedir(), ".cache"), "semantic-web-engine", "bin");
}

function assertAllowedDownloadUrl(rawUrl) {
  const parsed = new URL(rawUrl);
  const isLoopback =
    parsed.hostname === "127.0.0.1" ||
    parsed.hostname === "localhost" ||
    parsed.hostname === "::1" ||
    parsed.hostname === "[::1]";
  if (parsed.protocol !== "https:" && !(parsed.protocol === "http:" && isLoopback)) {
    throw new Error(`Refusing non-HTTPS download URL: ${rawUrl}`);
  }
}

async function readResponseWithLimit(res, maxBytes, url) {
  const contentLength = Number(res.headers.get("content-length") || "0");
  if (Number.isFinite(contentLength) && contentLength > maxBytes) {
    throw new Error(`Response from ${url} (${contentLength} bytes) exceeds ${maxBytes}-byte limit`);
  }
  if (!res.body) {
    const buf = Buffer.from(await res.arrayBuffer());
    if (buf.length > maxBytes) {
      throw new Error(`Response from ${url} exceeds ${maxBytes}-byte limit`);
    }
    return buf;
  }
  const reader = res.body.getReader();
  const chunks = [];
  let total = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) break;
      total += value.byteLength;
      if (total > maxBytes) {
        await reader.cancel();
        throw new Error(`Response from ${url} exceeds ${maxBytes}-byte limit`);
      }
      chunks.push(Buffer.from(value));
    }
  } finally {
    reader.releaseLock();
  }
  return Buffer.concat(chunks, total);
}

async function fetchBuffer(url, timeoutMs = 120_000, maxBytes = MAX_ARCHIVE_BYTES) {
  assertAllowedDownloadUrl(url);
  const maxAttempts = 3;
  let lastErr;
  for (let attempt = 1; attempt <= maxAttempts; attempt++) {
    try {
      const res = await fetch(url, {
        redirect: "follow",
        signal: AbortSignal.timeout(timeoutMs),
        headers: { "User-Agent": `@semantic-web-engine/mcp/${pkg.version}` },
      });
      if (res.url) assertAllowedDownloadUrl(res.url);
      if (res.ok) {
        return await readResponseWithLimit(res, maxBytes, url);
      }
      const err = new Error(`HTTP ${res.status} downloading ${url}`);
      if (res.status < 500 && res.status !== 429) {
        err.noRetry = true;
        throw err;
      }
      lastErr = err;
    } catch (err) {
      lastErr = err;
      if (
        err instanceof Error &&
        (err.noRetry ||
          err.message.startsWith("Refusing non-HTTPS") ||
          err.message.includes("-byte limit"))
      ) {
        throw err;
      }
    }
    if (attempt < maxAttempts) {
      await new Promise((r) => setTimeout(r, 400 * 2 ** (attempt - 1)));
    }
  }
  throw lastErr;
}

async function verifySha256(assetName, buf) {
  if (process.env.SWE_SKIP_SHA256 === "1") {
    log("SWE_SKIP_SHA256=1 set; skipping SHA-256 verification");
    return;
  }
  let sumsBuf;
  try {
    sumsBuf = await fetchBuffer(`${DEFAULT_RELEASE_BASE}/SHA256SUMS.txt`, 30_000, MAX_SUMS_BYTES);
  } catch (err) {
    throw new Error(
      `Failed to fetch SHA256SUMS.txt (${err.message}); refusing to execute unverified binary (set SWE_SKIP_SHA256=1 to override)`,
    );
  }
  const lines = sumsBuf.toString("utf8").split(/\r?\n/);
  for (const line of lines) {
    const m = line.trim().match(/^([a-fA-F0-9]{64})\s+\*?(.+)$/);
    if (m && m[2].trim() === assetName) {
      const expected = m[1].toLowerCase();
      const actual = crypto.createHash("sha256").update(buf).digest("hex").toLowerCase();
      if (actual !== expected) {
        throw new Error(`SHA-256 mismatch for ${assetName}: expected ${expected}, got ${actual}`);
      }
      log(`Verified SHA-256 for ${assetName}`);
      return;
    }
  }
  throw new Error(
    `SHA256SUMS.txt was fetched but does not list ${assetName} (set SWE_SKIP_SHA256=1 to override)`,
  );
}

async function downloadBinary() {
  const triple = targetTriple();
  const baseHash = process.env.SWE_RELEASE_BASE_URL
    ? `-${crypto.createHash("sha256").update(DEFAULT_RELEASE_BASE).digest("hex").slice(0, 8)}`
    : "";
  const dir = path.join(cacheDir(), `v${VERSION}-${triple}${baseHash}`);
  const binPath = path.join(dir, "swe");
  if (isExecutable(binPath)) return binPath;

  const assetName = `swe-v${VERSION}-${triple}.tar.gz`;
  const url = `${DEFAULT_RELEASE_BASE}/${assetName}`;
  log(`Downloading ${assetName} from ${url}...`);

  const archiveBuf = await fetchBuffer(url, 120_000, MAX_ARCHIVE_BYTES);
  await verifySha256(assetName, archiveBuf);

  fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  const stagingDir = fs.mkdtempSync(path.join(dir, ".stage-"));

  try {
    // Stream the verified archive over stdin (`-f -`) so GNU tar never interprets colons (`:`)
    // in `SWE_CACHE_DIR` as remote `host:file` paths and no unextracted archive lands on disk.
    const listRes = spawnSync("tar", ["-tzf", "-"], {
      input: archiveBuf,
      encoding: "utf8",
      maxBuffer: 1024 * 1024,
    });
    if (listRes.error) throw new Error(`tar failed: ${listRes.error.message}`);
    if (listRes.status !== 0) throw new Error(`tar -tzf exited with status ${listRes.status}`);
    const entries = listRes.stdout
      .split(/\r?\n/)
      .map((s) => s.trim())
      .filter(Boolean);
    const normalized = entries.map((e) => e.replace(/^\.\//, ""));
    if (
      normalized.length !== 1 ||
      normalized[0] !== "swe" ||
      entries[0].includes("..") ||
      entries[0].startsWith("/")
    ) {
      throw new Error(`Refusing archive with unexpected entries: ${JSON.stringify(entries)}`);
    }

    const res = spawnSync(
      "tar",
      ["-xzf", "-", "--no-same-owner", "-C", stagingDir, "--", entries[0]],
      { input: archiveBuf, stdio: ["pipe", "pipe", "inherit"] },
    );
    if (res.error) throw new Error(`tar failed: ${res.error.message}`);
    if (res.stdout && res.stdout.length > 0) process.stderr.write(res.stdout);
    if (res.status !== 0) throw new Error(`tar exited with status ${res.status}`);

    const stagedBin = path.join(stagingDir, "swe");
    const st = fs.lstatSync(stagedBin);
    if (!st.isFile() || st.isSymbolicLink()) {
      throw new Error(`Archive entry "swe" is not a regular file`);
    }
    fs.chmodSync(stagedBin, 0o755);
    fs.renameSync(stagedBin, binPath);
  } finally {
    fs.rmSync(stagingDir, { recursive: true, force: true });
  }

  if (!isExecutable(binPath)) {
    throw new Error(`Downloaded archive did not contain executable ${binPath}`);
  }
  return binPath;
}

function binaryVersionMatches(binPath, expectedVersion) {
  try {
    const res = spawnSync(binPath, ["--version"], {
      encoding: "utf8",
      timeout: 3_000,
    });
    if (res.status !== 0) return false;
    const out = (res.stdout || "").trim();
    const tokens = out.split(/\s+/).map((t) => t.replace(/^v/, ""));
    return tokens.includes(expectedVersion);
  } catch {
    return false;
  }
}

async function resolveSweBinary(explicitBin) {
  if (explicitBin) {
    if (!isExecutable(explicitBin)) {
      throw new Error(`Specified --swe-bin / SWE_BIN is not executable: ${explicitBin}`);
    }
    return path.resolve(explicitBin);
  }

  if (EXPLICIT_VERSION) {
    return downloadBinary();
  }

  // Check local repo checkout build outputs only when running inside the monorepo checkout.
  const repoRoot = path.resolve(__dirname, "..", "..", "..");
  if (fs.existsSync(path.join(repoRoot, "Cargo.toml"))) {
    for (const rel of [path.join("target", "release", "swe"), path.join("target", "debug", "swe")]) {
      const candidate = path.join(repoRoot, rel);
      if (isExecutable(candidate)) return candidate;
    }
  }

  const fromPath = findInPath("swe");
  if (fromPath) {
    if (process.env.SWE_USE_PATH === "1" || binaryVersionMatches(fromPath, VERSION)) {
      return fromPath;
    }
    log(
      `Ignoring PATH binary ${fromPath} (version does not match v${VERSION}; set SWE_USE_PATH=1 to force it)`,
    );
  }

  return downloadBinary();
}

function parseArgs(argv) {
  let explicitBin = process.env.SWE_BIN || null;
  let printBin = false;
  let runSetup = false;
  const forward = [];

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--swe-bin") {
      if (i + 1 >= argv.length) {
        throw new Error("--swe-bin requires a path argument");
      }
      explicitBin = argv[++i];
    } else if (arg.startsWith("--swe-bin=")) {
      explicitBin = arg.slice("--swe-bin=".length);
      if (!explicitBin) {
        throw new Error("--swe-bin requires a non-empty path argument");
      }
    } else if (arg === "--print-bin") {
      printBin = true;
    } else if (arg === "--setup") {
      runSetup = true;
    } else {
      forward.push(arg);
    }
  }
  return { explicitBin, printBin, runSetup, forward };
}

async function main() {
  const { explicitBin, printBin, runSetup, forward } = parseArgs(process.argv.slice(2));
  const sweBin = await resolveSweBinary(explicitBin);

  if (printBin) {
    process.stdout.write(`${sweBin}\n`);
    return;
  }

  const subcmd = runSetup ? ["setup", ...forward] : ["mcp", ...forward];
  const child = spawn(sweBin, subcmd, {
    stdio: "inherit",
    env: process.env,
  });

  const forwardSignal = (sig) => {
    if (child.exitCode === null && child.signalCode === null) {
      child.kill(sig);
    }
  };
  const onSigInt = () => forwardSignal("SIGINT");
  const onSigTerm = () => forwardSignal("SIGTERM");
  const onSigHup = () => forwardSignal("SIGHUP");
  process.on("SIGINT", onSigInt);
  process.on("SIGTERM", onSigTerm);
  process.on("SIGHUP", onSigHup);

  child.on("exit", (code, signal) => {
    process.removeListener("SIGINT", onSigInt);
    process.removeListener("SIGTERM", onSigTerm);
    process.removeListener("SIGHUP", onSigHup);
    if (signal) {
      process.kill(process.pid, signal);
    } else {
      process.exit(code ?? 0);
    }
  });
  child.on("error", (err) => {
    log(`Failed to launch ${sweBin}: ${err.message}`);
    process.exit(1);
  });
}

main().catch((err) => {
  log(err.message || String(err));
  process.exit(1);
});
