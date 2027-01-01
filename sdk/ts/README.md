# @moguw/mizar-sdk

Official zero-runtime-dependency TypeScript SDK for driving the Mizar long-lived `mizar bridge` process over strictly `\n`-delimited NDJSON JSON-RPC 2.0 (`protocolVersion: "3.0"`).

## Installation

Install the npm package matching your released CLI. Check that `mizar bridge --protocol-version` prints `3.0` before using the examples below.

```sh
version=$(mizar --version | awk '{print $2}')
pnpm add "@moguw/mizar-sdk@${version}"
```

Prebuilt downloads support Apple Silicon with native arm64 Node.js and Linux on x64 or arm64. For a local source build, set `MIZAR_BIN` to the executable path.

Pre-download and SHA-256 verify the matching `mizar` binary for your platform:

```sh
pnpm exec mizar-sdk install
```

## Quick Start

Configure a provider before starting the Bridge, or pass `mock: true` for an offline demo. Missing routes no longer select a mock automatically. `reloadRouter` replaces the provider table; pass a nonempty `providers` object with `api`, `name` and `authHeader` as applicable. After reloading, query `runtime.info` for the current provider and model rather than reusing the startup handshake.

```ts
import { MizarClient, ensureMizarBinary } from "@moguw/mizar-sdk";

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
await client.appendNotice({ sessionId, source: "workspace", text: "Branch: main" });
const off = client.on("agent.text_delta", (ev) => process.stdout.write(ev.text));

const turn = await client.runTurnAndWait({ sessionId, input: "Summarize README.md" });
if (turn.canResume) {
  await client.resumeTurnAndWait({ sessionId });
}
off();

const history = await client.getSessionHistory(sessionId);
for (const message of history.messages ?? []) {
  if (message.role === "context") console.log(message.source, message.content);
}
await client.stop();
```

Set `noInstructions: true` in `MizarClient` to start the Bridge with `--no-instructions`. This skips automatic global and project instruction files for that process. It preserves the configured model, session persistence and sections supplied through `setPromptSection`. With the option omitted, the Bridge honors `instructions.enabled` in `settings.json`. Using `isolated: true` alone still allows project instructions.

The CLI and SDK use Bridge protocol 3.0. Install the same release of the CLI and `@moguw/mizar-sdk`. `start()` verifies both the protocol major and the exact `bridgeVersion` before exposing `bridge.ready`. An optional leading `v` is accepted. Setting `opts.version` cannot override the SDK release. With `isolated: true` sessions stay in memory even when a sessions directory is supplied. `llmComplete` accepts optional `toolChoice: "auto" | "none"`. For a budget-limited turn, listen for `agent.turn_notice` and read the final text from `agent.turn_end.text` when `reason` is `max_steps`. Send another turn with the same session ID to continue with a new budget.

`runTurn` and `resumeTurn` return `{ runId, sessionId }`; their `agent.turn_start` and `agent.turn_end` notifications carry that same `runId`. `runTurnAndWait` and `resumeTurnAndWait` match only that `runId`, so they are unaffected by other turns. Turns started by queued follow-ups or background-job wakeups use `trigger: "wakeup"` and `runId: null`.

## Migrating to Bridge 3.0

- Switch on `HistoryMessage.role` when rendering history. Notices, handoff summaries and included Bash output now have `role: "context"`, with `source`, `content` and optional `images`. A `user` message represents user input. The Bridge applies this mapping when it reads existing JSONL sessions, including paginated or unloaded history.
- `appendNotice` still takes `text`. For a stateless request, `llmComplete` accepts `{ role: "context", source: "workspace", content: "Branch: main" }`. Both require a nonblank source. Treat it as a label only. Hosts cannot set the runtime-only `developer` role through either method.
- Discard cached history from Bridge 2.x. JSON-RPC frames still use `"jsonrpc": "2.0"`.

## Host Capabilities

- **53 Forward RPCs & 25 Push Events**: Covers runtime lifecycle, model routing (`reloadRouter`, `llmComplete`), dynamic prompt sections (`setPromptSection` / `removePromptSection`), dynamic host tools (`registerTool` / `unregisterTool` / reverse `setToolInvokeHandler` with `yieldTurn`), turn recovery (`resumeTurn` / `resumeTurnAndWait` with `agent.turn_end.canResume`), inbox tracking (`turn.steer`, `turn.followup`, `agent.inbox_inserted` / `agent.inbox_deferred` / `agent.inbox_claimed` / `agent.inbox_discarded`), MCP lifecycle & atomic editing (`reloadMcp` / `mcpStatus` / `addMcpServer` / `removeMcpServer` / `enableMcpServer` / `disableMcpServer` / `probeMcpServers`), Agent Plugins & trust (`pluginsStatus` / `reloadPlugins` / `trustStatus` / `approveTrust` / `revokeTrust`), skills & trajectory (`listSkills` / `exportTrajectory`), runtime tuning (`setCodemodeConfig` / `setHooksConfig`), persistent subagents (`listSubagents` / `spawnSubagent` / `sendSubagentMessage` / `stopSubagent` + `subagent.changed`), and scheduled reminders (`createSchedule` / `listSchedules` / `cancelSchedule` + `schedule.changed`).
- **Multi-Session Isolation & Kernel Redaction**: Call `configureSession` per session to isolate `cwd`, `restrictToWorkspace`, `extraDirs`, `env`, and `secretEnv` (scrubbed by `ToolRuntime` into `[secret:<KEY>]` across outputs, stream previews, and diagnostics, never written to disk).
- **Delta Policies, Mid-Turn Steer & Lifecycle**: Toggle tools incrementally with `setSessionToolPolicy`, inject mid-turn instructions via `steerTurn`, queue a next turn via `followupTurn`, append notices via `appendNotice`, paginate or cold-read history with `getSessionHistory` (`beforeSeq` / `ifVersion`), monitor/tune context handoff (`getContextPressure` / `getHandoffConfig` / `setHandoffConfig`), inspect sealed chapters (`listSessionSegments` / `readSessionSegment`), and flush + release OS `flock` leases on idle sessions with `unloadSession`.

