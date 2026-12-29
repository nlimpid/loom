// The window's typed HTTP client for the daemon's control API (`src/control.rs`).
// Every call goes over loopback HTTP JSON with the daemon bearer token; the window
// never speaks MCP directly and never invents commands the daemon has not listed.

import { Clipboard, openUrl } from "nsh";
import { DEFAULT_PORT } from "./daemon";
import type {
  AddServer,
  AgentSkillResponse,
  AuthStatusResponse,
  CallRequest,
  CallResponse,
  DryRunPreview,
  EventsResponse,
  JsonSchemaProperty,
  McpCallResult,
  McpConfigResponse,
  PatchServer,
  ServerAuthInfo,
  ServerDetailResponse,
  ServerRefreshResponse,
  ServerSummary,
  ShimMode,
  ShimsResponse,
  Status,
  TaskEntry,
  ToolAnnotations,
  ToolDetailResponse,
  ToolPolicy,
  ToolSummary,
  TraceEntry,
  TransportKind,
} from "./types";

export type { AddServer, ServerRow, ShimMode, Status, ToolRow } from "./types";

export const DEFAULT_DAEMON = `http://127.0.0.1:${DEFAULT_PORT}`;

let token: string | null = null;

/** The daemon token. Every `/api` route refuses a request without it. */
export function setToken(next: string | null) {
  token = next;
}

async function rawFetch(base: string, path: string, init?: RequestInit): Promise<{ status: number; body: Record<string, unknown> }> {
  let res: Response;
  try {
    res = await fetch(base + path, {
      ...init,
      headers: {
        "content-type": "application/json",
        ...(token ? { authorization: `Bearer ${token}` } : {}),
        ...(init?.headers ?? {}),
      },
    });
  } catch (e) {
    throw new Error(e instanceof Error ? e.message : "the daemon is not running");
  }
  const text = await res.text();
  let body: Record<string, unknown> = {};
  if (text) {
    try {
      body = JSON.parse(text) as Record<string, unknown>;
    } catch {
      throw new Error(`the daemon answered ${res.status}, not JSON`);
    }
  }
  return { status: res.status, body };
}

async function call<T>(base: string, path: string, init?: RequestInit): Promise<T> {
  const { status, body } = await rawFetch(base, path, init);
  if (status < 200 || status >= 300) {
    const err = typeof body.error === "string" ? body.error : `the daemon answered ${status}`;
    throw new Error(err);
  }
  return body as T;
}

