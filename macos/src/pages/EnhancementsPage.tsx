// Enhancements page: built-in MCP protocol upgrades, configurable server
// middleware policies (`PATCH /api/servers/:name`), and per-tool metadata &
// safety overlays (`POST /api/servers/:name/tools/:tool/policy`).

import { effect, Scroll, signal, Text, View } from "nsh";
import { Button, Input } from "nsh/base";
import {
  api,
  formatGlobList,
  isLocalTransport,
  parseGlobList,
  toolBackendName,
  toolServerName,
} from "../api";
import {
  Chip,
  COMPACT_FIELD_CLASS,
  EmptyState,
  FilterPill,
  Labeled,
  Press,
  SectionLabel,
  StatusMark,
  ToggleSwitch,
} from "../components/Ui";
import {
  activeTab,
  baseUrl,
  enhancementServer,
  refreshAll,
  refreshTools,
  reportError,
  servers,
  showToast,
  tools,
} from "../store";
import type {
  CatalogMode,
  PatchServer,
  ServerSummary,
  ToolPolicy,
  ToolSummary,
} from "../types";

const draftServerName = signal<string | null>(null);
const catalogMode = signal<CatalogMode>("full");
const includeToolsInput = signal("");
const excludeToolsInput = signal("");
const normalizeOutput = signal(false);
const guardDestructive = signal(false);
const pollSecs = signal("");
const cacheTtlSecs = signal("");
const maxRetries = signal("");
const callSecs = signal("");
const maxConcurrency = signal("");
const rateLimitRpm = signal("");
const saving = signal(false);
const aliasDrafts = signal<Record<string, string>>({});

function loadDraftFromServer(srv: ServerSummary) {
  const e = srv.enhance ?? {};
  draftServerName.set(srv.name);
  catalogMode.set(e.catalogMode === "progressive" ? "progressive" : "full");
  includeToolsInput.set(formatGlobList(e.includeTools));
  excludeToolsInput.set(formatGlobList(e.excludeTools));
  normalizeOutput.set(Boolean(e.normalizeStructuredOutput));
  guardDestructive.set(Boolean(e.guardDestructive));
  pollSecs.set(srv.pollSecs ? String(srv.pollSecs) : "");
  cacheTtlSecs.set(e.cacheTtlSecs ? String(e.cacheTtlSecs) : "");
  maxRetries.set(e.maxRetries ? String(e.maxRetries) : "");
  callSecs.set(srv.callSecs ? String(srv.callSecs) : "");
  maxConcurrency.set(e.maxConcurrency ? String(e.maxConcurrency) : "");
  rateLimitRpm.set(e.rateLimitRpm ? String(e.rateLimitRpm) : "");
}

function parseOptionalInt(raw: string, label: string, min = 0): number | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  const n = Number(trimmed);
  if (!Number.isInteger(n) || n < min) {
    throw new Error(`${label} must be a whole number${min > 0 ? ` >= ${min}` : ""}`);
  }
  return n;
}

function automaticUpgrades(srv: ServerSummary): { title: string; detail: string }[] {
  const transportUpgrade =
    srv.transport === "stdio"
      ? {
          title: "Stdio -> Streamable HTTP",
          detail: "Bridges child process to unified /mcp (2024-11-05 .. 2026-07-28)",
        }
      : srv.transport === "cli"
        ? {
            title: "CLI Provider v1 -> Streamable HTTP",
            detail: "Bridges stateless loom-provider/v1 executable to unified /mcp & CLI",
          }
        : srv.transport === "sse"
          ? {
              title: "Legacy SSE -> Streamable HTTP",
              detail: "Upgrades 2024-11-05 SSE backend to modern Streamable HTTP",
            }
          : {
              title: "Dual-Era Streamable HTTP",
              detail: "Negotiates 2026-07-28 server/discover & 2025-11-25 sessions",
            };

  return [
    transportUpgrade,
    {
      title: "Resumable SSE & Schema Diff",
      detail: "Forwards list_changed with Last-Event-ID replay & _meta diffs",
    },
    {
      title: "Proxy-Synthesized Async Tasks",
      detail: "Wraps slow tool calls into tasks/get, tasks/result & tasks/cancel",
    },
    !isLocalTransport(srv.transport)
      ? {
          title: "OAuth 2.1 + Auto Refresh",
          detail: "RFC 9728 discovery, PKCE login, and background token rotation",
        }
      : {
          title: "Dynamic CLI & Thin Shims",
          detail: "Auto-synced PATH commands bound against live schema on each call",
        },
  ];
}

