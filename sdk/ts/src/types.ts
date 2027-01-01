export type JsonRpcId = string | number;

export interface JsonRpcRequest {
  jsonrpc: "2.0";
  id: JsonRpcId;
  method: string;
  params?: unknown;
}

export interface JsonRpcNotification {
  jsonrpc: "2.0";
  method: string;
  params?: unknown;
}

export interface ErrorDiagnostic {
  traceId: string;
  code: string;
  message: string;
  retryable: boolean;
  hint?: string;
  causes?: string[];
  context?: Record<string, string>;
}

export interface JsonRpcErrorObject {
  code: number;
  message: string;
  data?: ErrorDiagnostic | unknown;
}

export interface JsonRpcResponse {
  jsonrpc: "2.0";
  id: JsonRpcId | null;
  result?: unknown;
  error?: JsonRpcErrorObject;
}

export type ReasoningEffort =
  | "off"
  | "low"
  | "medium"
  | "high"
  | "xhigh"
  | "max";

export interface ImageAttachment {
  mediaType: string;
  data: string;
  width?: number;
  height?: number;
}

export interface TokenUsage {
  inputTokens: number;
  outputTokens: number;
  totalTokens?: number;
  cacheReadTokens?: number;
  cacheWriteTokens?: number;
  reasoningTokens?: number;
  cacheHitRate: number | null;
  historyReuseRate: number | null;
  historyTokens: number;
  historyReusedTokens: number;
  cacheMissedTokens: number;
  cacheMissCount: number;
  cacheColdStarts: number;
  cacheModelSwitchMisses: number;
}

export interface ModelInfo {
  id: string;
  name: string;
  contextWindow?: number;
  maxTokens?: number;
  reasoningEfforts?: ReasoningEffort[];
  input?: string[];
}

export interface ProviderInfo {
  id: string;
  name: string;
  protocol: string;
  models?: ModelInfo[];
}

export type ToolExposure = "direct" | "model-only" | "codemode" | "deferred" | "hidden";
export type ToolExecutionMode = "sequential" | "parallel";

export interface ToolNamespace {
  name: string;
  aliases?: string[];
  description?: string | null;
  instructions?: string | null;
}

export interface ToolAnnotations {
  readOnlyHint?: boolean;
  destructiveHint?: boolean;
  idempotentHint?: boolean;
  openWorldHint?: boolean;
}

export interface DynamicToolSpec {
  name: string;
  description: string;
  parameters?: Record<string, unknown>;
  outputSchema?: unknown;
  exposure?: ToolExposure;
  executionMode?: ToolExecutionMode;
  annotations?: ToolAnnotations;
  namespace?: ToolNamespace;
  defaultActive?: boolean;
  promptSnippet?: string;
  promptGuidelines?: string[];
  timeoutMs?: number;
}

export interface ToolRuntimeInfo {
  name: string;
  description: string;
  parameters: Record<string, unknown>;
  outputSchema: unknown;
  declarable: boolean;
  exposure: ToolExposure;
  executionMode: ToolExecutionMode;
  annotations: ToolAnnotations;
  namespace: ToolNamespace | null;
  defaultActive: boolean | null;
  promptSnippet: string | null;
  promptGuidelines: string[];
}

export type McpExposure = "codemode" | "deferred" | "direct" | "hidden";

export interface McpServerConfig {
  protocol?: "auto" | "2026-07-28";
  command?: string;
  args?: string[];
  env?: Record<string, string>;
  cwd?: string;
  url?: string;
  headers?: Record<string, string>;
  enabled?: boolean;
  exposure?: McpExposure;
  toolExposure?: Record<string, McpExposure>;
  description?: string;
  timeoutMs?: number;
}

export interface McpServerStatus {
  name: string;
  exposure: McpExposure;
  source: string;
  state: "connecting" | "connected" | "disabled" | "failed";
  toolsCount: number | null;
  hasResources: boolean | null;
  error: string | null;
  registeredTools: Array<{ name: string; exposure: ToolExposure }>;
  description: string | null;
  instructions: string | null;
}

