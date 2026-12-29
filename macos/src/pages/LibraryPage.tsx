// Magpie-inspired Library page: one quiet surface listing configured MCP servers,
// live status marks, inline details, add/edit form, and one-click client setup.

import { effect, Scroll, signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import {
  activeMergeTarget,
  api,
  commandOf,
  fallbackAgentSkill,
  formatExpiry,
  formatRelativeTime,
  formatTokenBudget,
  how,
  isAuthExpired,
  isLocalTransport,
  openExternalUrl,
  toolServerName,
} from "../api";
import { ServerForm } from "../components/ServerForm";
import {
  Chip,
  CopyStrip,
  EmptyState,
  FilterPill,
  MetaRow,
  Press,
  SectionLabel,
  StatusMark,
  ToggleSwitch,
  type MarkState,
} from "../components/Ui";
import {
  baseUrl,
  copiedKey,
  copyWithFeedback,
  daemon,
  mcpConfig,
  openEnhancementsFor,
  openToolsForServer,
  refreshAll,
  refreshing,
  reportError,
  servers,
  showToast,
  status,
  tools,
} from "../store";
import type { AgentSkillResponse, ServerSummary } from "../types";

type ClientTab = "claude" | "cursor" | "codex" | "generic" | "agent-cli";

const expandedServer = signal<string | null>(null);
const formOpen = signal(false);
const editingServer = signal<ServerSummary | null>(null);
const connectOpen = signal(false);
const clientTab = signal<ClientTab>("claude");
const agentSkill = signal<AgentSkillResponse | null>(null);
const skillReloadNonce = signal(0);
const busyServer = signal<string | null>(null);
const busyAuth = signal<string | null>(null);

function serverMark(server: ServerSummary): MarkState {
  if (!server.enabled) return "off";
  if (server.status === "error") return "error";
  if (server.status === "connected") return "connected";
  return "idle";
}

function statusText(server: ServerSummary): string {
  if (!server.enabled) return "Disabled";
  if (server.status === "error") return "Error";
  if (server.status === "connected") return "Connected";
  return "Idle (starts on demand)";
}

function authLabel(server: ServerSummary): string | null {
  if (isLocalTransport(server.transport)) return null;
  const auth = server.auth;
  if (!auth || auth.state === "none") return null;
  if (auth.state === "signed-in") return `Signed in · ${formatExpiry(auth.expiresAt)}`;
  if (auth.state === "pending") return "Waiting for browser consent";
  if (auth.state === "failed") return `Failed${auth.error ? ` (${auth.error})` : ""}`;
  return "Not signed in";
}

function upgradesFor(server: ServerSummary): string[] {
  if (server.activeEnhancements && server.activeEnhancements.length > 0) {
    return server.activeEnhancements;
  }
  const base: string[] = [];
  if (server.transport === "stdio") base.push("Stdio -> Streamable HTTP");
  else if (server.transport === "cli") base.push("CLI Provider v1");
  else if (server.transport === "sse") base.push("Legacy SSE -> Streamable HTTP");
  else base.push("Streamable HTTP Proxy");
  base.push("Live Schema Diff");
  base.push("Dynamic CLI");
  if (server.enhance?.catalogMode === "progressive") base.push("Progressive MCP");
  if (server.mergedSources && server.mergedSources.length > 0) {
    base.push(`Merged (+${server.mergedSources.length})`);
  }
  if (server.enhance?.normalizeStructuredOutput) base.push("Structured Output");
  if (server.enhance?.guardDestructive) base.push("Destructive Guard");
  if (server.enhance?.cacheTtlSecs) base.push(`Cache ${server.enhance.cacheTtlSecs}s`);
  if (server.enhance?.maxRetries) base.push(`Retry x${server.enhance.maxRetries}`);
  if (server.pollSecs) base.push(`Poll ${server.pollSecs}s`);
  return base;
}

function customEnhancementCount(server: ServerSummary): number {
  const e = server.enhance;
  let count = 0;
  if (server.pollSecs) count++;
  if (server.callSecs) count++;
  if (e?.catalogMode === "progressive") count++;
  if (e?.includeTools && e.includeTools.length > 0) count++;
  if (e?.excludeTools && e.excludeTools.length > 0) count++;
  if (e?.normalizeStructuredOutput) count++;
  if (e?.guardDestructive) count++;
  if (e?.cacheTtlSecs) count++;
  if (e?.maxRetries) count++;
  if (e?.maxConcurrency) count++;
  if (e?.rateLimitRpm) count++;
  if (e?.tools) count += Object.keys(e.tools).length;
  return count;
}

function fallbackSnippet(tab: "claude" | "cursor" | "codex" | "generic", url: string): string {
  if (tab === "codex") {
    return `[mcp_servers.loom]\nurl = "${url}"`;
  }
  return JSON.stringify(
    {
      mcpServers: {
        loom: {
          type: "http",
          url,
        },
      },
    },
    null,
    2,
  );
}

export function LibraryPage() {
  const startAdd = () => {
    editingServer.set(null);
    formOpen.set(true);
  };

  const startEdit = (server: ServerSummary) => {
    editingServer.set(server);
    formOpen.set(true);
  };

  const closeForm = () => {
    formOpen.set(false);
    editingServer.set(null);
  };

  const reloadAll = async () => {
    try {
      await api.reload(baseUrl());
      await refreshAll();
      skillReloadNonce.update((n) => n + 1);
      showToast("Reloaded loom.json");
    } catch {
      await refreshAll();
      skillReloadNonce.update((n) => n + 1);
    }
  };

  return (
    <View class="flex-1 bg-background">
      <View class="flex-row items-center justify-between gap-3 px-6 pb-3.5 pt-5">
        <View class="min-w-0 flex-1 gap-0.5">
          <Text class="text-[16px] font-semibold tracking-tight text-foreground">Library</Text>
          <Text class="text-[12px] text-muted-foreground" style={{ numberOfLines: 1 }}>
            {status()
              ? `${servers().filter((s) => s.enabled).length} of ${servers().length} active behind ${status()?.mcp ?? `${baseUrl()}/mcp`} · ${status()?.totalTools ?? tools().length} tools`
              : "Connecting to local Loom daemon…"}
          </Text>
        </View>
        <View class="flex-row items-center gap-2">
          <Press
            label={refreshing() ? "Reloading…" : "Reload"}
            disabled={refreshing()}
            onPress={() => void reloadAll()}
          />
          <Press
            label={formOpen() ? "Close" : "+ Add Server"}
            variant="primary"
            onPress={() => (formOpen() ? closeForm() : startAdd())}
          />
        </View>
      </View>

      <Scroll class="flex-1">
        <View class="gap-3 px-6 pb-8 pt-1">
          {formOpen() ? (
            <ServerForm initial={editingServer()} onClose={closeForm} />
          ) : null}

          {status() && servers().length === 0 && !formOpen() ? (
            <EmptyState
              title="No MCP servers configured"
              body="Add a stdio command, Streamable HTTP, or legacy SSE server once. Loom merges all tools behind /mcp, adds protocol upgrades, and creates live CLI commands automatically."
              actionLabel="+ Add your first server"
              onAction={startAdd}
            />
          ) : null}

          {servers().length > 0 ? (
            <View class="gap-2">
              {servers().map((server) => (
                <ServerCard server={server} onEdit={() => startEdit(server)} />
              ))}
            </View>
          ) : null}

          <ConnectClientsCard />
        </View>
      </Scroll>
    </View>
  );
}

function ServerCard(props: { server: ServerSummary; onEdit: () => void }) {
  const toggleRow = () => {
    const name = props.server.name;
    expandedServer.set(expandedServer() === name ? null : name);
  };

  const toggleEnabled = async (enabled: boolean) => {
    try {
      await api.enabled(baseUrl(), props.server.name, enabled);
      await refreshAll();
      showToast(`${props.server.name} ${enabled ? "enabled" : "disabled"}`);
    } catch (e) {
      reportError(e);
    }
  };

  const refreshOne = async () => {
    busyServer.set(props.server.name);
    try {
      const res = await api.refreshServer(baseUrl(), props.server.name);
      await refreshAll();
      showToast(
        res.changed
          ? `${props.server.name}: schema updated (${res.tools.length} tools)`
          : `${props.server.name}: ${res.tools.length} tools up to date`,
      );
    } catch (e) {
      reportError(e);
    } finally {
      busyServer.set(null);
    }
  };

  const removeOne = async () => {
    try {
      await api.remove(baseUrl(), props.server.name);
      if (expandedServer() === props.server.name) expandedServer.set(null);
      showToast(`Removed ${props.server.name}`);
      await refreshAll();
    } catch (e) {
      reportError(e);
    }
  };

  const openSignIn = async () => {
    const loginUrl = `${baseUrl()}/login/${encodeURIComponent(props.server.name)}`;
    const ok = await openExternalUrl(loginUrl);
    if (!ok) {
      await copyWithFeedback(`login:${props.server.name}`, loginUrl, "sign-in URL");
    }
  };

  const signOut = async () => {
    busyAuth.set(props.server.name);
    try {
      await api.clearAuth(baseUrl(), props.server.name);
      await refreshAll();
      showToast(`Signed out of ${props.server.name}`);
    } catch (e) {
      reportError(e);
    } finally {
      busyAuth.set(null);
    }
  };

  const mineTools = () => {
    const names = servers().map((s) => s.name);
    return tools().filter((t) => toolServerName(t, names) === props.server.name);
  };

  const toolCount = () => props.server.toolCount ?? mineTools().length;

  const configuredMergeTarget = () => {
    const target = props.server.mergeInto?.trim();
    if (!target || target === props.server.name) return null;
    return servers().some((s) => s.name === target) ? target : null;
  };

  const quickTargetForEnhancements = () => configuredMergeTarget() || props.server.name;

  const quickTargetForTools = () =>
    activeMergeTarget(props.server, servers()) ||
    (mineTools().length === 0 ? configuredMergeTarget() : null) ||
    props.server.name;

  return (
    <View class="overflow-hidden rounded-xl border border-border bg-card">
      <View class="flex-row items-center gap-3 px-4 py-3">
        <Button
          accessibilityLabel={props.server.name}
          onPress={toggleRow}
          class="min-w-0 flex-1 flex-row items-center gap-3 active:opacity-70"
        >
          <StatusMark state={serverMark(props.server)} />
          <View class="min-w-0 flex-1 gap-0.5">
            <View class="flex-row flex-wrap items-center gap-1.5">
              <Text
                class={`text-[13.5px] font-medium ${
                  props.server.enabled ? "text-foreground" : "text-muted-foreground"
                }`}
                style={{ numberOfLines: 1 }}
              >
                {props.server.name}
              </Text>
              <Chip label={props.server.transport} mono />
              {props.server.mergedSources && props.server.mergedSources.length > 0 ? (
                <Chip label={`merged (+${props.server.mergedSources.length})`} tone="accent" />
              ) : null}
              {props.server.mergeInto ? (
                <Chip label={`-> ${props.server.mergeInto}`} tone="outline" mono />
              ) : null}
              {props.server.enabled && !props.server.mergeInto ? (
                <Chip label={`${toolCount()} ${toolCount() === 1 ? "tool" : "tools"}`} />
              ) : null}
              {customEnhancementCount(props.server) > 0 ? (
                <Chip
                  label={`${customEnhancementCount(props.server)} enhanced`}
                  tone="accent"
                />
              ) : null}
              {props.server.auth?.state === "needed" ||
              props.server.auth?.state === "failed" ||
              (props.server.auth?.state === "signed-in" && isAuthExpired(props.server.auth)) ? (
                <Chip
                  label={props.server.auth?.state === "failed" ? "auth failed" : "sign in"}
                  tone={props.server.auth?.state === "failed" ? "danger" : "outline"}
                />
              ) : null}
            </View>
            <Text class="text-[12px] text-muted-foreground" style={{ numberOfLines: 1 }}>
              {props.server.about || how(props.server) || props.server.transport}
            </Text>
          </View>
        </Button>
        <ToggleSwitch
          checked={props.server.enabled}
          onChange={(checked) => void toggleEnabled(checked)}
          label={`${props.server.name} ${props.server.enabled ? "on" : "off"}`}
        />
      </View>

      {expandedServer() === props.server.name ? (
        <View class="gap-3.5 border-t border-border bg-background/40 px-4 py-3.5">
          {props.server.lastError ? (
            <View class="rounded-lg border border-destructive/30 bg-card px-3 py-2">
              <Text class="text-[12px] text-destructive">{props.server.lastError}</Text>
            </View>
          ) : null}

          <View class="gap-1.5">
            <MetaRow label="Status" value={statusText(props.server)} />
            <MetaRow
              label={isLocalTransport(props.server.transport) ? "Command" : "Endpoint"}
              value={how(props.server) || "—"}
              mono
            />
            {props.server.transport === "cli" ? (
              <MetaRow
                label="Manifest Args"
                value={
                  props.server.manifestArgs && props.server.manifestArgs.length > 0
                    ? props.server.manifestArgs.join(" ")
                    : "--loom-manifest (default)"
                }
                mono
              />
            ) : null}
            {props.server.transport === "cli" ? (
              <MetaRow
                label="Call Args"
                value={
                  props.server.callArgs && props.server.callArgs.length > 0
                    ? props.server.callArgs.join(" ")
                    : "--loom-call (default)"
                }
                mono
              />
            ) : null}
            {props.server.mergeInto ? (
              <MetaRow
                label="Merged Into"
                value={`${props.server.mergeInto}${props.server.mergeOverride ? " (overrides matching tools)" : " (fills missing tools)"}`}
                mono
              />
            ) : null}
            {props.server.mergedSources && props.server.mergedSources.length > 0 ? (
              <MetaRow
                label="Merged Providers"
                value={props.server.mergedSources.join(", ")}
                mono
              />
            ) : null}
            {props.server.cwd ? <MetaRow label="Directory" value={props.server.cwd} mono /> : null}
            {props.server.hasHeaders ? (
              <MetaRow label="Headers" value="Configured (kept private off wire)" />
            ) : null}
            {props.server.envKeys && props.server.envKeys.length > 0 ? (
              <MetaRow label="Env Keys" value={props.server.envKeys.join(", ")} mono />
            ) : null}
            {authLabel(props.server) ? (
              <View class="flex-row items-start gap-3">
                <Text class="w-24 shrink-0 pt-0.5 text-[12px] text-muted-foreground">OAuth</Text>
                <View class="min-w-0 flex-1 flex-row items-center justify-between gap-2">
                  <View class="min-w-0 flex-1 gap-0.5">
                    <Text class="text-[12.5px] text-foreground" style={{ numberOfLines: 1 }}>
                      {authLabel(props.server) ?? ""}
                    </Text>
                    <Text class="text-[11px] text-muted-foreground" style={{ numberOfLines: 1 }}>
                      Shared across all MCP clients and CLI
                    </Text>
                  </View>
                  <View class="flex-row items-center gap-1.5">
                    {props.server.auth?.state === "signed-in" ? (
                      <Press
                        label={busyAuth() === props.server.name ? "Signing out…" : "Sign out"}
                        compact
                        variant="danger"
                        disabled={busyAuth() === props.server.name}
                        onPress={() => void signOut()}
                      />
                    ) : null}
                    <Press
                      label={
                        props.server.auth?.state === "signed-in" &&
                        !isAuthExpired(props.server.auth)
                          ? "Sign in again"
                          : "Sign in"
                      }
                      compact
                      variant={
                        props.server.auth?.state === "signed-in" &&
                        !isAuthExpired(props.server.auth)
                          ? "secondary"
                          : "primary"
                      }
                      onPress={() => void openSignIn()}
                    />
                  </View>
                </View>
              </View>
            ) : null}
            {props.server.stats ? (
              <MetaRow
                label="Telemetry"
                value={`${props.server.stats.calls} calls · ${props.server.stats.errors} errors · ${Math.round(props.server.stats.avgLatencyMs)}ms avg · changed ${formatRelativeTime(props.server.lastChangedAt)}`}
              />
            ) : null}
          </View>

          <View class="gap-1.5">
            <SectionLabel label="Active Upgrades & Policies" />
            <View class="flex-row flex-wrap gap-1.5">
              {upgradesFor(props.server).map((item) => (
                <Chip label={item} tone="accent" />
              ))}
            </View>
          </View>

          <View class="gap-1.5">
            <SectionLabel
              label={`CLI Commands (${mineTools().length})`}
              right={
                mineTools().length > 0 ? (
                  <Press
                    label="Inspect & Run →"
                    compact
                    variant="ghost"
                    onPress={() => openToolsForServer(props.server.name)}
                  />
                ) : undefined
              }
            />
            {mineTools().length === 0 ? (
              <View class="flex-row items-center justify-between gap-2">
                <Text class="min-w-0 flex-1 text-[12px] leading-5 text-muted-foreground">
                  {props.server.mergeInto
                    ? `Tools from this provider are merged into ${props.server.mergeInto}.`
                    : "No tools cached yet. Refresh this server or invoke any tool to populate its live schema."}
                </Text>
                {props.server.mergeInto ? (
                  <Press
                    label={`Open ${props.server.mergeInto} →`}
                    compact
                    variant="ghost"
                    onPress={() => openToolsForServer(props.server.mergeInto ?? "")}
                  />
                ) : null}
              </View>
            ) : (
              <View class="gap-1.5">
                {mineTools()
                  .slice(0, 4)
                  .map((tool) => (
                    <View class="flex-row items-center justify-between gap-2 rounded-lg border border-border bg-card px-2.5 py-1.5">
                      <Text
                        class="min-w-0 flex-1 font-mono text-[11.5px] text-foreground"
                        style={{ numberOfLines: 1 }}
                      >
                        {tool.cliCommand || commandOf(props.server.name, tool.name, tool.backendName)}
                      </Text>
                      <Text
                        class="max-w-[220px] text-[11.5px] text-muted-foreground"
                        style={{ numberOfLines: 1 }}
                      >
                        {tool.description || "no description"}
                      </Text>
                    </View>
                  ))}
                {mineTools().length > 4 ? (
                  <Text class="text-[11.5px] text-muted-foreground">
                    {`+${mineTools().length - 4} more tools in Tools & CLI`}
                  </Text>
                ) : null}
              </View>
            )}
          </View>

          <View class="flex-row items-center justify-between gap-2 border-t border-border pt-3">
            <View class="flex-row flex-wrap items-center gap-2">
              <Press
                label={busyServer() === props.server.name ? "Refreshing…" : "Refresh Tools"}
                compact
                disabled={busyServer() === props.server.name}
                onPress={() => void refreshOne()}
              />
              <Press label="Edit" compact onPress={props.onEdit} />
              <Press
                label="Enhancements"
                compact
                onPress={() => openEnhancementsFor(quickTargetForEnhancements())}
              />
              <Press
                label="Tools & CLI"
                compact
                onPress={() => openToolsForServer(quickTargetForTools())}
              />
            </View>
            <Press label="Remove" compact variant="danger" onPress={() => void removeOne()} />
          </View>
        </View>
      ) : null}
    </View>
  );
}

function ConnectClientsCard() {
  const mcpUrl = () => mcpConfig()?.url || status()?.mcp || `${daemon().replace(/\/$/, "")}/mcp`;
  const stdioCmd = () => mcpConfig()?.stdioCommand || "loom serve --stdio";
  const effectiveSkill = (): AgentSkillResponse =>
    agentSkill() ?? fallbackAgentSkill(servers(), status()?.totalTools ?? tools().length);

  let lastFetchedKey: string | null = null;

  effect(() => {
    const open = connectOpen();
    const tab = clientTab();
    const base = baseUrl();
    const st = status();
    const toolCount = st?.totalTools ?? tools().length;
    const nonce = skillReloadNonce();

    if (!open || tab !== "agent-cli" || !st) {
      lastFetchedKey = null;
      return;
    }

    const key = `${base}|${st.eventSeq ?? -1}|${st.enabled}|${st.servers}|${toolCount}|${nonce}`;
    if (lastFetchedKey === key) return;
    lastFetchedKey = key;

    let cancelled = false;
    void api
      .skill(base)
      .then((res) => {
        if (!cancelled) agentSkill.set(res);
      })
      .catch(() => {
        // Keep last live skill or fall back to synthesized snippet until daemon answers.
      });

    return () => {
      cancelled = true;
    };
  });

  const activeSnippet = () => {
    const tab = clientTab();
    if (tab === "agent-cli") return effectiveSkill().markdown;
    const snippets = mcpConfig()?.snippets;
    const fromApi = snippets?.[tab];
    return fromApi || fallbackSnippet(tab, mcpUrl());
  };

  return (
    <View class="overflow-hidden rounded-xl border border-border bg-card">
      <Button
        accessibilityLabel="Connect MCP Clients"
        onPress={() => connectOpen.set(!connectOpen())}
        class="flex-row items-center justify-between gap-3 px-4 py-3 active:opacity-75"
      >
        <View class="min-w-0 flex-1 gap-0.5">
          <Text class="text-[13px] font-medium text-foreground">Connect MCP Clients</Text>
          <Text class="text-[12px] text-muted-foreground" style={{ numberOfLines: 1 }}>
            Point Claude, Cursor, Codex, or any coding agent at Loom via MCP or dynamic CLI.
          </Text>
        </View>
        <Chip label={connectOpen() ? "Hide" : "Show"} />
      </Button>

      {connectOpen() ? (
        <View class="gap-3 border-t border-border bg-background/40 px-4 py-3.5">
          <View class="flex-row flex-wrap items-center justify-between gap-2">
            <View class="flex-row flex-wrap gap-1.5">
              <FilterPill
                label="Claude"
                active={clientTab() === "claude"}
                onPress={() => clientTab.set("claude")}
              />
              <FilterPill
                label="Cursor"
                active={clientTab() === "cursor"}
                onPress={() => clientTab.set("cursor")}
              />
              <FilterPill
                label="Codex"
                active={clientTab() === "codex"}
                onPress={() => clientTab.set("codex")}
              />
              <FilterPill
                label="Generic"
                active={clientTab() === "generic"}
                onPress={() => clientTab.set("generic")}
              />
              <FilterPill
                label="Agent CLI"
                active={clientTab() === "agent-cli"}
                onPress={() => clientTab.set("agent-cli")}
              />
            </View>
            <View class="flex-row items-center gap-1.5">
              {clientTab() === "agent-cli" ? (
                <Chip
                  label={formatTokenBudget(effectiveSkill().estimatedTokens)}
                  tone="accent"
                  mono
                />
              ) : null}
              <Press
                label={
                  copiedKey() === `mcp:${clientTab()}`
                    ? "Copied"
                    : clientTab() === "agent-cli"
                      ? "Copy Skill"
                      : "Copy Snippet"
                }
                compact
                variant={copiedKey() === `mcp:${clientTab()}` ? "primary" : "secondary"}
                onPress={() =>
                  void copyWithFeedback(
                    `mcp:${clientTab()}`,
                    activeSnippet(),
                    clientTab() === "agent-cli"
                      ? "Agent CLI skill"
                      : `${clientTab()} MCP config`,
                  )
                }
              />
            </View>
          </View>

          {clientTab() === "agent-cli" ? (
            <Text class="text-[12px] leading-5 text-muted-foreground">
              Paste into AGENTS.md or SKILL.md to give any coding agent progressive access to all MCP tools via dynamic CLI without dumping full schemas into context.
            </Text>
          ) : null}

          <View class="rounded-lg border border-border bg-card p-3">
            <Text class="font-mono text-[11.5px] leading-5 text-foreground">
              {activeSnippet()}
            </Text>
          </View>

          {clientTab() !== "agent-cli" ? (
            <CopyStrip
              copyKey="mcp-stdio-cmd"
              label="Stdio"
              text={stdioCmd()}
              toastLabel="stdio proxy command"
              compact
            />
          ) : null}
        </View>
      ) : null}
    </View>
  );
}
