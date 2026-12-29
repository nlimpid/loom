// Control API types aligned with Loom's Rust daemon (`src/control.rs`).
// The window speaks strictly HTTP JSON to `/api/*` and never speaks MCP directly.

export type NavTab = "library" | "tools" | "enhancements" | "activity";

export type TransportKind = "stdio" | "http" | "sse" | "cli";

export type CatalogMode = "full" | "progressive";

export type ShimMode = "server" | "all" | "off";

export type ServerRuntimeStatus = "connected" | "idle" | "error" | "disabled";

export type AuthState = "none" | "needed" | "pending" | "signed-in" | "failed";

export interface ToolIcon {
  src: string;
  mimeType?: string;
  sizes?: string[];
}

export interface ToolAnnotations {
  title?: string;
  readOnlyHint?: boolean;
  destructiveHint?: boolean;
  idempotentHint?: boolean;
  openWorldHint?: boolean;
}

export interface ToolPolicy {
  enabled?: boolean;
  alias?: string | null;
  title?: string | null;
  description?: string | null;
  annotations?: ToolAnnotations | null;
  icons?: ToolIcon[];
  requireConfirm?: boolean;
  cacheTtlSecs?: number | null;
  defaultArgs?: Record<string, unknown>;
  fixedArgs?: Record<string, unknown>;
}

export interface ServerEnhanceConfig {
  catalogMode?: CatalogMode;
  includeTools?: string[];
  excludeTools?: string[];
  normalizeStructuredOutput?: boolean;
  cacheTtlSecs?: number | null;
  maxRetries?: number;
  maxConcurrency?: number | null;
  rateLimitRpm?: number | null;
  guardDestructive?: boolean;
  tools?: Record<string, ToolPolicy>;
}

export interface ServerAuthInfo {
  state: AuthState;
  expiresAt?: number | null;
  error?: string | null;
}

export interface AuthStatusEntry {
  name: string;
  url?: string | null;
  transport: TransportKind;
  state: AuthState;
  expiresAt?: number | null;
  error?: string | null;
}

export interface AuthStatusResponse {
  servers: AuthStatusEntry[];
}

export interface ServerStats {
  calls: number;
  errors: number;
  avgLatencyMs: number;
}

export interface ServerSummary {
  name: string;
  enabled: boolean;
  transport: TransportKind;
  command?: string | null;
  args?: string[];
  manifestArgs?: string[];
  callArgs?: string[];
  cwd?: string | null;
  url?: string | null;
  about?: string | null;
  mergeInto?: string | null;
  mergeOverride?: boolean;
  mergedSources?: string[];
  hasHeaders?: boolean;
  envKeys?: string[];
  status?: ServerRuntimeStatus;
  toolCount?: number;
  lastError?: string | null;
  lastChangedAt?: number | null;
  auth?: ServerAuthInfo;
  stats?: ServerStats;
  callSecs?: number | null;
  pollSecs?: number | null;
  enhance?: ServerEnhanceConfig;
  activeEnhancements?: string[];
}

export type ServerRow = ServerSummary;

export interface SchemaDiff {
  added?: string[];
  removed?: string[];
  requiredAdded?: string[];
  requiredRemoved?: string[];
  retyped?: string[];
}

export interface JsonSchemaProperty {
  type?: string | string[];
  description?: string;
  enum?: unknown[];
  default?: unknown;
  items?: JsonSchemaProperty;
  properties?: Record<string, JsonSchemaProperty>;
  required?: string[];
}

export interface JsonSchema {
  type?: string;
  properties?: Record<string, JsonSchemaProperty>;
  required?: string[];
  additionalProperties?: boolean | JsonSchemaProperty;
}

export interface ToolSummary {
  name: string;
  title?: string;
  description?: string;
  inputSchema?: JsonSchema;
  outputSchema?: JsonSchema;
  annotations?: ToolAnnotations;
  icons?: ToolIcon[];
  server?: string;
  originSource?: string;
  backendName?: string;
  cliCommand?: string;
  shimCommand?: string;
  enabled?: boolean;
  alias?: string | null;
  requireConfirm?: boolean;
  changedAt?: number | null;
  schemaDiff?: SchemaDiff | null;
}

export type ToolRow = ToolSummary;

