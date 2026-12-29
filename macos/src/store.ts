// Shared fine-grained signal store for the Loom desktop window.
// All data comes from the daemon's `/api/*` control endpoints; lightweight
// `/api/events?since=<seq>` polling keeps views live without heavy refetching.

import { signal } from "nsh";
import { api, copyToClipboard, setToken } from "./api";
import { DEFAULT_PORT, ensureDaemon, restartDaemon, stopDaemon } from "./daemon";
import type {
  McpConfigResponse,
  NavTab,
  ServerSummary,
  ShimsResponse,
  Status,
  TaskEntry,
  ToastMessage,
  ToolSummary,
  TraceEntry,
} from "./types";

export const daemon = signal(`http://127.0.0.1:${DEFAULT_PORT}`);
export const status = signal<Status | null>(null);
export const down = signal<string | null>(null);
export const servers = signal<ServerSummary[]>([]);
export const tools = signal<ToolSummary[]>([]);
export const traces = signal<TraceEntry[]>([]);
export const tasks = signal<TaskEntry[]>([]);
export const shims = signal<ShimsResponse | null>(null);
export const mcpConfig = signal<McpConfigResponse | null>(null);

export const activeTab = signal<NavTab>("library");
export const toast = signal<ToastMessage | null>(null);
export const copiedKey = signal<string | null>(null);
export const refreshing = signal(false);
export const restartingDaemon = signal(false);

// Cross-page deep-link selection state.
export const enhancementServer = signal<string | null>(null);
export const toolsServerFilter = signal<string>("all");
export const selectedToolName = signal<string | null>(null);

let lastEventSeq = -1;
let toastTimer: ReturnType<typeof setTimeout> | null = null;
let copiedTimer: ReturnType<typeof setTimeout> | null = null;
let inFlight = false;
let liveToolsInFlight = false;
let consecutiveCoreFailures = 0;

export function baseUrl(): string {
  return daemon().replace(/\/$/, "");
}

export function showToast(text: string, tone: "neutral" | "error" = "neutral") {
  toast.set({ text, tone });
  if (toastTimer) clearTimeout(toastTimer);
  toastTimer = setTimeout(() => {
    toast.set(null);
    toastTimer = null;
  }, 4200);
}

export function reportError(e: unknown) {
  showToast(e instanceof Error ? e.message : String(e), "error");
}

export async function copyWithFeedback(key: string, text: string, label?: string) {
  const ok = await copyToClipboard(text);
  if (ok) {
    copiedKey.set(key);
    if (copiedTimer) clearTimeout(copiedTimer);
    copiedTimer = setTimeout(() => {
      if (copiedKey() === key) copiedKey.set(null);
      copiedTimer = null;
    }, 1800);
    if (label) showToast(`Copied ${label}`);
  } else {
    showToast("Could not write to clipboard", "error");
  }
}

export function openEnhancementsFor(serverName: string) {
  enhancementServer.set(serverName);
  activeTab.set("enhancements");
}

export function openToolsForServer(serverName: string) {
  toolsServerFilter.set(serverName);
  activeTab.set("tools");
}

export async function refreshCore(): Promise<boolean> {
  const base = baseUrl();
  try {
    const [statusRes, serversRes] = await Promise.all([api.status(base), api.servers(base)]);
    consecutiveCoreFailures = 0;
    status.set(statusRes);
    servers.set(serversRes.servers);
    down.set(null);
    if (typeof statusRes.eventSeq === "number") {
      lastEventSeq = statusRes.eventSeq;
    }
    const currentEnh = enhancementServer();
    if (!currentEnh || !serversRes.servers.some((s) => s.name === currentEnh)) {
      const preferred =
        serversRes.servers.find((s) => !s.mergeInto)?.name ?? serversRes.servers[0]?.name ?? null;
      enhancementServer.set(preferred);
    }
    return true;
  } catch (e) {
    consecutiveCoreFailures += 1;
    if (servers().length === 0 || consecutiveCoreFailures >= 2) {
      status.set(null);
      down.set(e instanceof Error ? e.message : String(e));
    }
    return false;
  }
}

