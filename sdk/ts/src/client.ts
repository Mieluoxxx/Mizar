import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";

import {
  MIZAR_SDK_VERSION,
  SUPPORTED_PROTOCOL_MAJOR,
  ensureMizarBinary,
  normalizeVersion,
  parseProtocolMajor,
  resolveMizarBinary,
} from "./binary.js";
import { attachNdjsonReader } from "./ndjson.js";
import type {
  AgentTurnEndEvent,
  BridgeEventMap,
  BridgeEventName,
  BridgeReadyEvent,
  BridgeToolsMode,
  CompactReport,
  HandoffConfigResponse,
  HandoffSetConfigParams,
  ContextPressureReport,
  DynamicToolSpec,
  ErrorDiagnostic,
  JsonRpcErrorObject,
  JsonRpcId,
  JsonRpcNotification,
  JsonRpcRequest,
  JsonRpcResponse,
  LlmCompleteParams,
  LlmCompleteResponse,
  CodemodeConfigResponse,
  CodemodeSetConfigParams,
  HooksConfigResponse,
  HooksSetConfigParams,
  McpConfigEditResponse,
  McpConfigScope,
  McpProbeResponse,
  McpReloadParams,
  McpRemoveResponse,
  McpSaveParams,
  McpServerStatus,
  McpSetEnabledResponse,
  PluginSnapshot,
  ProviderInfo,
  RuntimeInfoResponse,
  ScheduleCreateParams,
  ScheduleInfo,
  SkillsListResponse,
  SubagentListResponse,
  SubagentSpawnParams,
  TrajectoryExportParams,
  TrajectoryExportResponse,
  TrustRevokeResult,
  TrustStatusResult,
  SessionAppendNoticeParams,
  SessionAppendNoticeResponse,
  SessionConfigureParams,
  SessionConfigureResponse,
  SessionContextPressureParams,
  SessionCreateParams,
  SessionHeader,
  SessionHistoryParams,
  SessionHistoryResponse,
  SessionListSegmentsParams,
  SessionListSegmentsResponse,
  SessionReadSegmentParams,
  SessionReadSegmentResponse,
  SessionSetToolPolicyParams,
  SessionUnloadResponse,
  ToolInvokeHandler,
  ToolInvokeRequest,
  ToolRuntimeInfo,
  TurnFollowupParams,
  TurnFollowupResponse,
  TurnResumeParams,
  TurnRunAck,
  TurnRunParams,
  TurnSteerParams,
  TurnSteerResponse,
  UnexpectedExitInfo,
} from "./types.js";

function parseErrorDiagnostic(data: unknown): ErrorDiagnostic | undefined {
  if (typeof data !== "object" || data === null) return undefined;
  const record = data as Record<string, unknown>;
  if (typeof record.traceId !== "string" || typeof record.code !== "string") {
    return undefined;
  }
  return data as ErrorDiagnostic;
}

export class MizarRpcError extends Error {
  readonly code: number;
  readonly data?: unknown;
  readonly diagnostic?: ErrorDiagnostic;

  constructor(err: JsonRpcErrorObject) {
    super(err.message);
    this.name = "MizarRpcError";
    this.code = err.code;
    this.data = err.data;
    this.diagnostic = parseErrorDiagnostic(err.data);
  }
}

export interface MizarClientOptions {
  binaryPath?: string;
  autoDownload?: boolean;
  version?: string;
  releaseBaseUrl?: string;
  cacheDir?: string;
  workspace: string;
  sessionsDir?: string | "none";
  isolated?: boolean;
  /** Skip automatic global and project instruction discovery for this Bridge process. */
  noInstructions?: boolean;
  mock?: boolean;
  toolsMode?: BridgeToolsMode;
  identity?: string;
  identityFile?: string;
  personality?: string;
  env?: Record<string, string | undefined>;
  requestTimeoutMs?: number;
  onStderr?: (line: string) => void;
  onUnexpectedExit?: (info: UnexpectedExitInfo) => void;
}

interface PendingRpc {
  resolve: (value: unknown) => void;
  reject: (err: Error) => void;
  timer: NodeJS.Timeout;
}

type EventListener = (payload: unknown) => void;
type AnyEventListener = (event: { event: string; payload: unknown }) => void;
type UnexpectedExitListener = (info: UnexpectedExitInfo) => void;