export interface SessionHeader {
  delegation?: Delegation;
  id: string;
  formatVersion: number;
  cwd?: string;
  title?: string;
  titleSource?: "auto" | "manual";
  parentId?: string;
  forkSeq?: number;
  ownerSessionId?: string;
  rootSessionId?: string;
  lastTurnReason?: string;
  createdAtMs: number;
  updatedAtMs: number;
  eventCount: number;
  surfaceCount: number;
  sealedUpToSeq?: number;
}

export type BridgeToolsMode = "none" | "coding";

export interface BridgeReadyEvent {
  protocolVersion: string;
  bridgeVersion: string;
  workspace: string;
  isolated: boolean;
  mockMode: boolean;
  toolsMode: BridgeToolsMode;
  activeProvider: string;
  activeModel: string | null;
}

export interface RuntimeInfoResponse {
  protocolVersion: string;
  bridgeVersion: string;
  workspace: string;
  isolated: boolean;
  mockMode: boolean;
  toolsMode: BridgeToolsMode;
  activeProvider: string;
  activeModel: string | null;
  providers: ProviderInfo[];
  tools: ToolRuntimeInfo[];
  mcpStatuses: McpServerStatus[];
}

export interface SessionCreateParams {
  id?: string;
  cwd?: string;
  title?: string;
  restrictToWorkspace?: boolean;
  extraDirs?: string[];
  env?: Record<string, string>;
  secretEnv?: Record<string, string>;
}

export interface SessionConfigureParams {
  sessionId: string;
  cwd?: string | null;
  restrictToWorkspace?: boolean | null;
  extraDirs?: string[];
  env?: Record<string, string>;
  secretEnv?: Record<string, string>;
}

export interface SessionConfigureResponse {
  sessionId: string;
  header: SessionHeader;
  configured: {
    cwd: string | null;
    restrictToWorkspace: boolean | null;
    extraDirs: string[];
    envKeys: string[];
    secretEnvKeys: string[];
  };
}

export interface SessionAppendNoticeParams {
  sessionId: string;
  source: string;
  text: string;
  images?: ImageAttachment[];
}

export interface SessionAppendNoticeResponse {
  seq: number;
}

export interface SessionHistoryParams {
  sessionId: string;
  ifVersion?: string;
  beforeSeq?: number;
  limit?: number;
}

export type HistoryBlock =
  | { type: "text" | "reasoning"; text: string }
  | { type: "tool-call"; id: string; name: string; arguments: string };

export interface ContextMessage {
  role: "context";
  /** Describes the source of the data. It never grants instruction privileges. */
  source: string;
  content: string;
  images?: ImageAttachment[];
}

export interface UserMessage {
  role: "user";
  content: string;
  images?: ImageAttachment[];
}

/** History includes persisted events only. Runtime instructions are transient. */
export type HistoryMessage = {
  seq: number;
  ts: number;
  metadata?: unknown;
} & (
  | UserMessage
  | ContextMessage
  | { role: "assistant"; blocks: HistoryBlock[]; replay?: unknown }
  | {
      role: "tool";
      toolCallId: string;
      content: string;
      images?: ImageAttachment[];
      is_error?: boolean;
    }
);

export interface SessionHistoryResponse {
  unchanged?: boolean;
  header?: SessionHeader;
  messages?: HistoryMessage[];
  lastSeq: number;
  oldestSeq?: number | null;
  hasMore?: boolean;
  version?: string;
}

export interface SessionContextPressureParams {
  sessionId: string;
  provider?: string;
  model?: string;
}

export interface ContextPressureReport {
  estimatedTokens: number;
  contextWindow: number;
  triggerTokens: number;
  hardTriggerTokens: number;
  effectiveWindow: number;
  ratio: number;
  sealedUpToSeq: number | null;
}

export type HandoffKind = "model" | "manual" | "emergency" | "idle";

export type HandoffTrigger =
  | "auto-budget"
  | "auto-idle"
  | "manual"
  | "overflow";

export type HandoffOutcome = "sealed" | "skipped" | "failed";

export type SegmentDetail = "default" | "tools" | "full";

export interface SegmentMeta {
  id: string;
  kind: HandoffKind;
  title: string;
  tags?: string[];
  seqStart: number;
  seqEnd: number;
}

