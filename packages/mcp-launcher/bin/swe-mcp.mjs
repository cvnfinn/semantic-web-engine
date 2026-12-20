#!/usr/bin/env node
/**
 * Zero-compile MCP launcher for Semantic Web Engine (`npx @semantic-web-engine/mcp`).
 *
 * Resolution order for the native `swe` binary:
 *   1. `--swe-bin <path>` flag or `SWE_BIN` environment variable
 *   2. Workspace build (`../../target/release/swe` or `../../target/debug/swe`)
 *   3. `swe` on `$PATH`
 *   4. Cached auto-downloaded release binary (with SHA-256 verification)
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
const VERSION = process.env.SWE_VERSION || pkg.version;
const DEFAULT_RELEASE_BASE =
  process.env.SWE_RELEASE_BASE_URL ||
  `https://github.com/cvnfinn/semantic-web-engine/releases/download/v${VERSION}`;

function log(msg) {
  process.stderr.write(`[swe-mcp] ${msg}\n`);
}

function isExecutable(filePath) {
  try {
    const st = fs.statSync(filePath);
    if (!st.isFile()) return false;
    if (process.platform !== "win32") {
      fs.accessSync(filePath, fs.constants.X_OK);
    }
    return true;
  } catch {
    return false;
  }
}

function findInPath(binName) {
  const pathEnv = process.env.PATH || "";
  const sep = process.platform === "win32" ? ";" : ":";
  const exts = process.platform === "win32" ? [".exe", ".cmd", ""] : [""];
  for (const dir of pathEnv.split(sep)) {
    if (!dir) continue;
    for (const ext of exts) {
      const candidate = path.join(dir, `${binName}${ext}`);
      if (isExecutable(candidate)) return candidate;
    }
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
  if (p === "win32" && a === "x64") return "x86_64-pc-windows-msvc";
  throw new Error(`Unsupported platform/arch: ${p}/${a}. Build from source with \`cargo build --release --bin swe\`.`);
}

function cacheDir() {
  if (process.env.SWE_CACHE_DIR) return process.env.SWE_CACHE_DIR;
  if (process.platform === "darwin") {
    return path.join(os.homedir(), "Library", "Caches", "semantic-web-engine", "bin");
  }
  if (process.platform === "win32") {
    return path.join(process.env.LOCALAPPDATA || os.tmpdir(), "semantic-web-engine", "bin");
  }
  return path.join(process.env.XDG_CACHE_HOME || path.join(os.homedir(), ".cache"), "semantic-web-engine", "bin");
}

async function fetchBuffer(url) {
  const res = await fetch(url, { redirect: "follow" });
  if (!res.ok) {
    throw new Error(`HTTP ${res.status} downloading ${url}`);
  }
  return Buffer.from(await res.arrayBuffer());
}

async function verifySha256IfAvailable(assetName, buf) {
  if (process.env.SWE_SKIP_SHA256 === "1") {
    log("SWE_SKIP_SHA256=1 set; skipping SHA-256 verification");
    return;
  }
  let sumsBuf;
  try {
    sumsBuf = await fetchBuffer(`${DEFAULT_RELEASE_BASE}/SHA256SUMS.txt`);
  } catch (err) {
    log(`SHA256SUMS.txt unavailable (${err.message}); continuing without checksum check`);
    return;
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
  const isWin = process.platform === "win32";
  const ext = isWin ? "zip" : "tar.gz";
  const binName = isWin ? "swe.exe" : "swe";
  const dir = path.join(cacheDir(), `v${VERSION}-${triple}`);
  const binPath = path.join(dir, binName);
  if (isExecutable(binPath)) return binPath;

  const assetName = `swe-v${VERSION}-${triple}.${ext}`;
  const url = `${DEFAULT_RELEASE_BASE}/${assetName}`;
  log(`Downloading ${assetName} from ${url}...`);

  const archiveBuf = await fetchBuffer(url);
  await verifySha256IfAvailable(assetName, archiveBuf);

  fs.mkdirSync(dir, { recursive: true });
  const tmpArchive = path.join(dir, `.tmp-${process.pid}-${assetName}`);
  fs.writeFileSync(tmpArchive, archiveBuf);

  try {
    if (isWin) {
      // Pass paths via environment variables and capture stdout so MCP JSON-RPC stdout stays pure.
      const res = spawnSync(
        "powershell",
        [
          "-NoProfile",
          "-Command",
          "Expand-Archive -Force -LiteralPath $env:SWE_ARCHIVE -DestinationPath $env:SWE_DEST",
        ],
        {
          stdio: ["ignore", "pipe", "inherit"],
          env: { ...process.env, SWE_ARCHIVE: tmpArchive, SWE_DEST: dir },
        },
      );
      if (res.stdout && res.stdout.length > 0) process.stderr.write(res.stdout);
      if (res.status !== 0) throw new Error(`Expand-Archive exited with status ${res.status}`);
    } else {
      const res = spawnSync("tar", ["-xzf", tmpArchive, "-C", dir], {
        stdio: ["ignore", "pipe", "inherit"],
      });
      if (res.stdout && res.stdout.length > 0) process.stderr.write(res.stdout);
      if (res.status !== 0) throw new Error(`tar exited with status ${res.status}`);
      if (fs.existsSync(binPath)) fs.chmodSync(binPath, 0o755);
    }
  } finally {
    fs.rmSync(tmpArchive, { force: true });
  }

  if (!isExecutable(binPath)) {
    throw new Error(`Downloaded archive did not contain executable ${binPath}`);
  }
  return binPath;
}

async function resolveSweBinary(explicitBin) {
  if (explicitBin) {
    if (!isExecutable(explicitBin)) {
      throw new Error(`Specified --swe-bin / SWE_BIN is not executable: ${explicitBin}`);
    }
    return path.resolve(explicitBin);
  }

  // Check local repo checkout build outputs first for seamless local development.
  const exe = process.platform === "win32" ? "swe.exe" : "swe";
  const repoRoot = path.resolve(__dirname, "..", "..", "..");
  for (const rel of [path.join("target", "release", exe), path.join("target", "debug", exe)]) {
    const candidate = path.join(repoRoot, rel);
    if (isExecutable(candidate)) return candidate;
  }

  const fromPath = findInPath("swe");
  if (fromPath) return fromPath;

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
    if (!child.killed) child.kill(sig);
  };
  process.on("SIGINT", () => forwardSignal("SIGINT"));
  process.on("SIGTERM", () => forwardSignal("SIGTERM"));

  child.on("exit", (code, signal) => {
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