export const api = {
  status: (base: string) => call<Status>(base, "/api/status"),
  events: (base: string, since: number) => call<EventsResponse>(base, `/api/events?since=${since}`),
  reload: (base: string) => call<{ ok: boolean; servers: number }>(base, "/api/reload", { method: "POST" }),

  servers: (base: string) => call<{ servers: ServerSummary[] }>(base, "/api/servers"),
  serverDetail: (base: string, name: string) =>
    call<ServerDetailResponse>(base, `/api/servers/${encodeURIComponent(name)}`),
  add: (base: string, server: AddServer) =>
    call<{ servers: ServerSummary[] }>(base, "/api/servers", { method: "POST", body: JSON.stringify(server) }),
  patchServer: (base: string, name: string, patch: PatchServer) =>
    call<{ server: ServerSummary; servers: ServerSummary[] }>(base, `/api/servers/${encodeURIComponent(name)}`, {
      method: "PATCH",
      body: JSON.stringify(patch),
    }),
  enabled: (base: string, name: string, enabled: boolean) =>
    call<{ servers: ServerSummary[] }>(base, `/api/servers/${encodeURIComponent(name)}/enabled`, {
      method: "POST",
      body: JSON.stringify({ enabled }),
    }),
  remove: (base: string, name: string) =>
    call<{ servers: ServerSummary[] }>(base, `/api/servers/${encodeURIComponent(name)}`, { method: "DELETE" }),
  refreshServer: (base: string, name: string) =>
    call<ServerRefreshResponse>(base, `/api/servers/${encodeURIComponent(name)}/refresh`, { method: "POST" }),
  reconnectServer: (base: string, name: string) =>
    call<{ ok: boolean }>(base, `/api/servers/${encodeURIComponent(name)}/reconnect`, { method: "POST" }),
  authStatus: (base: string) => call<AuthStatusResponse>(base, "/api/auth/status"),
  clearAuth: (base: string, name: string) =>
    call<{ ok: boolean }>(base, `/api/servers/${encodeURIComponent(name)}/auth`, { method: "DELETE" }),

  tools: (base: string, opts?: { server?: string; includeDisabled?: boolean; cachedOnly?: boolean }) =>
    call<{ tools: ToolSummary[] }>(base, toolsPath(opts)),
  toolDetail: (base: string, server: string, tool: string) =>
    call<ToolDetailResponse>(base, `/api/tools/${encodeURIComponent(server)}/${encodeURIComponent(tool)}`),
  setToolPolicy: (base: string, server: string, tool: string, policy: ToolPolicy) =>
    call<{ tools: ToolSummary[] }>(
      base,
      `/api/servers/${encodeURIComponent(server)}/tools/${encodeURIComponent(tool)}/policy`,
      { method: "POST", body: JSON.stringify(policy) },
    ),

  callTool: async (base: string, req: CallRequest): Promise<CallResponse> => {
    const startedAt = Date.now();
    const { status, body } = await rawFetch(base, "/api/call", {
      method: "POST",
      body: JSON.stringify({ ...req, source: req.source ?? "ui" }),
    });
    const elapsedMs = Math.max(0, Date.now() - startedAt);
    return parseCallResponse(status, body, elapsedMs);
  },

  traces: (base: string, opts?: { server?: string; limit?: number; since?: number }) => {
    const qs: string[] = [];
    if (opts?.server) qs.push(`server=${encodeURIComponent(opts.server)}`);
    if (opts?.limit) qs.push(`limit=${opts.limit}`);
    if (opts?.since) qs.push(`since=${opts.since}`);
    const suffix = qs.length > 0 ? `?${qs.join("&")}` : "";
    return call<{ traces: TraceEntry[]; eventSeq?: number }>(base, `/api/traces${suffix}`);
  },
  clearTraces: (base: string) => call<{ ok: boolean }>(base, "/api/traces", { method: "DELETE" }),

  tasks: (base: string) => call<{ tasks: TaskEntry[] }>(base, "/api/tasks"),

  shims: (base: string) => call<ShimsResponse>(base, "/api/shims"),
  syncShims: (base: string, mode?: ShimMode) =>
    call<ShimsResponse>(
      base,
      "/api/shims/sync",
      mode !== undefined
        ? { method: "POST", body: JSON.stringify({ mode }) }
        : { method: "POST" },
    ),

  mcpConfig: (base: string) => call<McpConfigResponse>(base, "/api/mcp-config"),
  skill: async (base: string): Promise<AgentSkillResponse> => {
    const body = await call<Record<string, unknown>>(base, "/api/skill");
    const parsed = parseAgentSkillResponse(body);
    if (!parsed.markdown) {
      throw new Error("the daemon returned an empty skill snippet");
    }
    return parsed;
  },
};

export function toolsPath(opts?: {
  server?: string;
  includeDisabled?: boolean;
  cachedOnly?: boolean;
}): string {
  const qs: string[] = [];
  if (opts?.server) qs.push(`server=${encodeURIComponent(opts.server)}`);
  if (opts?.includeDisabled) qs.push("includeDisabled=true");
  if (opts?.cachedOnly) qs.push("cachedOnly=true");
  return qs.length > 0 ? `/api/tools?${qs.join("&")}` : "/api/tools";
}

export function estimateTokens(text: string): number {
  const trimmed = text.trim();
  if (!trimmed) return 0;
  return Math.max(1, Math.ceil(trimmed.length / 4));
}

export function formatTokenBudget(tokens: number): string {
  const n = Math.max(1, Math.round(tokens));
  return `~${n} tokens`;
}