export interface PinnedInput {
  seq: number;
  text: string;
  truncated?: boolean;
}

export interface HandoffDigest {
  modifiedFiles?: string[];
  commandsRun?: string[];
  pinnedInputs?: PinnedInput[];
}

export interface HandoffHistoryMetadata {
  handoff: SegmentMeta;
  digest?: HandoffDigest;
  nextStep?: string | null;
  tokensBefore?: number | null;
  tokensAfter?: number | null;
}

export interface SessionListSegmentsParams {
  sessionId: string;
}

export interface SessionListSegmentsResponse {
  segments: SegmentMeta[];
  index: string;
}

export interface SessionReadSegmentParams {
  sessionId: string;
  segmentId: string;
  detail?: SegmentDetail;
}

export interface SessionReadSegmentResponse {
  segmentId: string;
  detail: SegmentDetail;
  meta: SegmentMeta;
  digest: HandoffDigest;
  content: string;
}

export interface HandoffSetConfigParams {
  enabled?: boolean;
  autoHandoff?: boolean;
  maxContextTokens?: number | null;
  softTriggerRatio?: number;
  hardTriggerRatio?: number;
  supersedeReads?: boolean;
  dropUseless?: boolean;
  pruneWarmSuffixTokens?: number;
  pruneIdleFlushMinutes?: number;
  idleSealMinutes?: number;
  idleSealMinTokens?: number;
}

export interface HandoffConfigResponse {
  enabled: boolean;
  autoHandoff: boolean;
  maxContextTokens: number | null;
  softTriggerRatio: number;
  hardTriggerRatio: number;
  supersedeReads: boolean;
  dropUseless: boolean;
  pruneWarmSuffixTokens: number;
  pruneIdleFlushMinutes: number;
  idleSealMinutes: number;
  idleSealMinTokens: number;
}

export interface SessionSetToolPolicyParams {
  sessionId: string;
  enable?: string[];
  disable?: string[];
}

export interface SessionUnloadResponse {
  unloaded: boolean;
}

export type LlmCompleteMessage =
  | { role: "system" | "assistant"; content: string }
  | UserMessage
  | ContextMessage;

export interface LlmCompleteParams {
  provider?: string;
  model?: string;
  system?: string;
  messages: LlmCompleteMessage[];
  toolChoice?: "auto" | "none";
  reasoningEffort?: ReasoningEffort;
  maxTokens?: number;
  temperature?: number;
  timeoutMs?: number;
}

export interface LlmCompleteResponse {
  text: string;
  usage: TokenUsage | null;
  provider: string;
  model: string | null;
}

export interface TurnRunParams {
  sessionId: string;
  input: string;
  images?: ImageAttachment[];
  metadata?: unknown;
  provider?: string;
  model?: string;
  maxSteps?: number;
  maxTokens?: number;
  temperature?: number;
  reasoningEffort?: ReasoningEffort;
}

export interface TurnResumeParams {
  sessionId: string;
  provider?: string;
  model?: string;
  maxSteps?: number;
  maxTokens?: number;
  temperature?: number;
  reasoningEffort?: ReasoningEffort;
}

export interface TurnSteerParams {
  sessionId: string;
  input: string;
  images?: ImageAttachment[];
  metadata?: unknown;
}

export type TurnFollowupParams = TurnSteerParams;

export interface TurnSteerResponse {
  accepted: true;
  messageId: string;
}

export type TurnFollowupResponse = TurnSteerResponse;

export interface TurnRunAck {
  runId: string;
  sessionId: string;
}

export type TurnTrigger = "user" | "resume" | "wakeup";

export type TurnEndReason =
  | "completed"
  | "yielded"
  | "truncated"
  | "max_steps"
  | "cancelled"
  | "error";

export type StepOutcome =
  | "completed"
  | "tool_calls"
  | "max_tokens"
  | "cancelled"
  | "error";

export type InboxLane = "next_step" | "next_turn";

export type InboxMessageSource =
  | "user"
  | { plugin: { kind: string; summary: string | null } };