export function EnhancementsPage() {
  const selectedServer = (): ServerSummary | null => {
    const list = servers();
    if (list.length === 0) return null;
    const wanted = enhancementServer();
    return list.find((s) => s.name === wanted) ?? list[0];
  };

  effect(() => {
    const srv = selectedServer();
    if (srv && draftServerName() !== srv.name) {
      loadDraftFromServer(srv);
    }
  });

  const serverTools = (): ToolSummary[] => {
    const srv = selectedServer();
    if (!srv) return [];
    const names = servers().map((s) => s.name);
    return tools().filter((t) => toolServerName(t, names) === srv.name);
  };

  const mergeTargetServer = (): ServerSummary | null => {
    const srv = selectedServer();
    const targetName = srv?.mergeInto?.trim();
    if (!srv || !targetName || targetName === srv.name) return null;
    return servers().find((s) => s.name === targetName) ?? null;
  };

  const saveServerEnhancements = async () => {
    const srv = selectedServer();
    if (!srv) return;
    saving.set(true);
    try {
      const parsedPoll = parseOptionalInt(pollSecs(), "Schema poll interval", 1);
      const parsedCache = parseOptionalInt(cacheTtlSecs(), "Read-only cache TTL", 0);
      const parsedRetries = parseOptionalInt(maxRetries(), "Safe retries", 0) ?? 0;
      const parsedTimeout = parseOptionalInt(callSecs(), "Call timeout", 1);
      const parsedConc = parseOptionalInt(maxConcurrency(), "Max concurrency", 1);
      const parsedRpm = parseOptionalInt(rateLimitRpm(), "Rate limit RPM", 1);

      const parsedInclude = parseGlobList(includeToolsInput());
      const parsedExclude = parseGlobList(excludeToolsInput());

      const patch: PatchServer = {
        pollSecs: parsedPoll,
        callSecs: parsedTimeout,
        enhance: {
          ...(srv.enhance ?? {}),
          catalogMode: catalogMode(),
          includeTools: parsedInclude,
          excludeTools: parsedExclude,
          normalizeStructuredOutput: normalizeOutput(),
          guardDestructive: guardDestructive(),
          cacheTtlSecs: parsedCache && parsedCache > 0 ? parsedCache : null,
          maxRetries: parsedRetries,
          maxConcurrency: parsedConc,
          rateLimitRpm: parsedRpm,
        },
      };
      await api.patchServer(baseUrl(), srv.name, patch);
      await refreshAll();
      const updated = servers().find((s) => s.name === srv.name);
      if (updated) loadDraftFromServer(updated);
      showToast(`Saved enhancements for ${srv.name}`);
    } catch (e) {
      reportError(e);
    } finally {
      saving.set(false);
    }
  };

  const updateToolPolicy = async (tool: ToolSummary, patch: Partial<ToolPolicy>) => {
    const srv = selectedServer();
    if (!srv) return;
    const backend = toolBackendName(tool, [srv.name]);
    const existing: ToolPolicy = srv.enhance?.tools?.[backend] ?? {};
    const next: ToolPolicy = {
      ...existing,
      ...patch,
      annotations:
        patch.annotations !== undefined
          ? { ...(existing.annotations ?? {}), ...(patch.annotations ?? {}) }
          : existing.annotations,
    };
    try {
      await api.setToolPolicy(baseUrl(), srv.name, backend, next);
      await Promise.all([refreshAll(), refreshTools()]);
      showToast(`Updated policy for ${srv.name} ${backend}`);
    } catch (e) {
      reportError(e);
    }
  };

  return (
    <View class="flex-1 bg-background">
      <View class="gap-3 px-6 pb-3 pt-5">
        <View class="gap-0.5">
          <Text class="text-[16px] font-semibold tracking-tight text-foreground">Enhancements</Text>
          <Text class="text-[12px] text-muted-foreground" style={{ numberOfLines: 1 }}>
            Protocol upgrades, safety guards, caching, and metadata overlays — without rewriting inputSchema.
          </Text>
        </View>

        {servers().length > 0 ? (
          <View class="flex-row flex-wrap gap-1.5">
            {servers().map((srv) => (
              <FilterPill
                label={srv.name}
                active={selectedServer()?.name === srv.name}
                onPress={() => {
                  enhancementServer.set(srv.name);
                  loadDraftFromServer(srv);
                }}
              />
            ))}
          </View>
        ) : null}
      </View>

      <Scroll class="flex-1">
        <View class="gap-3.5 px-6 pb-8 pt-1">
          {!selectedServer() ? (
            <EmptyState
              title="No server selected"
              body="Add an MCP server in Library to configure protocol enhancements, safety guards, response caching, and per-tool metadata overlays."
              actionLabel="Open Library"
              onAction={() => activeTab.set("library")}
            />
          ) : (
            <View class="gap-3.5">
              {selectedServer()?.mergeInto?.trim() ? (
                <View class="flex-row items-center justify-between gap-3 rounded-xl border border-border bg-card px-4 py-3">
                  <View class="min-w-0 flex-1 gap-1">
                    <View class="flex-row flex-wrap items-center gap-1.5">
                      <StatusMark state={mergeTargetServer()?.enabled ? "connected" : "off"} />
                      <Text class="text-[13px] font-medium text-foreground">
                        {`Merged into ${selectedServer()?.mergeInto?.trim()}`}
                      </Text>
                      <Chip
                        label={mergeTargetServer()?.enabled ? "active merge" : "target offline"}
                        tone={mergeTargetServer()?.enabled ? "accent" : "outline"}
                      />
                    </View>
                    <Text class="text-[12px] leading-5 text-muted-foreground">
                      {mergeTargetServer()?.enabled
                        ? `Tools, middleware policies, catalog shaping, and per-tool overlays execute under ${selectedServer()?.mergeInto?.trim()} while this merge is active.`
                        : `Configured to merge into ${selectedServer()?.mergeInto?.trim()}, which is currently disabled or unavailable. While inactive, this server runs standalone.`}
                    </Text>
                  </View>
                  {mergeTargetServer() ? (
                    <Press
                      label={`Open ${mergeTargetServer()?.name} →`}
                      compact
                      variant="primary"
                      onPress={() => {
                        const target = mergeTargetServer();
                        if (target) {
                          enhancementServer.set(target.name);
                          loadDraftFromServer(target);
                        }
                      }}
                    />
                  ) : null}
                </View>
              ) : null}

              {/* Built-in Protocol Upgrades */}
              <View class="gap-2.5 rounded-xl border border-border bg-card p-4">
                <SectionLabel
                  label={`Automatic Protocol Upgrades · ${selectedServer()?.name ?? ""}`}
                  right={
                    selectedServer()?.activeEnhancements &&
                    (selectedServer()?.activeEnhancements?.length ?? 0) > 0 ? (
                      <Chip
                        label={`${selectedServer()?.activeEnhancements?.length ?? 0} active`}
                        tone="accent"
                      />
                    ) : undefined
                  }
                />
                <View class="gap-2">
                  {automaticUpgrades(selectedServer() as ServerSummary).map((item) => (
                    <View class="flex-row items-center gap-2.5 rounded-lg bg-secondary/70 px-3 py-2">
                      <StatusMark state="connected" />
                      <View class="min-w-0 flex-1 gap-0.5">
                        <Text class="text-[12.5px] font-medium text-foreground">{item.title}</Text>
                        <Text class="text-[11.5px] text-muted-foreground" style={{ numberOfLines: 1 }}>
                          {item.detail}
                        </Text>
                      </View>
                    </View>
                  ))}
                </View>
              </View>

              {/* Configurable Server Enhancements */}
              <View class="gap-3.5 rounded-xl border border-border bg-card p-4">
                <SectionLabel label="Server Middleware & Safety Policies" />

                <View class="gap-2.5">
                  <TogglePolicyRow
                    title="Structured Output Normalization"
                    subtitle="Parse JSON text replies into structuredContent and mirror structuredContent to text for older clients."
                    checked={normalizeOutput()}
                    onChange={(v) => normalizeOutput.set(v)}
                  />
                  <TogglePolicyRow
                    title="Destructive Tool Guard"
                    subtitle="Block calls to tools marked destructiveHint unless explicitly confirmed (--yes or UI confirm)."
                    checked={guardDestructive()}
                    onChange={(v) => guardDestructive.set(v)}
                  />
                </View>

                <View class="gap-3 rounded-lg border border-border bg-background/50 p-3">
                  <SectionLabel
                    label="Heavyweight MCP Shaping"
                    right={
                      catalogMode() === "progressive" ? (
                        <Chip label="3 meta-tools on /mcp" tone="accent" />
                      ) : undefined
                    }
                  />

                  <View class="gap-1.5">
                    <Text class="text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
                      MCP Catalog Mode
                    </Text>
                    <View class="flex-row flex-wrap gap-1.5">
                      <FilterPill
                        label="Full catalog"
                        active={catalogMode() === "full"}
                        onPress={() => catalogMode.set("full")}
                      />
                      <FilterPill
                        label="Progressive (find + read + run)"
                        active={catalogMode() === "progressive"}
                        onPress={() => catalogMode.set("progressive")}
                      />
                    </View>
                    <Text class="text-[11.5px] leading-4 text-muted-foreground">
                      Exposes find_tools, read_tool (auto-approved readOnlyHint), and run_tool over /mcp to cut 90%+ tokens while keeping read-only calls smooth in Codex.
                    </Text>
                  </View>

                  <View class="flex-row gap-3">
                    <View class="flex-1">
                      <Labeled label="Include tools" hint="Comma-separated globs">
                        <Input
                          value={includeToolsInput()}
                          onChange={({ value }) => includeToolsInput.set(value)}
                          placeholder="list_*, get_*, query_*"
                          class={`${COMPACT_FIELD_CLASS} font-mono`}
                        />
                      </Labeled>
                    </View>
                    <View class="flex-1">
                      <Labeled label="Exclude tools" hint="Comma-separated globs">
                        <Input
                          value={excludeToolsInput()}
                          onChange={({ value }) => excludeToolsInput.set(value)}
                          placeholder="debug_*, *_deprecated"
                          class={`${COMPACT_FIELD_CLASS} font-mono`}
                        />
                      </Labeled>
                    </View>
                  </View>
                </View>

                <View class="gap-3 border-t border-border pt-3">
                  <View class="flex-row gap-3">
                    <View class="flex-1">
                      <Labeled label="Schema Poll (sec)" hint="Min 1s, blank = off">
                        <Input
                          value={pollSecs()}
                          onChange={({ value }) => pollSecs.set(value)}
                          placeholder="Off (call-driven only)"
                          class={COMPACT_FIELD_CLASS}
                        />
                      </Labeled>
                    </View>
                    <View class="flex-1">
                      <Labeled label="Read-Only Cache TTL (sec)" hint="readOnlyHint only">
                        <Input
                          value={cacheTtlSecs()}
                          onChange={({ value }) => cacheTtlSecs.set(value)}
                          placeholder="Off"
                          class={COMPACT_FIELD_CLASS}
                        />
                      </Labeled>
                    </View>
                  </View>

                  <View class="flex-row gap-3">
                    <View class="flex-1">
                      <Labeled label="Safe Retries" hint="read-only / idempotent only">
                        <Input
                          value={maxRetries()}
                          onChange={({ value }) => maxRetries.set(value)}
                          placeholder="0"
                          class={COMPACT_FIELD_CLASS}
                        />
                      </Labeled>
                    </View>
                    <View class="flex-1">
                      <Labeled label="Call Timeout (sec)" hint="Overrides global 50s">
                        <Input
                          value={callSecs()}
                          onChange={({ value }) => callSecs.set(value)}
                          placeholder="Default (50)"
                          class={COMPACT_FIELD_CLASS}
                        />
                      </Labeled>
                    </View>
                  </View>

                  <View class="flex-row gap-3">
                    <View class="flex-1">
                      <Labeled label="Max Concurrency" hint="In-flight calls">
                        <Input
                          value={maxConcurrency()}
                          onChange={({ value }) => maxConcurrency.set(value)}
                          placeholder="Unlimited"
                          class={COMPACT_FIELD_CLASS}
                        />
                      </Labeled>
                    </View>
                    <View class="flex-1">
                      <Labeled label="Rate Limit (req / min)" hint="60s sliding window">
                        <Input
                          value={rateLimitRpm()}
                          onChange={({ value }) => rateLimitRpm.set(value)}
                          placeholder="Unlimited"
                          class={COMPACT_FIELD_CLASS}
                        />
                      </Labeled>
                    </View>
                  </View>
                </View>

                <View class="flex-row items-center justify-end gap-2 border-t border-border pt-3">
                  <Press
                    label="Reset"
                    onPress={() => {
                      const srv = selectedServer();
                      if (srv) loadDraftFromServer(srv);
                    }}
                  />
                  <Press
                    label={saving() ? "Saving…" : "Save Enhancements"}
                    variant="primary"
                    disabled={saving()}
                    onPress={() => void saveServerEnhancements()}
                  />
                </View>
              </View>

              {/* Per-Tool Policy Table */}
              <View class="gap-3 rounded-xl border border-border bg-card p-4">
                <SectionLabel
                  label={`Per-Tool Overlays (${serverTools().length})`}
                  right={<Text class="text-[11px] text-muted-foreground">inputSchema stays untouched</Text>}
                />

                {serverTools().length === 0 ? (
                  <Text class="text-[12px] text-muted-foreground">
                    {mergeTargetServer()?.enabled
                      ? `Tools from this provider are exposed under ${mergeTargetServer()?.name}. Open ${mergeTargetServer()?.name} to configure per-tool overlays.`
                      : "No tools listed for this server yet. Refresh the server in Library to configure per-tool overrides."}
                  </Text>
                ) : (
                  <View class="gap-2">
                    {serverTools().map((tool) => {
                      const srv = selectedServer() as ServerSummary;
                      const backend = toolBackendName(tool, [srv.name]);
                      const policy: ToolPolicy = srv.enhance?.tools?.[backend] ?? {};
                      const isEnabled = tool.enabled !== false && policy.enabled !== false;
                      const isReadOnly =
                        policy.annotations?.readOnlyHint ?? Boolean(tool.annotations?.readOnlyHint);
                      const isIdempotent =
                        policy.annotations?.idempotentHint ?? Boolean(tool.annotations?.idempotentHint);
                      const isDestructive =
                        policy.annotations?.destructiveHint ?? Boolean(tool.annotations?.destructiveHint);
                      const isConfirm = Boolean(policy.requireConfirm ?? tool.requireConfirm);
                      const draftKey = `${srv.name}::${backend}`;
                      const savedAlias = policy.alias ?? tool.alias ?? "";

                      return (
                        <View class="gap-2 rounded-lg border border-border bg-background/50 p-3">
                          <View class="flex-row items-center justify-between gap-2">
                            <View class="min-w-0 flex-1 flex-row items-center gap-2">
                              <StatusMark state={isEnabled ? "connected" : "off"} />
                              <Text
                                class={`min-w-0 shrink font-mono text-[12px] font-medium ${
                                  isEnabled ? "text-foreground" : "text-muted-foreground"
                                }`}
                                style={{ numberOfLines: 1 }}
                              >
                                {backend}
                              </Text>
                              {tool.originSource && tool.originSource !== srv.name ? (
                                <Chip label={`via ${tool.originSource}`} tone="accent" mono />
                              ) : null}
                            </View>
                            <ToggleSwitch
                              checked={isEnabled}
                              onChange={(checked) => void updateToolPolicy(tool, { enabled: checked })}
                              label={`${backend} enabled`}
                            />
                          </View>

                          <View class="flex-row flex-wrap items-center justify-between gap-2">
                            <View class="flex-row flex-wrap items-center gap-1.5">
                              <PolicyChip
                                label="Read-only"
                                active={isReadOnly}
                                onPress={() =>
                                  void updateToolPolicy(tool, {
                                    annotations: { readOnlyHint: !isReadOnly },
                                  })
                                }
                              />
                              <PolicyChip
                                label="Idempotent"
                                active={isIdempotent}
                                onPress={() =>
                                  void updateToolPolicy(tool, {
                                    annotations: { idempotentHint: !isIdempotent },
                                  })
                                }
                              />
                              <PolicyChip
                                label="Destructive"
                                active={isDestructive}
                                danger
                                onPress={() =>
                                  void updateToolPolicy(tool, {
                                    annotations: { destructiveHint: !isDestructive },
                                  })
                                }
                              />
                              <PolicyChip
                                label="Confirm"
                                active={isConfirm}
                                danger
                                onPress={() =>
                                  void updateToolPolicy(tool, { requireConfirm: !isConfirm })
                                }
                              />
                            </View>

                            <View class="flex-row items-center gap-1.5">
                              <View class="w-[132px]">
                                <Input
                                  value={aliasDrafts()[draftKey] ?? savedAlias}
                                  onChange={({ value }) =>
                                    aliasDrafts.set({ ...aliasDrafts(), [draftKey]: value })
                                  }
                                  placeholder="alias (optional)"
                                  class={COMPACT_FIELD_CLASS}
                                />
                              </View>
                              <Press
                                label="Set"
                                compact
                                onPress={() => {
                                  const nextAlias = (aliasDrafts()[draftKey] ?? savedAlias).trim();
                                  void updateToolPolicy(tool, {
                                    alias: nextAlias || null,
                                  });
                                }}
                              />
                            </View>
                          </View>
                        </View>
                      );
                    })}
                  </View>
                )}
              </View>
            </View>
          )}
        </View>
      </Scroll>
    </View>
  );
}