export function parseAgentSkillResponse(body: Record<string, unknown>): AgentSkillResponse {
  const markdown = typeof body.markdown === "string" ? body.markdown : "";
  const servers =
    typeof body.servers === "number" && Number.isFinite(body.servers) ? body.servers : 0;
  const tools = typeof body.tools === "number" && Number.isFinite(body.tools) ? body.tools : 0;
  const estimatedTokens =
    typeof body.estimatedTokens === "number" &&
    Number.isFinite(body.estimatedTokens) &&
    body.estimatedTokens > 0
      ? Math.round(body.estimatedTokens)
      : estimateTokens(markdown);
  return { markdown, servers, tools, estimatedTokens };
}

/**
 * Returns the active logical merge target for `server`, or `null` when the
 * server is standalone (or its configured `mergeInto` target is disabled or
 * missing, matching `Pool::active_merge_target` in the Rust daemon).
 */
export function activeMergeTarget(
  server: ServerSummary,
  allServers: ServerSummary[],
): string | null {
  if (!server.enabled) return null;
  const target = server.mergeInto?.trim();
  if (!target || target === server.name) return null;
  const targetSrv = allServers.find((s) => s.name === target);
  return targetSrv?.enabled ? targetSrv.name : null;
}

export function fallbackAgentSkill(
  serverList: ServerSummary[],
  totalTools: number,
): AgentSkillResponse {
  const active = serverList.filter(
    (s) => s.enabled && activeMergeTarget(s, serverList) === null,
  );
  const serverCount = active.length;
  const srvWord = serverCount === 1 ? "server" : "servers";
  const toolWord = totalTools === 1 ? "tool" : "tools";

  const serverLines =
    active.length > 0
      ? active.map((s) => {
          const count =
            s.toolCount !== undefined
              ? ` (${s.toolCount} ${s.toolCount === 1 ? "tool" : "tools"})`
              : "";
          const desc = s.about?.trim();
          const about = desc ? ` — ${desc}` : "";
          return `- \`${s.name}\`${count}${about}`;
        })
      : ["- None enabled (add with `loom server add <name> -- <cmd>`)."];

  const markdown = [
    "# Loom Dynamic MCP CLI",
    "",
    "Discover and call live MCP tools on demand without dumping schemas into context. Schemas are validated live by the daemon on every call.",
    "",
    `## Enabled Servers (${serverCount} ${srvWord}, ${totalTools} ${toolWord})`,
    ...serverLines,
    "",
    "## Progressive Workflow",
    '1. Find tools: `loom search "<keywords>" [--server <name>]`',
    "2. Inspect live flags: `loom describe <server> <tool>`",
    "3. Validate without executing: `loom <server> <tool> --dry-run [flags]`",
    "4. Run with structured output: `loom <server> <tool> [flags] --output json` (pass `--yes` for guarded tools)",
    "5. Async jobs: `loom <server> <tool> --async [flags]` then `loom task wait <id>` / `loom task cancel <id>`",
    "6. Resources & prompts: `loom resource list|read <uri>`, `loom prompt list|get <server> <name>`",
    "",
    "Refused calls return `kind`, `suggest`, `missingRequired`, `nextCommand`, and compact `schema` so you can fix flags in one turn.",
  ].join("\n");

  return {
    markdown,
    servers: serverCount,
    tools: totalTools,
    estimatedTokens: estimateTokens(markdown),
  };
}

export function parseDryRunPreview(body: Record<string, unknown>): DryRunPreview | undefined {
  if (body.dryRun !== true) return undefined;
  const rawArgs = body.arguments;
  const args =
    rawArgs && typeof rawArgs === "object" && !Array.isArray(rawArgs)
      ? (rawArgs as Record<string, unknown>)
      : {};
  const rawAnn = body.annotations;
  const annotations =
    rawAnn && typeof rawAnn === "object" && !Array.isArray(rawAnn)
      ? (rawAnn as ToolAnnotations)
      : undefined;
  return {
    server: typeof body.server === "string" ? body.server : "",
    tool: typeof body.tool === "string" ? body.tool : "",
    backendTool: typeof body.backendTool === "string" ? body.backendTool : "",
    arguments: args,
    requiresConfirm: Boolean(body.requiresConfirm),
    annotations,
    cliCommand: typeof body.cliCommand === "string" ? body.cliCommand : "",
  };
}

