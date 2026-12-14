import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import {
  accessSync,
  chmodSync,
  constants,
  existsSync,
  mkdirSync,
  mkdtempSync,
  renameSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { createRequire } from "node:module";
import os from "node:os";
import path from "node:path";

import type { MizarBinaryResolution } from "./types.js";

const require = createRequire(import.meta.url);
const pkg = require("../package.json") as { version: string };

export const MIZAR_SDK_VERSION: string = pkg.version;
export const SUPPORTED_PROTOCOL_MAJOR = 1;
export const DEFAULT_RELEASE_BASE_URL = "https://github.com/Mieluoxxx/Mizar";

export interface ResolveMizarBinaryOptions {
  binaryPath?: string;
  version?: string;
  cacheDir?: string;
}

export interface EnsureMizarBinaryOptions {
  version?: string;
  releaseBaseUrl?: string;
  cacheDir?: string;
  force?: boolean;
}

export function normalizeVersion(version: string): string {
  return version.trim().replace(/^v/, "");
}

export function parseProtocolMajor(version: string): number | null {
  const trimmed = version.trim();
  if (!trimmed) {
    return null;
  }
  const majorStr = trimmed.split(".")[0];
  if (!majorStr || !/^\d+$/.test(majorStr)) {
    return null;
  }
  const major = Number(majorStr);
  return Number.isSafeInteger(major) ? major : null;
}

export function resolveTargetTriple(
  platform: NodeJS.Platform = process.platform,
  arch: string = process.arch,
): string {
  if (platform === "darwin" && arch === "arm64") {
    return "aarch64-apple-darwin";
  }
  if (platform === "darwin" && arch === "x64") {
    throw new Error(
      "macOS downloads require Apple Silicon and native arm64 Node.js. For an existing build, set MIZAR_BIN.",
    );
  }
  if (platform === "linux" && arch === "x64") {
    return "x86_64-unknown-linux-gnu";
  }
  if (platform === "linux" && arch === "arm64") {
    return "aarch64-unknown-linux-gnu";
  }
  throw new Error(
    `Unsupported platform "${platform}/${arch}". Supported targets: darwin/arm64, linux/x64, linux/arm64.`,
  );
}

export function resolveDefaultCacheDir(): string {
  const mizarHome = process.env.MIZAR_HOME?.trim() || path.join(os.homedir(), ".mizar");
  return path.join(mizarHome, "cache", "sdk");
}

export function resolveCachedBinaryPath(
  version: string = MIZAR_SDK_VERSION,
  cacheDir: string = resolveDefaultCacheDir(),
): string {
  return path.join(cacheDir, `v${normalizeVersion(version)}`, "mizar");
}

function isExecutableFile(filePath: string): boolean {
  try {
    const st = statSync(filePath);
    if (!st.isFile()) {
      return false;
    }
    accessSync(filePath, constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

function findOnPath(binName: string): string | null {
  const pathEnv = process.env.PATH;
  if (!pathEnv) {
    return null;
  }
  for (const dir of pathEnv.split(path.delimiter)) {
    if (!dir) {
      continue;
    }
    const candidate = path.join(dir, binName);
    if (isExecutableFile(candidate)) {
      return candidate;
    }
  }
  return null;
}

export function resolveMizarBinary(
  opts?: ResolveMizarBinaryOptions,
): MizarBinaryResolution | null {
  if (opts?.binaryPath !== undefined) {
    if (!existsSync(opts.binaryPath)) {
      throw new Error(`Configured Mizar binaryPath does not exist: "${opts.binaryPath}"`);
    }
    return { path: opts.binaryPath, source: "explicit" };
  }

  const envBin = process.env.MIZAR_BIN?.trim();
  if (envBin) {
    if (!existsSync(envBin)) {
      throw new Error(`MIZAR_BIN points to missing path: "${envBin}"`);
    }
    return { path: envBin, source: "env" };
  }

  const cached = resolveCachedBinaryPath(
    opts?.version ?? MIZAR_SDK_VERSION,
    opts?.cacheDir ?? resolveDefaultCacheDir(),
  );
  if (isExecutableFile(cached)) {
    return { path: cached, source: "cache" };
  }

  const fromPath = findOnPath("mizar");
  if (fromPath) {
    return { path: fromPath, source: "path" };
  }

  return null;
}

function parseChecksumForFile(checksumsText: string, filename: string): string {
  for (const rawLine of checksumsText.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line) {
      continue;
    }
    const match = /^([0-9a-fA-F]{64})\s+\*?(.+)$/.exec(line);
    if (!match) {
      continue;
    }
    const digest = match[1]!.toLowerCase();
    const entry = path.basename(match[2]!.trim());
    if (entry === filename) {
      return digest;
    }
  }
  throw new Error(`Checksum for "${filename}" not found in checksums.txt`);
}

async function fetchBuffer(url: string): Promise<Buffer> {
  const res = await fetch(url, { redirect: "follow" });
  if (!res.ok) {
    throw new Error(`Failed to fetch ${url}: HTTP ${res.status} ${res.statusText}`);
  }
  return Buffer.from(await res.arrayBuffer());
}

export async function ensureMizarBinary(
  opts?: EnsureMizarBinaryOptions,
): Promise<string> {
  const ver = normalizeVersion(opts?.version ?? MIZAR_SDK_VERSION);
  const tag = `v${ver}`;
  const cacheDir = opts?.cacheDir ?? resolveDefaultCacheDir();
  const dest = resolveCachedBinaryPath(ver, cacheDir);

  if (!opts?.force && isExecutableFile(dest)) {
    return dest;
  }

  const target = resolveTargetTriple();
  const archive = `mizar-${tag}-${target}.tar.gz`;
  const base = (
    opts?.releaseBaseUrl ??
    process.env.MIZAR_RELEASE_BASE_URL ??
    DEFAULT_RELEASE_BASE_URL
  )
    .trim()
    .replace(/\/+$/, "");

  const checksumsUrl = `${base}/releases/download/${tag}/checksums.txt`;
  const archiveUrl = `${base}/releases/download/${tag}/${archive}`;

  const checksumsBuf = await fetchBuffer(checksumsUrl);
  const expectedSha256 = parseChecksumForFile(checksumsBuf.toString("utf8"), archive);
  const archiveBuf = await fetchBuffer(archiveUrl);

  const actualSha256 = createHash("sha256").update(archiveBuf).digest("hex");
  if (actualSha256 !== expectedSha256) {
    throw new Error(
      `SHA-256 mismatch for ${archive}: expected ${expectedSha256}, got ${actualSha256}`,
    );
  }

  const parentDir = path.dirname(dest);
  mkdirSync(parentDir, { recursive: true });
  const stagingDir = mkdtempSync(path.join(parentDir, ".mizar-sdk-stage-"));

  try {
    const archivePath = path.join(stagingDir, archive);
    writeFileSync(archivePath, archiveBuf);
    execFileSync("tar", ["-xzf", archivePath, "-C", stagingDir], {
      stdio: "pipe",
    });

    const extracted = path.join(stagingDir, `mizar-${tag}-${target}`, "mizar");
    if (!existsSync(extracted)) {
      throw new Error(`Extracted archive did not contain "${extracted}"`);
    }
    chmodSync(extracted, 0o755);

    const protoOut = execFileSync(extracted, ["bridge", "--protocol-version"], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    }).trim();
    const major = parseProtocolMajor(protoOut);
    if (major !== SUPPORTED_PROTOCOL_MAJOR) {
      throw new Error(
        `Downloaded mizar binary supports bridge protocol "${protoOut}", expected major ${SUPPORTED_PROTOCOL_MAJOR}`,
      );
    }

    const tmpDest = path.join(parentDir, `.mizar.tmp.${process.pid}.${Date.now()}`);
    renameSync(extracted, tmpDest);
    renameSync(tmpDest, dest);
    return dest;
  } finally {
    rmSync(stagingDir, { recursive: true, force: true });
  }
}
