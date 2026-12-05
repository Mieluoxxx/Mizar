# @mizar/sdk

Official zero-runtime-dependency TypeScript SDK for driving the Mizar long-lived `mizar bridge` process over strictly `\n`-delimited NDJSON JSON-RPC 2.0 (`protocolVersion: "1.0"`).

## Installation

Install directly from a Mizar GitHub Release tarball (for example `v0.2.8`):

```sh
pnpm add https://github.com/Mieluoxxx/Mizar/releases/download/v0.2.8/mizar-sdk-v0.2.8.tgz
```

Pre-download and SHA-256 verify the matching `mizar` binary for your platform:

```sh
pnpm exec mizar-sdk install
```

## Quick Start

```ts
import { MizarClient, ensureMizarBinary } from "@mizar/sdk";

await ensureMizarBinary();

const client = new MizarClient({
  workspace: process.cwd(),
  onUnexpectedExit: ({ code, signal }) => {
    console.error(`mizar bridge exited unexpectedly: code=${code} signal=${signal}`);
  },
});

const ready = await client.start();
console.log("Bridge ready:", ready.protocolVersion, ready.activeProvider);

const { sessionId } = await client.createSession({ title: "demo" });
const off = client.on("agent.text_delta", (ev) => process.stdout.write(ev.text));

await client.runTurnAndWait({ sessionId, input: "Summarize README.md" });
off();
await client.stop();
```

## Binary Discovery Order

`resolveMizarBinary()` (and `MizarClient.start()`) resolves the `mizar` executable in this order:

1. `opts.binaryPath` (throws if missing)
2. `MIZAR_BIN` environment variable (throws if missing)
3. Cached version-matched binary (`$MIZAR_HOME/cache/sdk/v<version>/mizar`, or `~/.mizar/cache/sdk/v<version>/mizar`)
4. `mizar` executable on `PATH`

If `autoDownload: true` is passed to `MizarClient` and no binary is found, `ensureMizarBinary()` downloads and verifies the matching release archive automatically.