export type InboxDiscardReason =
  | "removed"
  | "cancelled"
  | "session_closed"
  | "hook_denied";

export interface AgentInboxInsertedEvent {
  sessionId: string;
  messageId: string;
  preview: string;
  lane: InboxLane;
  source: InboxMessageSource;
}

/** Move these existing messages to the front of next_turn in the given order. */
export interface AgentInboxDeferredEvent {
  sessionId: string;
  messageIds: string[];
}

export interface AgentInboxClaimedEvent {
  sessionId: string;
  messageId: string;
  source: InboxMessageSource;
  turn: number;
}

export interface AgentInboxDiscardedEvent {
  sessionId: string;
  messageIds: string[];
  reason: InboxDiscardReason;
}

export interface AgentTextDeltaEvent {
  sessionId: string;
  text: string;
  tsMs: number;
}

export interface AgentReasoningDeltaEvent {
  sessionId: string;
  text: string;
  tsMs: number;
}

export interface AgentToolCallEvent {
  sessionId: string;
  callId: string;
  name: string;
  arguments: string;
}

export interface AgentToolUpdateEvent {
  sessionId: string;
  toolCallId: string;
  name: string;
  preview: string;
  details: unknown;
}

export interface AgentToolResultEvent {
  sessionId: string;
  toolCallId: string;
  name: string;
  content: string;
  isError: boolean;
  blocked: boolean;
  details: unknown;
  errorDetail?: ErrorDiagnostic | null;
}

export interface AgentStepStartEvent {
  sessionId: string;
  turn: number;
  step: number;
  systemPromptChars: number;
  toolsCount: number;
  tsMs: number;
}

export interface AgentStepEndEvent {
  sessionId: string;
  turn: number;
  step: number;
  provider: string | null;
  model: string | null;
  outcome: StepOutcome;
  usage: TokenUsage | null;
  tsMs: number;
}

export interface AgentTurnStartEvent {
  sessionId: string;
  turn: number;
  trigger: TurnTrigger;
  wakeSource: string | null;
  runId: string | null;
  tsMs: number;
}

export interface AgentTurnNoticeEvent {
  sessionId: string;
  turn: number;
  severity: "info" | "warn" | "error";
  text: string;
  tsMs: number;
}

export interface AgentSteerAppliedEvent {
  sessionId: string;
  turn: number;
  seq: number;
  text: string;
  tsMs: number;
}

export interface AgentTurnEndEvent {
  sessionId: string;
  turn: number;
  runId: string | null;
  reason: TurnEndReason;
  text: string;
  steps: number;
  usage: TokenUsage;
  lastStepOutcome: StepOutcome | null;
  canResume: boolean;
  errorDetail: ErrorDiagnostic | null;
  tsMs: number;
}

export interface AgentRetryEvent {
  sessionId: string;
  turn: number;
  step: number;
  attempt: number;
  maxAttempts: number;
  delayMs: number;
  reason: string;
  resetDraft: boolean;
  tsMs: number;
}

export interface AgentUsageEvent {
  sessionId: string;
  usage: TokenUsage;
}

export interface JobSnapshot {
  id: string;
  kind: "bash";
  label: string;
  status:
    | "running"
    | "stopping"
    | "completed"
    | "failed"
    | "signaled"
    | "killed"
    | "timed_out"
    | "orphaned";
  startedAt: number;
  finishedAt: number | null;
  durationMs: number;
  quietMs: number;
  exitCode: number | null;
  signal: string | null;
  outputBytes: number;
  earliestOffset: number;
  outputIncomplete: boolean;
}

export interface JobEvent {
  sessionId: string;
  job: JobSnapshot;
}

export interface HandoffStartEvent {
  sessionId: string;
  trigger: HandoffTrigger;
  tokensBefore: number;
  contextWindow: number;
}

export interface HandoffProgressEvent {
  sessionId: string;
  stage: string;
  deltaChars: number;
}

export interface HandoffEndEvent {
  sessionId: string;
  trigger: HandoffTrigger;
  outcome: HandoffOutcome;
  segmentId: string | null;
  title: string | null;
  tags: string[];
  tokensBefore: number;
  tokensAfter: number;
  firstKeptSeq: number | null;
  summaryPreview: string | null;
  skippedReason: string | null;
}

