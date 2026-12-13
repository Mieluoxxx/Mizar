# @mizar/sdk

Official zero-runtime-dependency TypeScript SDK for driving the Mizar long-lived `mizar bridge` process over strictly `\n`-delimited NDJSON JSON-RPC 2.0 (`protocolVersion: "1.0"`).

## Installation

Install directly from a Mizar GitHub Release tarball (for example `v0.3.0`):

```sh
pnpm add https://github.com/Mieluoxxx/Mizar/releases/download/v0.3.0/mizar-sdk-v0.3.0.tgz
```

Pre-download and SHA-256 verify the matching `mizar` binary for your platform:

```sh
pnpm exec mizar-sdk install
```

## Quick Start

Configure a provider before starting the Bridge, or pass `mock: true` for an offline demo. Missing routes no longer select a mock automatically. `reloadRouter` replaces the provider table; pass a nonempty `providers` object with `api`, `name` and `authHeader` as applicable. After reloading, query `runtime.info` for the current provider and model rather than reusing the startup handshake.

```ts
import { MizarClient, ensureMizarBinary } from "@mizar/sdk";

await ensureMizarBinary();

const client = new MizarClient({
  workspace: process.cwd(),
  toolsMode: "coding", // "none" | "coding"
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

The CLI still speaks protocol 1.0. With `isolated: true` sessions stay in memory even when a sessions directory is supplied. `llmComplete` accepts optional `toolChoice: "auto" | "none"`. For a budget-limited turn, listen for `agent.turn_notice` and keep the handoff in `turn.completed.text` when the reason is `max_steps`. Send another turn with the same session ID to continue with a new budget.

## Host Capabilities

- **27 Forward RPCs & 15 Push Events**: Covers runtime lifecycle, model routing (`reloadRouter`, `llmComplete`), dynamic prompt sections (`setPromptSection` / `removePromptSection`), dynamic host tools (`registerTool` / `unregisterTool` / reverse `setToolInvokeHandler` with `yieldTurn`), and MCP management (`reloadMcp` / `mcpStatus`).
- **Multi-Session Isolation & Kernel Redaction**: Call `configureSession` per session to isolate `cwd`, `restrictToWorkspace`, `extraDirs`, `env`, and `secretEnv` (scrubbed by `ToolRuntime` into `[secret:<KEY>]` across outputs, stream previews, and diagnostics, never written to disk).
- **Delta Policies, Mid-Turn Steer & Lifecycle**: Toggle tools incrementally with `setSessionToolPolicy`, inject mid-turn instructions via `steerTurn`, append notices via `appendNotice`, paginate or cold-read history with `getSessionHistory` (`beforeSeq` / `ifVersion`), monitor or tune context handoff (`getContextPressure` / `setHandoffConfig`), and flush + release OS `flock` leases on idle sessions with `unloadSession`.

## Binary Discovery Order

`resolveMizarBinary()` (and `MizarClient.start()`) resolves the `mizar` executable in this order:

1. `opts.binaryPath` (throws if missing)
2. `MIZAR_BIN` environment variable (throws if missing)
3. Cached version-matched binary (`$MIZAR_HOME/cache/sdk/v<version>/mizar`, or `~/.mizar/cache/sdk/v<version>/mizar`)
4. `mizar` executable on `PATH`

If `autoDownload: true` is passed to `MizarClient` and no binary is found, `ensureMizarBinary()` downloads and verifies the matching release archive automatically.