export class MizarClient {
  private readonly opts: MizarClientOptions;
  private proc: ChildProcessWithoutNullStreams | null = null;
  private stopStdoutReader: (() => void) | null = null;
  private stopStderrReader: (() => void) | null = null;
  private nextId = 1;
  private stopping = false;
  private readonly pending = new Map<string, PendingRpc>();
  private readonly listeners = new Map<string, Set<EventListener>>();
  private readonly anyListeners = new Set<AnyEventListener>();
  private readonly unexpectedExitListeners = new Set<UnexpectedExitListener>();
  private toolInvokeHandler: ToolInvokeHandler | null = null;
  private readyInfo: BridgeReadyEvent | null = null;

  constructor(opts: MizarClientOptions) {
    this.opts = opts;
  }

  get ready(): BridgeReadyEvent | null {
    return this.readyInfo;
  }

  setToolInvokeHandler(handler: ToolInvokeHandler | null): void {
    this.toolInvokeHandler = handler;
  }

  on<K extends BridgeEventName>(
    event: K,
    listener: (payload: BridgeEventMap[K]) => void,
  ): () => void {
    let set = this.listeners.get(event);
    if (!set) {
      set = new Set();
      this.listeners.set(event, set);
    }
    const wrapped = listener as EventListener;
    set.add(wrapped);
    return () => {
      set?.delete(wrapped);
    };
  }

  onAny(listener: AnyEventListener): () => void {
    this.anyListeners.add(listener);
    return () => {
      this.anyListeners.delete(listener);
    };
  }

  onUnexpectedExit(listener: UnexpectedExitListener): () => void {
    this.unexpectedExitListeners.add(listener);
    return () => {
      this.unexpectedExitListeners.delete(listener);
    };
  }

  async start(): Promise<BridgeReadyEvent> {
    if (this.proc) {
      throw new Error("MizarClient is already running");
    }

    this.stopping = false;
    this.readyInfo = null;
    if (this.opts.version !== undefined && normalizeVersion(this.opts.version) !== MIZAR_SDK_VERSION) {
      throw new Error(
        `Requested mizar version "${this.opts.version}" does not match @moguw/mizar-sdk ${MIZAR_SDK_VERSION}. Install matching versions.`,
      );
    }

    let resolved = resolveMizarBinary({
      binaryPath: this.opts.binaryPath,
      version: this.opts.version,
      cacheDir: this.opts.cacheDir,
    });

    if (!resolved) {
      if (this.opts.autoDownload) {
        const downloaded = await ensureMizarBinary({
          version: this.opts.version ?? MIZAR_SDK_VERSION,
          releaseBaseUrl: this.opts.releaseBaseUrl,
          cacheDir: this.opts.cacheDir,
        });
        resolved = { path: downloaded, source: "cache" };
      } else {
        throw new Error(
          `Mizar binary not found. Run "mizar-sdk install" (or set MIZAR_BIN / opts.binaryPath / autoDownload: true).`,
        );
      }
    }

    const args = ["bridge", "--workspace", this.opts.workspace];
    if (this.opts.sessionsDir !== undefined) {
      args.push("--sessions-dir", this.opts.sessionsDir);
    }
    if (this.opts.isolated) {
      args.push("--isolated");
    }
    if (this.opts.noInstructions) {
      args.push("--no-instructions");
    }
    if (this.opts.mock) {
      args.push("--mock");
    }
    if (this.opts.toolsMode !== undefined) {
      args.push("--tools-mode", this.opts.toolsMode);
    }
    if (this.opts.identity !== undefined) {
      args.push("--identity", this.opts.identity);
    }
    if (this.opts.identityFile !== undefined) {
      args.push("--identity-file", this.opts.identityFile);
    }
    if (this.opts.personality !== undefined) {
      args.push("--personality", this.opts.personality);
    }

    const proc = spawn(resolved.path, args, {
      stdio: ["pipe", "pipe", "pipe"],
      env: { ...process.env, ...this.opts.env },
    });
    this.proc = proc;

    const readyPromise = new Promise<BridgeReadyEvent>((resolve, reject) => {
      let settled = false;

      let mismatch: Error | undefined;
      const acceptReady = (ev: BridgeReadyEvent): boolean => {
        if (settled || mismatch) return false;
        if (typeof ev?.protocolVersion !== "string" ||
            parseProtocolMajor(ev.protocolVersion) !== SUPPORTED_PROTOCOL_MAJOR) {
          mismatch = new Error(
            `Incompatible mizar bridge protocolVersion "${ev?.protocolVersion}"; expected ${SUPPORTED_PROTOCOL_MAJOR}.x`,
          );
        } else if (typeof ev.bridgeVersion !== "string" ||
                   normalizeVersion(ev.bridgeVersion) !== MIZAR_SDK_VERSION) {
          mismatch = new Error(
            `mizar bridge ${ev.bridgeVersion ?? "(unknown)"} at "${resolved.path}" does not match @moguw/mizar-sdk ${MIZAR_SDK_VERSION}. Install matching versions or set MIZAR_BIN to the matching binary.`,
          );
        }
        if (mismatch) {
          // Reject after exit cleanup so the caller can retry start() immediately.
          this.stopping = true;
          proc.kill("SIGTERM");
          const timer = setTimeout(() => proc.kill("SIGKILL"), 2000);
          proc.once("exit", () => clearTimeout(timer));
          return false;
        }
        settled = true;
        this.readyInfo = ev;
        resolve(ev);
        return true;
      };
      this.stopStdoutReader = attachNdjsonReader(proc.stdout, (line) => {
        if (!mismatch) this.handleStdoutLine(line, acceptReady);
      });

      proc.once("error", (err) => {
        // A failed spawn emits error and close, but may never emit exit.
        if (proc.pid === undefined && this.proc === proc) {
          this.cleanupReaders();
          this.proc = null;
          this.rejectAllPending(err);
        }
        if (!settled) {
          settled = true;
          reject(err);
        }
      });

      proc.once("exit", (code, signal) => {
        const exitErr = new Error(`mizar bridge exited (code=${code}, signal=${signal})`);
        this.rejectAllPending(exitErr);
        this.cleanupReaders();
        if (this.proc === proc) {
          this.readyInfo = null;
          this.proc = null;
        }

        if (!settled) {
          settled = true;
          reject(
            mismatch ?? new Error(
              `mizar bridge exited before ready (code=${code}, signal=${signal})`,
            ),
          );
          return;
        }

        if (!this.stopping) {
          const info: UnexpectedExitInfo = { code, signal };
          this.opts.onUnexpectedExit?.(info);
          for (const listener of this.unexpectedExitListeners) {
            listener(info);
          }
        }
      });
    });

    if (this.opts.onStderr) {
      this.stopStderrReader = attachNdjsonReader(proc.stderr, (line) => {
        if (line.length > 0) {
          this.opts.onStderr?.(line);
        }
      });
    } else {
      proc.stderr.resume();
    }

    return readyPromise;
  }