export interface BridgeEventMap {
  "bridge.ready": BridgeReadyEvent;
  "agent.turn_start": AgentTurnStartEvent;
  "agent.steer_applied": AgentSteerAppliedEvent;
  "agent.inbox_inserted": AgentInboxInsertedEvent;
  "agent.inbox_deferred": AgentInboxDeferredEvent;
  "agent.inbox_claimed": AgentInboxClaimedEvent;
  "agent.inbox_discarded": AgentInboxDiscardedEvent;
  "agent.turn_end": AgentTurnEndEvent;
  "agent.turn_notice": AgentTurnNoticeEvent;
  "agent.step_start": AgentStepStartEvent;
  "agent.step_end": AgentStepEndEvent;
  "agent.text_delta": AgentTextDeltaEvent;
  "agent.reasoning_delta": AgentReasoningDeltaEvent;
  "agent.tool_call": AgentToolCallEvent;
  "agent.tool_update": AgentToolUpdateEvent;
  "agent.tool_result": AgentToolResultEvent;
  "agent.retry": AgentRetryEvent;
  "agent.usage": AgentUsageEvent;
  "job.started": JobEvent;
  "job.finished": JobEvent;
  "handoff.start": HandoffStartEvent;
  "handoff.progress": HandoffProgressEvent;
  "handoff.end": HandoffEndEvent;
  "subagent.changed": SessionChangedEvent;
  "schedule.changed": SessionChangedEvent;
}

export type BridgeEventName = keyof BridgeEventMap;

export interface ToolInvokeRequest {
  callId: string;
  sessionId: string | null;
  name: string;
  args: Record<string, unknown>;
}

export interface ToolInvokeResult {
  text: string;
  isError?: boolean;
  images?: ImageAttachment[];
  structuredContent?: unknown;
  details?: unknown;
  yieldTurn?: boolean;
}

export type ToolInvokeHandler = (
  req: ToolInvokeRequest,
) => Promise<ToolInvokeResult> | ToolInvokeResult;

export interface McpReloadParams {
  servers?: Record<string, McpServerConfig>;
  loadConfigFiles?: boolean;
  skipGlobalConfig?: boolean;
  /** @deprecated Codemode stays loaded. Use session tool filters to control visibility. */
  autoEnableCodemode?: boolean;
  waitReady?: boolean;
}

export interface CompactReport {
  outcome: HandoffOutcome;
  trigger: HandoffTrigger;
  segmentId: string | null;
  title: string | null;
  tags: string[];
  tokensBefore: number;
  tokensAfter: number;
  firstKeptSeq: number | null;
  summaryPreview: string | null;
  skippedReason: string | null;
}

export interface UnexpectedExitInfo {
  code: number | null;
  signal: NodeJS.Signals | null;
}

export interface MizarBinaryResolution {
  path: string;
  source: "explicit" | "env" | "cache" | "path";
}

export type PluginOrigin = "global" | "project" | "configured";

export interface PluginEntryStatus {
  id: string;
  displayName: string | null;
  version: string | null;
  origin: PluginOrigin;
  root: string;
  trust: string;
  enabled: boolean;
  skillsMounted: boolean;
  mcpServers: string[];
  hooksEvents: string[];
  jsTools: string[];
  jsEvents: string[];
  hasMizarExt: boolean;
  errors: string[];
}

export interface ShadowedSkillReport {
  name: string;
  winnerSource: string;
  shadowedSource: string;
}

export interface PluginSnapshot {
  plugins: PluginEntryStatus[];
  shadowedSkills: ShadowedSkillReport[];
  errors: string[];
}

export type TrustStatusState =
  | "not-required"
  | "trusted"
  | "untrusted"
  | "modified"
  | "invalid-store";

export interface TrustStatusResult {
  status: TrustStatusState;
  isolated: boolean;
  canonicalRoot: string | null;
  fingerprint: string | null;
  expectedFingerprint: string | null;
  files: string[];
  error: string | null;
}

export interface TrustRevokeResult {
  revoked: boolean;
  canonicalRoot: string;
}