## Turns, Inbox & Wakeups

Bridge exposes one flat lifecycle for human, resumed, and automatically woken turns. The legacy `turn.completed` and `agent.steer_returned` events are gone:

- `turn.run`, `turn.resume`, `turn.steer`, `turn.followup`, `session.configure`, `session.set_tool_policy`, and `tools.set_session_active` reject subagent IDs with `rpc.forbidden`, including after a restart. To continue a subagent, call `subagent.send` with the parent's `sessionId` and the child's `id`.
- `turn.run` starts an explicit turn and rejects an active session with `session_busy`; it returns `{ runId, sessionId }`.
- `turn.resume` continues a recoverable interrupted turn without adding a user message and returns a new response `runId` for that resume request.
- `turn.steer` injects a user message at the next step boundary. If the turn is already closing or in maintenance, the message moves to the next turn and wakes the session.
- `turn.followup` always queues a user message for the next turn and wakes an idle session. It returns `{ accepted: true, messageId }`, as does `turn.steer`.
- `turn.cancel` interrupts the active turn while retaining queued inbox messages.
- `agent.turn_start` carries `trigger: "user" | "resume" | "wakeup"` and `runId: string | null`. Explicit `turn.run` / `turn.resume` events use the response `runId`; all other turns use `null`.
- `agent.turn_end` carries the same `runId`, plus `reason`, `text`, `steps`, `usage`, `lastStepOutcome`, `canResume`, and sanitized `errorDetail` (or `null`).
- `agent.inbox_deferred` carries `sessionId` and `messageIds`. Move those pending steers to the front of `next_turn` in the given order. Their IDs remain valid for `removeInboxMessage`.
- `agent.inbox_inserted` (`messageId`, `lane`, `source`), `agent.inbox_claimed` (`messageId`, `source`, `turn`), and `agent.inbox_discarded` (`messageIds`, `reason: removed | cancelled | session_closed | hook_denied`) track queued messages end to end. `agent.steer_applied` still fires when a user steer is injected into an active turn.

## Background jobs

In coding mode, subscribe before starting a turn to track Bash jobs across turns. Each event includes the session ID and a redacted snapshot. The `job` tool reads log pages using absolute byte offsets. When a job finishes, Mizar injects its notification into the active turn or lets Bridge auto-wake an idle session; wakeup turns have `agent.turn_start.trigger === "wakeup"` and `runId === null`. Unloading the session or stopping the Bridge stops its jobs.

```ts
const offStart = client.on("job.started", ({ sessionId, job }) => {
  console.log(sessionId, job.id, job.label);
});
const offFinish = client.on("job.finished", ({ sessionId, job }) => {
  console.log(sessionId, job.id, job.status, job.exitCode, job.durationMs);
});
```

## Handoff & Sealed Segments

`mizar bridge` follows host isolation: it does not inherit `handoff.*` overrides from `settings.json`, and `setHandoffConfig()` updates in-memory runtime state only (non-persistent). Hosts with user-saved preferences should call `setHandoffConfig()` after `client.start()`.

```ts
// Inspect or tune in-memory handoff runtime config
const current = await client.getHandoffConfig();
await client.setHandoffConfig({
  enabled: true,
  autoHandoff: true,
  maxContextTokens: 128_000,
  idleSealMinutes: 60,
  idleSealMinTokens: 20_000,
});

// Subscribe to full handoff lifecycle events
client.on("handoff.start", (ev) => console.log("handoff start:", ev.trigger));
client.on("handoff.progress", (ev) => console.log("handoff delta:", ev.deltaChars));
client.on("handoff.end", (ev) => console.log("handoff end:", ev.segmentId, ev.outcome));

// List and read sealed segments (works both while resident and after unloadSession)
const { segments } = await client.listSessionSegments({ sessionId });
if (segments.length > 0) {
  const seg = await client.readSessionSegment({
    sessionId,
    segmentId: segments[0].id,
    detail: "full", // "default" | "tools" | "full"
  });
  console.log(seg.meta, seg.digest, seg.content);
}
```

## Binary Discovery Order

`resolveMizarBinary()` (and `MizarClient.start()`) resolves the `mizar` executable in this order:

1. `opts.binaryPath` (throws if missing)
2. `MIZAR_BIN` environment variable (throws if missing)
3. Cached version-matched binary (`$MIZAR_HOME/cache/sdk/v<version>/mizar`, or `~/.mizar/cache/sdk/v<version>/mizar`)
4. `mizar` executable on `PATH`

If `autoDownload: true` is passed to `MizarClient` and no binary is found, `ensureMizarBinary()` downloads and verifies the matching release archive automatically.
