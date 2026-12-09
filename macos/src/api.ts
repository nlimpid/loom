// The window's view of the daemon. Every call goes to the control API
// (`src/control.rs`); the daemon reloads its pool when the file changes,
// so a server added here is a server the next MCP tools/list sees.

import { DEFAULT_PORT } from "./daemon";

export const DEFAULT_DAEMON = `http://127.0.0.1:${DEFAULT_PORT}`;

export interface ServerRow {
  name: string;
  enabled: boolean;
  transport: "stdio" | "http" | "sse";
  command?: string | null;
  args?: string[];
  cwd?: string | null;
  url?: string | null;
  about?: string | null;
  hasHeaders?: boolean;
  envKeys?: string[];
}

export interface ToolRow {
  name: string;
  description?: string;
  inputSchema?: { properties?: Record<string, unknown> };
}

export interface Status {
  running: boolean;
  listen: string;
  mcp: string;
  config: string;
  servers: number;
  enabled: number;
}

export interface AddServer {
  name: string;
  enabled: boolean;
  transport: "stdio" | "http" | "sse";
  command?: string;
  args?: string[];
  env?: Record<string, string>;
  url?: string;
  headers?: Record<string, string>;
  about?: string;
}

let token: string | null = null;

/** The daemon token. Every `/api` route refuses a request without it. */
export function setToken(next: string | null) {
  token = next;
}

async function call<T>(base: string, path: string, init?: RequestInit): Promise<T> {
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
  let body: { error?: string } = {};
  if (text) {
    try {
      body = JSON.parse(text);
    } catch {
      throw new Error(`the daemon answered ${res.status}, not JSON`);
    }
  }
  if (!res.ok) throw new Error(body.error ?? `the daemon answered ${res.status}`);
  return body as T;
}

export const api = {
  status: (base: string) => call<Status>(base, "/api/status"),
  servers: (base: string) => call<{ servers: ServerRow[] }>(base, "/api/servers"),
  tools: (base: string) => call<{ tools: ToolRow[] }>(base, "/api/tools"),
  add: (base: string, server: AddServer) =>
    call<{ servers: ServerRow[] }>(base, "/api/servers", { method: "POST", body: JSON.stringify(server) }),
  enabled: (base: string, name: string, enabled: boolean) =>
    call<{ servers: ServerRow[] }>(base, `/api/servers/${encodeURIComponent(name)}/enabled`, {
      method: "POST",
      body: JSON.stringify({ enabled }),
    }),
  remove: (base: string, name: string) =>
    call<{ servers: ServerRow[] }>(base, `/api/servers/${encodeURIComponent(name)}`, { method: "DELETE" }),
};

export function how(server: ServerRow): string {
  if (server.transport === "stdio") {
    return [server.command, ...(server.args ?? [])].filter(Boolean).join(" ");
  }
  return server.url ?? "";
}

/** `python3 -u fake.py` becomes command `python3` and args `["-u", "fake.py"]`. */
export function splitCommand(line: string): { command: string; args: string[] } | null {
  const parts = line.trim().split(/\s+/).filter(Boolean);
  const [command, ...args] = parts;
  return command ? { command, args } : null;
}