export function parseCallResponse(
  status: number,
  body: Record<string, unknown>,
  elapsedMs: number,
): CallResponse {
  if (status >= 200 && status < 300) {
    return {
      ok: true,
      status,
      result: body.result as McpCallResult | undefined,
      dryRun: parseDryRunPreview(body),
      help: typeof body.help === "string" ? body.help : undefined,
      output: typeof body.output === "string" ? body.output : undefined,
      cached: Boolean(body.cached),
      durationMs: typeof body.durationMs === "number" ? body.durationMs : elapsedMs,
    };
  }
  const kind = typeof body.kind === "string" ? body.kind : undefined;
  return {
    ok: false,
    status,
    confirmRequired: status === 403 && kind === "confirm_required",
    error: typeof body.error === "string" ? body.error : `the daemon answered ${status}`,
    kind,
    flag: typeof body.flag === "string" ? body.flag : null,
    suggest: typeof body.suggest === "string" ? body.suggest : null,
    removed: Boolean(body.removed),
  };
}

export function formatDryRunArguments(preview: DryRunPreview): string {
  return JSON.stringify(preview.arguments, null, 2);
}

export function isLocalTransport(transport: TransportKind): boolean {
  return transport === "stdio" || transport === "cli";
}

export function isAuthExpired(auth?: ServerAuthInfo | null): boolean {
  if (!auth?.expiresAt) return false;
  return auth.expiresAt <= Math.floor(Date.now() / 1000);
}

export function how(server: ServerSummary): string {
  if (isLocalTransport(server.transport)) {
    return [server.command, ...(server.args ?? [])].filter(Boolean).join(" ");
  }
  return server.url ?? "";
}

/** Split an argument string into tokens, respecting simple single or double quotes. */
export function splitArgsLine(line: string): string[] {
  const tokens: string[] = [];
  let current = "";
  let quote: "'" | '"' | null = null;
  let inToken = false;

  for (let i = 0; i < line.length; i++) {
    const ch = line[i];
    if (quote) {
      if (ch === quote) {
        quote = null;
      } else if (ch === "\\" && quote === '"' && i + 1 < line.length) {
        current += line[++i];
      } else {
        current += ch;
      }
      inToken = true;
      continue;
    }
    if (ch === "'" || ch === '"') {
      quote = ch;
      inToken = true;
      continue;
    }
    if (/\s/.test(ch)) {
      if (inToken) {
        tokens.push(current);
        current = "";
        inToken = false;
      }
      continue;
    }
    current += ch;
    inToken = true;
  }
  if (inToken) tokens.push(current);
  return tokens;
}

export function joinArgsLine(args?: string[]): string {
  if (!args || args.length === 0) return "";
  return args.map((arg) => (/\s/.test(arg) ? shellQuote(arg) : arg)).join(" ");
}

export function parseGlobList(raw: string): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const part of raw.split(/[,\n]/)) {
    const trimmed = part.trim();
    if (!trimmed || seen.has(trimmed)) continue;
    seen.add(trimmed);
    out.push(trimmed);
  }
  return out;
}

export function formatGlobList(globs?: string[]): string {
  if (!globs || globs.length === 0) return "";
  return globs.join(", ");
}

/** `python3 -u fake.py` becomes command `python3` and args `["-u", "fake.py"]`. */
export function splitCommand(line: string): { command: string; args: string[] } | null {
  const parts = splitArgsLine(line);
  const [command, ...args] = parts;
  return command ? { command, args } : null;
}

export function kebab(name: string): string {
  return name
    .replace(/([a-z0-9])([A-Z])/g, "$1-$2")
    .replaceAll("_", "-")
    .toLowerCase();
}

export function toolServerName(tool: ToolSummary, knownServers: string[] = []): string {
  if (tool.server) return tool.server;
  let best = "";
  for (const name of knownServers) {
    const prefix = `${name}__`;
    if (tool.name.startsWith(prefix) && name.length > best.length) {
      best = name;
    }
  }
  if (best) return best;
  const idx = tool.name.indexOf("__");
  return idx > 0 ? tool.name.slice(0, idx) : "";
}