  async stop(): Promise<void> {
    if (!this.proc) {
      return;
    }
    const proc = this.proc;
    this.stopping = true;
    this.readyInfo = null;

    try {
      await Promise.race([
        this.call("runtime.shutdown"),
        new Promise<void>((resolve) => setTimeout(resolve, 1500)),
      ]);
    } catch {
    }

    if (this.proc === proc && proc.exitCode === null && proc.signalCode === null) {
      proc.kill("SIGTERM");
      await new Promise<void>((resolve) => {
        const timer = setTimeout(() => {
          if (proc.exitCode === null && proc.signalCode === null) {
            proc.kill("SIGKILL");
          }
          resolve();
        }, 2000);
        proc.once("exit", () => {
          clearTimeout(timer);
          resolve();
        });
      });
    }

    this.cleanupReaders();
  }

  private cleanupReaders(): void {
    this.stopStdoutReader?.();
    this.stopStdoutReader = null;
    this.stopStderrReader?.();
    this.stopStderrReader = null;
  }

  private handleStdoutLine(line: string, acceptReady: (ev: BridgeReadyEvent) => boolean): void {
    const trimmed = line.trim();
    if (!trimmed) {
      return;
    }

    let msg: Partial<JsonRpcRequest & JsonRpcResponse & JsonRpcNotification>;
    try {
      msg = JSON.parse(trimmed) as typeof msg;
    } catch (err) {
      this.opts.onStderr?.(
        `[@moguw/mizar-sdk] malformed JSON line from bridge: ${String(err)}`,
      );
      return;
    }

    if (typeof msg.method === "string") {
      if (msg.id !== undefined && msg.id !== null) {
        void this.handleReverseRequest(msg.id, msg.method, msg.params);
      } else {
        if (msg.method === "bridge.ready" && !acceptReady(msg.params as BridgeReadyEvent)) return;
        this.emitNotification(msg.method, msg.params);
      }
      return;
    }

    if (msg.id !== undefined && msg.id !== null) {
      const key = String(msg.id);
      const entry = this.pending.get(key);
      if (!entry) {
        return;
      }
      this.pending.delete(key);
      clearTimeout(entry.timer);
      if (msg.error) {
        entry.reject(new MizarRpcError(msg.error));
      } else {
        entry.resolve(msg.result);
      }
    }
  }