export interface ToolDetailResponse {
  tool: ToolSummary;
  cliHelp?: string;
  policy?: ToolPolicy | null;
  effectiveAnnotations?: ToolAnnotations | null;
  previousDiff?: SchemaDiff | null;
  changedAt?: number | null;
}

export interface Status {
  running: boolean;
  version?: string;
  listen: string;
  mcp: string;
  config: string;
  shimsDir?: string;
  autoShims?: boolean;
  shimMode?: ShimMode;
  servers: number;
  enabled: number;
  totalTools?: number;
  totalCalls?: number;
  eventSeq?: number;
  protocolVersions?: string[];
  activeTasks?: number;
}

export interface AddServer {
  name: string;
  enabled: boolean;
  transport: TransportKind;
  command?: string;
  args?: string[];
  manifestArgs?: string[];
  callArgs?: string[];
  cwd?: string;
  env?: Record<string, string>;
  url?: string;
  headers?: Record<string, string>;
  about?: string;
  mergeInto?: string | null;
  mergeOverride?: boolean;
  callSecs?: number | null;
  pollSecs?: number | null;
  enhance?: ServerEnhanceConfig;
}

export interface PatchServer {
  enabled?: boolean;
  transport?: TransportKind;
  command?: string | null;
  args?: string[];
  manifestArgs?: string[];
  callArgs?: string[];
  cwd?: string | null;
  env?: Record<string, string>;
  url?: string | null;
  headers?: Record<string, string>;
  about?: string | null;
  mergeInto?: string | null;
  mergeOverride?: boolean;
  callSecs?: number | null;
  pollSecs?: number | null;
  enhance?: ServerEnhanceConfig;
}

export interface TraceEntry {
  id: number;
  timestamp: number;
  kind: string;
  source: string;
  server: string;
  tool?: string | null;
  durationMs: number;
  status: string;
  cached?: boolean;
  retries?: number;
  argsPreview?: string | null;
  summary?: string | null;
}

export interface TaskEntry {
  taskId: string;
  status: string;
  server?: string;
  tool?: string;
  createdAt?: number;
  updatedAt?: number;
  ttl?: number;
  pollInterval?: number;
  statusMessage?: string | null;
}

export interface ShimEntry {
  name: string;
  kind: "server" | "tool";
  server: string;
  tool?: string | null;
  command: string;
}

export interface ShimsResponse {
  dir: string;
  autoShims: boolean;
  shimMode?: ShimMode;
  pathExport: string;
  shims: ShimEntry[];
}

export interface McpConfigSnippets {
  claude?: string;
  cursor?: string;
  codex?: string;
  generic?: string;
}

export interface McpConfigResponse {
  url: string;
  stdioCommand: string;
  snippets: McpConfigSnippets;
}

export interface AgentSkillResponse {
  markdown: string;
  servers: number;
  tools: number;
  estimatedTokens: number;
}

export interface EventsResponse {
  eventSeq: number;
  changed: boolean;
}

export interface ServerDetailResponse {
  server: ServerSummary;
  tools: ToolSummary[];
  recentTraces: TraceEntry[];
}

export interface ServerRefreshResponse {
  server: ServerSummary;
  tools: ToolSummary[];
  changed: boolean;
}

export interface CallRequest {
  server: string;
  tool?: string;
  argv?: string[];
  json?: Record<string, unknown>;
  confirmed?: boolean;
  dryRun?: boolean;
  source?: "ui" | "cli";
}

export interface DryRunPreview {
  server: string;
  tool: string;
  backendTool: string;
  arguments: Record<string, unknown>;
  requiresConfirm: boolean;
  annotations?: ToolAnnotations;
  cliCommand: string;
}

export interface McpContentItem {
  type: string;
  text?: string;
  mimeType?: string;
  uri?: string;
  data?: string;
  resource?: { uri?: string; text?: string; mimeType?: string };
}

export interface McpCallResult {
  content?: McpContentItem[];
  structuredContent?: unknown;
  isError?: boolean;
  _meta?: Record<string, unknown>;
}

export interface CallResponse {
  ok: boolean;
  status: number;
  result?: McpCallResult;
  dryRun?: DryRunPreview;
  help?: string;
  output?: string;
  cached?: boolean;
  durationMs?: number;
  confirmRequired?: boolean;
  error?: string;
  kind?: string;
  flag?: string | null;
  suggest?: string | null;
  removed?: boolean;
}

export interface ToastMessage {
  text: string;
  tone: "neutral" | "error";
}