export function toolBackendName(tool: ToolSummary, knownServers: string[] = []): string {
  if (tool.backendName) return tool.backendName;
  const server = toolServerName(tool, knownServers);
  const prefix = `${server}__`;
  if (server && tool.name.startsWith(prefix)) {
    return tool.name.slice(prefix.length);
  }
  return tool.name;
}

export function commandOf(server: string, routerName: string, backendName?: string): string {
  if (backendName) return `loom call ${server} ${kebab(backendName)}`;
  const prefix = `${server}__`;
  const tool = routerName.startsWith(prefix) ? routerName.slice(prefix.length) : routerName;
  if (!tool) return `loom call ${routerName}`;
  return `loom call ${server} ${kebab(tool)}`;
}

export function effectiveShimMode(
  shimsRes?: ShimsResponse | null,
  statusRes?: Status | null,
): ShimMode {
  if (shimsRes?.shimMode) return shimsRes.shimMode;
  if (statusRes?.shimMode) return statusRes.shimMode;
  if (shimsRes && shimsRes.autoShims === false) return "off";
  if (statusRes && statusRes.autoShims === false) return "off";
  return "server";
}

export function formatShimsTilePreview(
  shimsRes?: ShimsResponse | null,
  statusRes?: Status | null,
): string {
  if (!shimsRes && !statusRes) return "export PATH=…";
  const mode = effectiveShimMode(shimsRes, statusRes);
  if (mode === "off") return "Disabled (use loom)";
  if (!shimsRes) return "export PATH=…";
  const count = shimsRes.shims.length;
  if (mode === "server") {
    return `${count} server ${count === 1 ? "command" : "commands"}`;
  }
  return `${count} live ${count === 1 ? "command" : "commands"}`;
}

export function shimsBarLabel(
  shimsRes?: ShimsResponse | null,
  statusRes?: Status | null,
): string {
  if (!shimsRes) return "CLI PATH";
  const mode = effectiveShimMode(shimsRes, statusRes);
  if (mode === "off") return "CLI Shims · Off";
  const count = shimsRes.shims.length;
  if (mode === "server") {
    return `PATH · ${count} server ${count === 1 ? "shim" : "shims"}`;
  }
  return `PATH · ${count} ${count === 1 ? "shim" : "shims"}`;
}

export function shimSyncToast(res: ShimsResponse, requestedMode?: ShimMode): string {
  const mode = res.shimMode ?? requestedMode ?? (res.autoShims === false ? "off" : "server");
  if (mode === "off") return "CLI shims disabled (use loom call)";
  const count = res.shims.length;
  if (mode === "server") {
    return `Synced ${count} server ${count === 1 ? "shim" : "shims"}`;
  }
  return `Synced ${count} CLI ${count === 1 ? "shim" : "shims"}`;
}

export function serverShimOf(server: string, tool: ToolSummary): string {
  const cli = tool.cliCommand?.trim();
  if (cli && cli.startsWith("loom call ")) {
    const rest = cli.slice("loom call ".length).trim();
    if (rest) return rest;
  }
  const displayTool = tool.alias?.trim() || toolBackendName(tool, [server]);
  return `${server} ${kebab(displayTool)}`;
}

export function shimOf(server: string, tool: ToolSummary): string {
  if (tool.shimCommand) return tool.shimCommand;
  const displayTool = tool.alias?.trim() || toolBackendName(tool, [server]);
  return `${server}-${kebab(displayTool)}`;
}

export function scalarSchemaType(prop?: JsonSchemaProperty): string {
  if (!prop?.type) return "json";
  if (typeof prop.type === "string") return prop.type;
  const nonNull = prop.type.filter((t) => t !== "null");
  return nonNull.length === 1 ? nonNull[0] : "json";
}

export function shellQuote(value: string): string {
  if (/^[A-Za-z0-9_./:@%+=,-]+$/.test(value)) return value;
  return `'${value.replaceAll("'", "'\\''")}'`;
}