  private emitNotification(method: string, params: unknown): void {
    const set = this.listeners.get(method);
    if (set) {
      for (const fn of set) {
        fn(params);
      }
    }
    for (const fn of this.anyListeners) {
      fn({ event: method, payload: params });
    }
  }

  private async handleReverseRequest(
    id: JsonRpcId,
    method: string,
    params: unknown,
  ): Promise<void> {
    if (method !== "tool.invoke") {
      this.sendRaw({
        jsonrpc: "2.0",
        id,
        error: { code: -32601, message: `unsupported reverse method: ${method}` },
      });
      return;
    }

    if (!this.toolInvokeHandler) {
      this.sendRaw({
        jsonrpc: "2.0",
        id,
        error: { code: -32002, message: "no toolInvokeHandler registered in @moguw/mizar-sdk client" },
      });
      return;
    }

    try {
      const result = await this.toolInvokeHandler(params as ToolInvokeRequest);
      this.sendRaw({
        jsonrpc: "2.0",
        id,
        result,
      });
    } catch (err) {
      this.sendRaw({
        jsonrpc: "2.0",
        id,
        result: {
          text: err instanceof Error ? err.message : String(err),
          isError: true,
        },
      });
    }
  }

  private sendRaw(payload: unknown): void {
    if (!this.proc || !this.proc.stdin.writable) {
      throw new Error("mizar bridge process is not running");
    }
    this.proc.stdin.write(`${JSON.stringify(payload)}\n`);
  }

  private rejectAllPending(err: Error): void {
    for (const [key, entry] of this.pending.entries()) {
      clearTimeout(entry.timer);
      entry.reject(err);
      this.pending.delete(key);
    }
  }