export interface SessionChangedEvent {
  sessionId: string;
}

export interface SkillSummaryInfo {
  name: string;
  description: string;
  whenToUse: string | null;
  source: string;
  provider: string;
  path: string | null;
  modelInvocable: boolean;
}

export interface SkillsListResponse {
  skills: SkillSummaryInfo[];
  shadowedSkills: ShadowedSkillReport[];
}

export interface TrajectoryExportParams {
  sessionId: string;
  format?: "json" | "jsonl";
  mode?: "sequence" | "actual" | "duration";
  maxResultChars?: number;
}

export interface TrajectoryExportResponse {
  sessionId: string;
  format: "json" | "jsonl";
  data: unknown;
}

export interface CodemodeSetConfigParams {
  /** @deprecated Codemode stays enabled. Passing false returns invalid params. */
  enabled?: true | null;
  onlyMode?: boolean;
  maxWorkers?: number;
  timeoutMs?: number;
}

export interface CodemodeConfigResponse {
  updated: boolean;
  enabled: true;
  onlyMode: boolean;
  maxWorkers: number;
  timeoutMs: number;
}

export interface HookSourceStatus {
  sourceId: string;
  pluginId: string;
  trusted: boolean;
  counts: Record<string, number>;
}

export interface HooksSetConfigParams {
  enabled?: boolean;
  timeoutMs?: number;
  maxStdoutBytes?: number;
  maxStderrBytes?: number;
  runNestedToolCalls?: boolean;
}

export interface HooksConfigResponse {
  enabled: boolean;
  timeoutMs: number;
  maxStdoutBytes: number;
  maxStderrBytes: number;
  runNestedToolCalls: boolean;
  sources: HookSourceStatus[];
}

export type SubagentState =
  | "running"
  | "completed"
  | "interrupted"
  | "cancelled"
  | "failed";

export type SubagentMode = "read_only" | "edit" | "inherit";
export type SubagentWorkspace = "shared" | "worktree" | "layerfs";

export interface Delegation {
  mode: SubagentMode;
  workspace: SubagentWorkspace;
  writeScope: string[];
  parentCwd: string;
  layerfsProject?: string;
}

export interface SubagentInfo extends Partial<Delegation> {
  cwd?: string | null;
  changedFiles?: string[];
  id: string;
  task: string;
  status: SubagentState;
  action: string;
  model: string;
  tokens: number;
  elapsedMs: number;
  detail: string;
}

export interface SubagentModelInfo {
  id: string;
  reasoningEfforts: ReasoningEffort[];
}

export interface SubagentListResponse {
  subagents: SubagentInfo[];
  models: SubagentModelInfo[];
}

export interface SubagentSpawnParams {
  mode?: SubagentMode;
  workspace?: SubagentWorkspace;
  /** Relative paths for edit mode. Omit for the entire workspace. */
  writeScope?: string[];
  sessionId: string;
  task: string;
  model?: string;
  reasoningEffort?: ReasoningEffort;
}

export interface ScheduleInfo {
  id: string;
  text: string;
  nextAtMs: number;
  intervalMs: number | null;
  pending: boolean;
}

export interface ScheduleCreateParams {
  sessionId: string;
  text: string;
  delayMs: number;
  intervalMs?: number;
}

export type McpConfigScope = "project" | "global";

export interface McpSaveParams {
  name: string;
  scope?: McpConfigScope;
  config: McpServerConfig;
  force?: boolean;
}

export interface McpConfigEditResponse {
  path: string;
  replaced: boolean;
  warnings: string[];
}

export interface McpRemoveResponse {
  path: string;
  warnings: string[];
}

export interface McpSetEnabledResponse {
  path: string;
  createdOverride: boolean;
  enabled: boolean;
}

export interface McpProbeEntryResult {
  name: string;
  origin: "global" | "project" | "programmatic";
  status: "ok" | "disabled" | "failed" | "timed_out";
  toolsCount?: number;
  hasResources?: boolean;
  error?: string;
  timedOutMs?: number;
}

export interface McpProbeResponse {
  results: McpProbeEntryResult[];
  errors: string[];
}