function TogglePolicyRow(props: {
  title: string;
  subtitle: string;
  checked: boolean;
  onChange: (checked: boolean) => void;
}) {
  return (
    <View class="flex-row items-center justify-between gap-3 rounded-lg border border-border bg-background/50 px-3 py-2.5">
      <View class="min-w-0 flex-1 gap-0.5">
        <Text class="text-[13px] font-medium text-foreground">{props.title}</Text>
        <Text class="text-[11.5px] leading-4 text-muted-foreground">{props.subtitle}</Text>
      </View>
      <ToggleSwitch checked={props.checked} onChange={props.onChange} label={props.title} />
    </View>
  );
}

function PolicyChip(props: {
  label: string;
  active: boolean;
  danger?: boolean;
  onPress: () => void;
}) {
  return (
    <Button
      accessibilityLabel={props.label}
      onPress={props.onPress}
      class={`rounded-md px-2 py-1 ${
        props.active
          ? props.danger
            ? "border border-destructive/40 bg-secondary"
            : "bg-accent"
          : "border border-border bg-card hover:bg-secondary"
      }`}
    >
      <Text
        class={`text-[11px] font-medium ${
          props.active
            ? props.danger
              ? "text-destructive"
              : "text-accent-foreground"
            : "text-muted-foreground"
        }`}
      >
        {props.label}
      </Text>
    </Button>
  );
}