  async call<T = unknown>(method: string, params?: unknown): Promise<T> {
    if (!this.proc) {
      throw new Error("MizarClient is not started");
    }
    if (!this.readyInfo && method !== "runtime.shutdown") {
      throw new Error("MizarClient is waiting for a compatible Bridge");
    }
    const id = String(this.nextId++);
    const timeoutMs = this.opts.requestTimeoutMs ?? 60_000;
    return new Promise<T>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`RPC call "${method}" timed out after ${timeoutMs}ms`));
      }, timeoutMs);

      this.pending.set(id, {
        resolve: resolve as (v: unknown) => void,
        reject,
        timer,
      });

      try {
        this.sendRaw({
          jsonrpc: "2.0",
          id,
          method,
          params: params ?? {},
        });
      } catch (err) {
        clearTimeout(timer);
        this.pending.delete(id);
        reject(err instanceof Error ? err : new Error(String(err)));
      }
    });
  }

  info(): Promise<RuntimeInfoResponse> {
    return this.call("runtime.info");
  }

  reloadRouter(config: unknown): Promise<{ providers: ProviderInfo[] }> {
    return this.call("router.reload", config);
  }

  llmComplete(params: LlmCompleteParams): Promise<LlmCompleteResponse> {
    return this.call("llm.complete", params);
  }

  createSession(
    params?: SessionCreateParams,
  ): Promise<{ sessionId: string; header: SessionHeader }> {
    return this.call("session.create", params ?? {});
  }

  configureSession(params: SessionConfigureParams): Promise<SessionConfigureResponse> {
    return this.call("session.configure", params);
  }

  appendNotice(params: SessionAppendNoticeParams): Promise<SessionAppendNoticeResponse> {
    return this.call("session.append_notice", params);
  }

  listSessions(params?: {
    cwd?: string;
    limit?: number;
    includeSubagents?: boolean;
    ownerSessionId?: string;
  }): Promise<{ sessions: SessionHeader[] }> {
    return this.call("session.list", params ?? {});
  }

  getSessionHistory(
    sessionIdOrParams: string | SessionHistoryParams,
  ): Promise<SessionHistoryResponse> {
    const params =
      typeof sessionIdOrParams === "string" ? { sessionId: sessionIdOrParams } : sessionIdOrParams;
    return this.call("session.history", params);
  }

  listSessionSegments(
    sessionIdOrParams: string | SessionListSegmentsParams,
  ): Promise<SessionListSegmentsResponse> {
    const params =
      typeof sessionIdOrParams === "string" ? { sessionId: sessionIdOrParams } : sessionIdOrParams;
    return this.call("session.list_segments", params);
  }

  readSessionSegment(params: SessionReadSegmentParams): Promise<SessionReadSegmentResponse> {
    return this.call("session.read_segment", params);
  }

  forkSession(params: {
    sessionId: string;
    newId?: string;
    atSeq?: number;
    title?: string;
  }): Promise<{ sessionId: string; header: SessionHeader }> {
    return this.call("session.fork", params);
  }

  compactSession(params: {
    sessionId: string;
    focus?: string;
    provider?: string;
    model?: string;
  }): Promise<CompactReport> {
    return this.call("session.compact", params);
  }

  getContextPressure(params: SessionContextPressureParams): Promise<ContextPressureReport> {
    return this.call("session.context_pressure", params);
  }

  getHandoffConfig(): Promise<HandoffConfigResponse> {
    return this.call("handoff.set_config", {});
  }

  setHandoffConfig(params: HandoffSetConfigParams): Promise<HandoffConfigResponse> {
    return this.call("handoff.set_config", params);
  }

  setSessionToolPolicy(params: SessionSetToolPolicyParams): Promise<{ activeTools: string[] }> {
    return this.call("session.set_tool_policy", params);
  }

  unloadSession(sessionId: string): Promise<SessionUnloadResponse> {
    return this.call("session.unload", { sessionId });
  }

  setPromptSection(params: {
    id: string;
    order?: number;
    content: string;
    sessionId?: string;
  }): Promise<{ ok: boolean }> {
    return this.call("prompt.set_section", params);
  }

  removePromptSection(params: {
    id: string;
    sessionId?: string;
  }): Promise<{ removed: boolean }> {
    return this.call("prompt.remove_section", params);
  }

  registerTool(spec: DynamicToolSpec): Promise<{ ok: boolean; name: string }> {
    return this.call("tools.register", spec);
  }

  unregisterTool(name: string): Promise<{ removed: boolean }> {
    return this.call("tools.unregister", { name });
  }

  listTools(): Promise<{ tools: ToolRuntimeInfo[] }> {
    return this.call("tools.list");
  }

  setSessionActiveTools(
    sessionId: string,
    names: string[],
  ): Promise<{ activeTools: string[] }> {
    return this.call("tools.set_session_active", { sessionId, names });
  }

  emitToolUpdate(params: {
    callId: string;
    preview: string;
    details?: unknown;
  }): Promise<{ ok: boolean }> {
    return this.call("tool.emit_update", params);
  }

  reloadMcp(params?: McpReloadParams): Promise<{ statuses: McpServerStatus[] }> {
    return this.call("mcp.reload", params ?? {});
  }

  mcpStatus(): Promise<{ statuses: McpServerStatus[] }> {
    return this.call("mcp.status");
  }

  addMcpServer(params: McpSaveParams): Promise<McpConfigEditResponse> {
    return this.call("mcp.add", params);
  }

  removeMcpServer(
    name: string,
    scope?: McpConfigScope,
  ): Promise<McpRemoveResponse> {
    return this.call("mcp.remove", { name, scope });
  }

  enableMcpServer(
    name: string,
    scope?: McpConfigScope,
  ): Promise<McpSetEnabledResponse> {
    return this.call("mcp.enable", { name, scope });
  }

  disableMcpServer(
    name: string,
    scope?: McpConfigScope,
  ): Promise<McpSetEnabledResponse> {
    return this.call("mcp.disable", { name, scope });
  }

  probeMcpServers(params?: {
    name?: string;
    timeoutMs?: number;
  }): Promise<McpProbeResponse> {
    return this.call("mcp.probe", params ?? {});
  }

  pluginsStatus(): Promise<PluginSnapshot> {
    return this.call("plugins.status");
  }

  reloadPlugins(): Promise<PluginSnapshot> {
    return this.call("plugins.reload");
  }

  trustStatus(): Promise<TrustStatusResult> {
    return this.call("trust.status");
  }

  approveTrust(): Promise<TrustStatusResult> {
    return this.call("trust.approve");
  }

  revokeTrust(): Promise<TrustRevokeResult> {
    return this.call("trust.revoke");
  }

  listSkills(cwd?: string): Promise<SkillsListResponse> {
    return this.call("skills.list", cwd ? { cwd } : {});
  }

  exportTrajectory(
    params: TrajectoryExportParams,
  ): Promise<TrajectoryExportResponse> {
    return this.call("trajectory.export", params);
  }

  setCodemodeConfig(
    params: CodemodeSetConfigParams,
  ): Promise<CodemodeConfigResponse> {
    return this.call("codemode.set_config", params);
  }

  setHooksConfig(params: HooksSetConfigParams): Promise<HooksConfigResponse> {
    return this.call("hooks.set_config", params);
  }

  listSubagents(sessionId: string): Promise<SubagentListResponse> {
    return this.call("subagent.list", { sessionId });
  }

  spawnSubagent(params: SubagentSpawnParams): Promise<{ id: string }> {
    return this.call("subagent.spawn", params);
  }

  sendSubagentMessage(
    sessionId: string,
    id: string,
    text: string,
  ): Promise<{ ok: boolean }> {
    return this.call("subagent.send", { sessionId, id, text });
  }

  stopSubagent(sessionId: string, id: string): Promise<{ stopped: boolean }> {
    return this.call("subagent.stop", { sessionId, id });
  }

  createSchedule(params: ScheduleCreateParams): Promise<{ id: string }> {
    return this.call("schedule.create", params);
  }

  listSchedules(sessionId: string): Promise<{ schedules: ScheduleInfo[] }> {
    return this.call("schedule.list", { sessionId });
  }

  cancelSchedule(
    sessionId: string,
    id: string,
  ): Promise<{ cancelled: boolean }> {
    return this.call("schedule.cancel", { sessionId, id });
  }

  runTurn(params: TurnRunParams): Promise<TurnRunAck> {
    return this.call("turn.run", params);
  }

  resumeTurn(params: TurnResumeParams): Promise<TurnRunAck> {
    return this.call("turn.resume", params);
  }

  steerTurn(params: TurnSteerParams): Promise<TurnSteerResponse> {
    return this.call("turn.steer", params);
  }

  followupTurn(params: TurnFollowupParams): Promise<TurnFollowupResponse> {
    return this.call("turn.followup", params);
  }

  removeInboxMessage(sessionId: string, messageId: string): Promise<{ removed: boolean }> {
    return this.call("turn.remove_inbox", { sessionId, messageId });
  }

  private waitForRunEnd(
    sessionId: string,
    starter: () => Promise<TurnRunAck>,
  ): Promise<AgentTurnEndEvent> {
    let ack: TurnRunAck | null = null;
    const buffered: AgentTurnEndEvent[] = [];

    return new Promise<AgentTurnEndEvent>((resolve, reject) => {
      let offEnd: () => void = () => {};
      let offExit: () => void = () => {};

      const cleanup = (): void => {
        offEnd();
        offExit();
      };

      offEnd = this.on("agent.turn_end", (ev) => {
        if (ev.runId === null) {
          return;
        }
        if (!ack) {
          if (ev.sessionId === sessionId) {
            buffered.push(ev);
          }
          return;
        }
        if (ev.sessionId === sessionId && ev.runId === ack.runId) {
          cleanup();
          resolve(ev);
        }
      });

      offExit = this.onUnexpectedExit(({ code, signal }) => {
        cleanup();
        reject(
          new Error(
            `mizar bridge exited unexpectedly during turn (code=${code}, signal=${signal})`,
          ),
        );
      });

      starter()
        .then((res) => {
          ack = res;
          const match = buffered.find(
            (e) => e.sessionId === sessionId && e.runId === res.runId,
          );
          if (match) {
            cleanup();
            resolve(match);
          }
        })
        .catch((err) => {
          cleanup();
          reject(err);
        });
    });
  }

  runTurnAndWait(params: TurnRunParams): Promise<AgentTurnEndEvent> {
    return this.waitForRunEnd(params.sessionId, () => this.runTurn(params));
  }

  resumeTurnAndWait(params: TurnResumeParams): Promise<AgentTurnEndEvent> {
    return this.waitForRunEnd(params.sessionId, () => this.resumeTurn(params));
  }

  cancelTurn(sessionId: string): Promise<{ cancelled: boolean }> {
    return this.call("turn.cancel", { sessionId });
  }
}
