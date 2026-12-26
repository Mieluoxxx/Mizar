#!/usr/bin/env node
import {
  MIZAR_SDK_VERSION,
  ensureMizarBinary,
  resolveMizarBinary,
} from "./binary.js";

function printHelp(): void {
  console.log(`mizar-sdk ${MIZAR_SDK_VERSION}
Manage the Mizar bridge binary used by @moguw/mizar-sdk

Usage:
  mizar-sdk install [OPTIONS]
  mizar-sdk path [OPTIONS]

Commands:
  install                     Download and SHA-256 verify the matching mizar binary
  path                        Print the resolved mizar binary path if available

Options:
  --version <ver>             Mizar release version (default: ${MIZAR_SDK_VERSION})
  --release-base-url <url>    Override GitHub Releases base URL
  --cache-dir <dir>           Override SDK binary cache directory
  --force                     Re-download even if cached binary already exists
  -h, --help                  Print help and exit`);
}

function takeFlag(args: string[], index: number, flag: string): [string, number] {
  const val = args[index + 1];
  if (!val) {
    throw new Error(`Missing value for ${flag}`);
  }
  return [val, index + 1];
}

async function main(): Promise<void> {
  const args = process.argv.slice(2);
  const cmd = args[0];

  if (!cmd || cmd === "-h" || cmd === "--help") {
    printHelp();
    return;
  }

  let version: string | undefined;
  let releaseBaseUrl: string | undefined;
  let cacheDir: string | undefined;
  let force = false;

  for (let i = 1; i < args.length; i++) {
    const arg = args[i]!;
    if (arg === "-h" || arg === "--help") {
      printHelp();
      return;
    }
    if (arg === "--force") {
      force = true;
      continue;
    }
    if (arg === "--version") {
      [version, i] = takeFlag(args, i, "--version");
      continue;
    }
    if (arg.startsWith("--version=")) {
      version = arg.slice("--version=".length);
      continue;
    }
    if (arg === "--release-base-url") {
      [releaseBaseUrl, i] = takeFlag(args, i, "--release-base-url");
      continue;
    }
    if (arg.startsWith("--release-base-url=")) {
      releaseBaseUrl = arg.slice("--release-base-url=".length);
      continue;
    }
    if (arg === "--cache-dir") {
      [cacheDir, i] = takeFlag(args, i, "--cache-dir");
      continue;
    }
    if (arg.startsWith("--cache-dir=")) {
      cacheDir = arg.slice("--cache-dir=".length);
      continue;
    }
    throw new Error(`Unknown argument: ${arg}`);
  }

  if (cmd === "install") {
    const installedPath = await ensureMizarBinary({
      version,
      releaseBaseUrl,
      cacheDir,
      force,
    });
    console.log(installedPath);
    return;
  }

  if (cmd === "path") {
    const resolved = resolveMizarBinary({ version, cacheDir });
    if (!resolved) {
      console.error(
        `Mizar binary not found. Run "mizar-sdk install" or set MIZAR_BIN.`,
      );
      process.exit(1);
    }
    console.log(resolved.path);
    return;
  }

  throw new Error(`Unknown command "${cmd}". Run "mizar-sdk --help".`);
}

main().catch((err) => {
  console.error(err instanceof Error ? err.message : String(err));
  process.exit(1);
});