export function buildCliFlagPreview(
  baseCmd: string,
  props: Record<string, JsonSchemaProperty>,
  values: Record<string, string | boolean>,
): string {
  const parts = [baseCmd];
  for (const [key, spec] of Object.entries(props)) {
    const val = values[key];
    if (val === undefined || val === "") continue;
    const kind = scalarSchemaType(spec);
    const flag = `--${kebab(key)}`;
    if (kind === "boolean") {
      if (val === true) parts.push(flag);
      else if (val === false) parts.push(`--no-${kebab(key)}`);
      continue;
    }
    const text = String(val).trim();
    if (!text) continue;
    if (kind === "array") {
      for (const item of parseArrayInput(text)) {
        parts.push(flag, shellQuote(item));
      }
      continue;
    }
    parts.push(flag, shellQuote(text));
  }
  return parts.join(" ");
}

export function buildArgvFromForm(
  props: Record<string, JsonSchemaProperty>,
  values: Record<string, string | boolean>,
): string[] {
  const argv: string[] = [];
  for (const [key, spec] of Object.entries(props)) {
    const val = values[key];
    if (val === undefined || val === "") continue;
    const kind = scalarSchemaType(spec);
    const flag = `--${key}`;
    if (kind === "boolean") {
      if (val === true) argv.push(flag);
      else if (val === false) argv.push(`${flag}=false`);
      continue;
    }
    const text = String(val).trim();
    if (!text) continue;
    if (kind === "array") {
      for (const item of parseArrayInput(text)) {
        argv.push(flag, item);
      }
      continue;
    }
    argv.push(flag, text);
  }
  return argv;
}

function parseArrayInput(text: string): string[] {
  return text.startsWith("[")
    ? tryParseArray(text)
    : text
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean);
}

function tryParseArray(raw: string): string[] {
  try {
    const parsed = JSON.parse(raw);
    if (Array.isArray(parsed)) {
      return parsed.map((item) => (typeof item === "string" ? item : JSON.stringify(item)));
    }
  } catch {
    // Fall through to single raw item.
  }
  return [raw];
}

export function formatClock(ms: number): string {
  const d = new Date(ms);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

export function formatRelativeTime(ms?: number | null): string {
  if (!ms) return "—";
  const diffSec = Math.max(0, Math.floor((Date.now() - ms) / 1000));
  if (diffSec < 10) return "just now";
  if (diffSec < 60) return `${diffSec}s ago`;
  const diffMin = Math.floor(diffSec / 60);
  if (diffMin < 60) return `${diffMin}m ago`;
  const diffHr = Math.floor(diffMin / 60);
  if (diffHr < 24) return `${diffHr}h ago`;
  const diffDay = Math.floor(diffHr / 24);
  return `${diffDay}d ago`;
}

export function formatExpiry(unixSecs?: number | null): string {
  if (!unixSecs) return "no expiry reported";
  const now = Math.floor(Date.now() / 1000);
  const delta = unixSecs - now;
  if (delta <= 0) return "expired";
  if (delta < 3600) return `expires in ${Math.max(1, Math.floor(delta / 60))}m`;
  if (delta < 86400) return `expires in ${Math.floor(delta / 3600)}h`;
  return `expires in ${Math.floor(delta / 86400)}d`;
}

export function extractResultText(result?: McpCallResult): string {
  if (!result) return "";
  const lines: string[] = [];
  for (const item of result.content ?? []) {
    if (item.type === "text" && typeof item.text === "string") {
      lines.push(item.text);
    } else {
      const detail = item.mimeType || item.uri || item.resource?.uri || "";
      lines.push(`[${item.type}${detail ? ` ${detail}` : ""}]`);
    }
  }
  if (lines.length === 0 && result.structuredContent !== undefined) {
    return JSON.stringify(result.structuredContent, null, 2);
  }
  return lines.join("\n");
}

export async function copyToClipboard(text: string): Promise<boolean> {
  try {
    await Clipboard.writeText(text);
    return true;
  } catch {
    return false;
  }
}

export async function openExternalUrl(url: string): Promise<boolean> {
  try {
    await openUrl(url);
    return true;
  } catch {
    return false;
  }
}