export async function refreshTools(opts?: { cachedOnly?: boolean }) {
  try {
    const res = await api.tools(baseUrl(), {
      includeDisabled: true,
      cachedOnly: opts?.cachedOnly,
    });
    tools.set(res.tools);
  } catch {
    // Keep last known tool list if a single backend is slow or starting.
  }
}

/**
 * Triggers a non-blocking live tool discovery refresh without stalling
 * `inFlight` or startup. Deduplicates overlapping live discovery calls.
 */
export async function refreshToolsInBackground() {
  if (liveToolsInFlight || restartingDaemon()) return;
  liveToolsInFlight = true;
  try {
    await refreshTools({ cachedOnly: false });
    await Promise.all([refreshCore(), refreshShims()]);
  } finally {
    liveToolsInFlight = false;
  }
}

export async function refreshActivity() {
  const base = baseUrl();
  try {
    const res = await api.traces(base, { limit: 150 });
    traces.set(res.traces);
    if (typeof res.eventSeq === "number") lastEventSeq = res.eventSeq;
  } catch {
    // Ignore when endpoint is unavailable on an older daemon.
  }
  try {
    const res = await api.tasks(base);
    tasks.set(res.tasks);
  } catch {
    // Tasks endpoint is optional.
  }
}

export async function refreshShims() {
  try {
    shims.set(await api.shims(baseUrl()));
  } catch {
    // Shims endpoint is optional on an older daemon.
  }
}

export async function refreshMcpConfig() {
  try {
    mcpConfig.set(await api.mcpConfig(baseUrl()));
  } catch {
    // Fallback snippets are synthesized in LibraryPage if needed.
  }
}

export async function refreshAll() {
  if (inFlight) return;
  inFlight = true;
  refreshing.set(true);
  try {
    const ok = await refreshCore();
    if (ok) {
      await Promise.all([
        refreshTools({ cachedOnly: true }),
        refreshActivity(),
        refreshShims(),
        refreshMcpConfig(),
      ]);
    }
  } finally {
    inFlight = false;
    refreshing.set(false);
  }
}

export function stopManagedDaemon() {
  stopDaemon();
}

export async function restartManagedDaemon() {
  if (restartingDaemon()) return;
  restartingDaemon.set(true);
  consecutiveCoreFailures = 0;
  down.set(null);
  showToast("Restarting Loom daemon…");
  try {
    const started = await restartDaemon();
    daemon.set(started.address);
    setToken(started.token);
    if (started.note) {
      status.set(null);
      down.set(started.note);
      showToast(started.note, "error");
      return;
    }
    await refreshAll();
    showToast("Loom daemon restarted");
  } catch (e) {
    const message = e instanceof Error ? e.message : String(e);
    status.set(null);
    down.set(message);
    showToast(message, "error");
  } finally {
    restartingDaemon.set(false);
  }
}

async function pollTick() {
  if (inFlight || restartingDaemon()) return;
  const base = baseUrl();
  if (!status()) {
    await refreshAll();
    return;
  }
  try {
    const ev = await api.events(base, Math.max(0, lastEventSeq));
    if (ev.changed || ev.eventSeq !== lastEventSeq) {
      lastEventSeq = ev.eventSeq;
      await refreshAll();
    }
  } catch {
    // Fallback if `/api/events` is not implemented or daemon restarted.
    await refreshCore();
  }
}

export function startDaemonLoop(): () => void {
  let disposed = false;
  let timer: ReturnType<typeof setInterval> | null = null;

  ensureDaemon().then((started) => {
    if (disposed) return;
    daemon.set(started.address);
    setToken(started.token);
    if (started.note) {
      down.set(started.note);
      showToast(started.note, "error");
    }
    refreshAll();
    timer = setInterval(() => {
      if (!disposed) void pollTick();
    }, 1500);
  });

  return () => {
    disposed = true;
    if (timer) clearInterval(timer);
  };
}
