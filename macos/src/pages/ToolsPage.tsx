// Tools & CLI page: live searchable catalog of every proxied MCP tool, thin PATH
// shims status, per-tool enable switches, and an interactive Live Schema Runner.

import { Scroll, signal, Text, View } from "nsh";
import { Button, Input } from "nsh/base";
import {
  activeMergeTarget,
  api,
  buildArgvFromForm,
  buildCliFlagPreview,
  commandOf,
  effectiveShimMode,
  extractResultText,
  formatDryRunArguments,
  kebab,
  scalarSchemaType,
  serverShimOf,
  shellQuote,
  shimOf,
  shimsBarLabel,
  shimSyncToast,
  toolBackendName,
  toolServerName,
} from "../api";
import {
  Chip,
  COMPACT_FIELD_CLASS,
  CopyStrip,
  EmptyState,
  FIELD_CLASS,
  FilterPill,
  Press,
  SectionLabel,
  StatusMark,
  ToggleSwitch,
} from "../components/Ui";
import {
  baseUrl,
  copiedKey,
  copyWithFeedback,
  refreshAll,
  reportError,
  selectedToolName,
  servers,
  shims,
  showToast,
  status,
  tools,
  toolsServerFilter,
} from "../store";
import type { CallRequest, CallResponse, JsonSchemaProperty, ShimMode, ToolSummary } from "../types";

const search = signal("");
const syncingShims = signal(false);

// Runner state for the currently inspected tool.
const runnerMode = signal<"form" | "json">("form");
const formValues = signal<Record<string, string | boolean>>({});
const rawJson = signal("{}");
const runningAction = signal<"run" | "dry-run" | null>(null);
const lastRun = signal<CallResponse | null>(null);
const pendingConfirm = signal(false);
const outputTab = signal<"text" | "structured" | "raw">("text");
let runReqSeq = 0;

function mergedOrigin(tool: ToolSummary, resolvedServer: string): string | null {
  const origin = tool.originSource?.trim();
  const target = tool.server || resolvedServer;
  if (!origin || !target || origin === target) return null;
  return origin;
}

function selectTool(tool: ToolSummary) {
  if (selectedToolName() !== tool.name) {
    runReqSeq++;
    selectedToolName.set(tool.name);
    formValues.set({});
    rawJson.set("{}");
    runningAction.set(null);
    lastRun.set(null);
    pendingConfirm.set(false);
    outputTab.set("text");
  }
}

export function ToolsPage() {
  const knownServerNames = () => servers().map((s) => s.name);

  const filterServers = () => {
    const all = servers();
    return all.filter((srv) => activeMergeTarget(srv, all) === null);
  };

  const effectiveFilter = () => {
    const filter = toolsServerFilter();
    if (filter === "all") return "all";
    const all = servers();
    const matched = all.find((s) => s.name === filter);
    return matched ? (activeMergeTarget(matched, all) ?? filter) : filter;
  };

  const filteredTools = () => {
    const names = knownServerNames();
    const filter = effectiveFilter();
    const q = search().trim().toLowerCase();
    return tools().filter((tool) => {
      const srv = toolServerName(tool, names);
      if (filter !== "all" && srv !== filter) return false;
      if (!q) return true;
      const backend = toolBackendName(tool, names);
      const hay = `${tool.name} ${backend} ${tool.alias ?? ""} ${tool.originSource ?? ""} ${tool.description ?? ""} ${tool.cliCommand ?? ""}`.toLowerCase();
      return hay.includes(q);
    });
  };

  const activeTool = (): ToolSummary | null => {
    const list = filteredTools();
    const sel = selectedToolName();
    if (sel) {
      const found = tools().find((t) => t.name === sel);
      if (found) return found;
    }
    return list[0] ?? null;
  };

  const currentShimMode = (): ShimMode => effectiveShimMode(shims(), status());

  const applyShimsResult = (res: Awaited<ReturnType<typeof api.syncShims>>, requestedMode?: ShimMode) => {
    shims.set(res);
    const curStatus = status();
    if (curStatus) {
      status.set({
        ...curStatus,
        shimMode: res.shimMode ?? requestedMode ?? curStatus.shimMode,
        autoShims: res.autoShims,
      });
    }
    showToast(shimSyncToast(res, requestedMode));
  };

  const handleSyncShims = async () => {
    syncingShims.set(true);
    try {
      const res = await api.syncShims(baseUrl());
      applyShimsResult(res);
    } catch (e) {
      reportError(e);
    } finally {
      syncingShims.set(false);
    }
  };

  const handleSelectShimMode = async (mode: ShimMode) => {
    if (syncingShims() || currentShimMode() === mode) return;
    syncingShims.set(true);
    try {
      const res = await api.syncShims(baseUrl(), mode);
      applyShimsResult(res, mode);
    } catch (e) {
      reportError(e);
    } finally {
      syncingShims.set(false);
    }
  };

  const toggleToolEnabled = async (tool: ToolSummary, enabled: boolean) => {
    const names = knownServerNames();
    const srv = toolServerName(tool, names);
    const backend = toolBackendName(tool, names);
    if (!srv) return;
    const serverObj = servers().find((s) => s.name === srv);
    const existing = serverObj?.enhance?.tools?.[backend] ?? {};
    try {
      await api.setToolPolicy(baseUrl(), srv, backend, { ...existing, enabled });
      await refreshAll();
      showToast(`${srv} ${backend} ${enabled ? "enabled" : "disabled"}`);
    } catch (e) {
      reportError(e);
    }
  };

  const pathSnippet = () => {
    const s = shims();
    if (s?.pathExport) return s.pathExport;
    const dir = status()?.shimsDir || "~/.config/loom/shims";
    return `export PATH="${dir}:$PATH"`;
  };

  return (
    <View class="flex-1 bg-background">
      <View class="gap-3 px-6 pb-3 pt-5">
        <View class="flex-row items-center justify-between gap-3">
          <View class="min-w-0 flex-1 gap-0.5">
            <Text class="text-[16px] font-semibold tracking-tight text-foreground">Tools & CLI</Text>
            <Text class="text-[12px] text-muted-foreground" style={{ numberOfLines: 1 }}>
              Live schemas from enabled servers. Every tool becomes a zero-rebuild CLI command.
            </Text>
          </View>
          <View class="shrink-0 flex-row items-center gap-2">
            <ShimModeControl
              mode={currentShimMode()}
              disabled={syncingShims()}
              onSelect={(mode) => void handleSelectShimMode(mode)}
            />
            <Press
              label={syncingShims() ? "Syncing…" : "Sync Shims"}
              compact
              disabled={syncingShims()}
              onPress={() => void handleSyncShims()}
            />
          </View>
        </View>

        {currentShimMode() === "off" ? (
          <View class="flex-row items-center gap-2 rounded-lg border border-border bg-secondary/50 px-2.5 py-1.5">
            <StatusMark state="off" />
            <Text class="shrink-0 text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
              CLI Shims · Off
            </Text>
            <Text
              class="min-w-0 flex-1 font-mono text-[11.5px] text-muted-foreground"
              style={{ numberOfLines: 1 }}
            >
              Disabled — run tools directly with loom call &lt;server&gt; &lt;tool&gt;
            </Text>
          </View>
        ) : (
          <CopyStrip
            copyKey="shims-path-export"
            label={shimsBarLabel(shims(), status())}
            text={pathSnippet()}
            toastLabel="CLI PATH export"
            compact
          />
        )}

        <View class="flex-row items-center gap-2">
          <View class="w-[240px] shrink-0">
            <Input
              value={search()}
              onChange={({ value }) => search.set(value)}
              placeholder="Filter tools or commands…"
              class={COMPACT_FIELD_CLASS}
            />
          </View>
          <View class="min-w-0 flex-1 flex-row flex-wrap items-center gap-1.5">
            <FilterPill
              label="All"
              count={tools().length}
              active={effectiveFilter() === "all"}
              onPress={() => toolsServerFilter.set("all")}
            />
            {filterServers().map((srv) => (
              <FilterPill
                label={srv.name}
                count={tools().filter((t) => toolServerName(t, knownServerNames()) === srv.name).length}
                active={effectiveFilter() === srv.name}
                onPress={() => toolsServerFilter.set(srv.name)}
              />
            ))}
          </View>
        </View>
      </View>

      {tools().length === 0 ? (
        <View class="px-6 pt-2">
          <EmptyState
            title="No tools listed yet"
            body="Enable a server in Library and refresh it to see its live tools, thin PATH shims, and interactive runner here."
            actionLabel="Refresh"
            onAction={() => void refreshAll()}
          />
        </View>
      ) : (
        <View class="min-h-0 flex-1 flex-row gap-3 px-6 pb-5">
          <View class="w-[310px] shrink-0 overflow-hidden rounded-xl border border-border bg-card">
            <Scroll class="flex-1">
              <View class="gap-1 p-2">
                {filteredTools().length === 0 ? (
                  <View class="px-3 py-6">
                    <Text class="text-center text-[12px] text-muted-foreground">
                      No tools match this filter.
                    </Text>
                  </View>
                ) : (
                  filteredTools().map((tool) => {
                    const srv = toolServerName(tool, knownServerNames());
                    const backend = toolBackendName(tool, knownServerNames());
                    const origin = mergedOrigin(tool, srv);
                    const enabled = tool.enabled !== false;
                    const isSelected = activeTool()?.name === tool.name;
                    return (
                      <View
                        class={`flex-row items-center gap-2 rounded-lg px-2.5 py-2 ${
                          isSelected ? "bg-accent" : "hover:bg-secondary/60"
                        }`}
                      >
                        <Button
                          accessibilityLabel={tool.name}
                          onPress={() => selectTool(tool)}
                          class="min-w-0 flex-1 flex-row items-center gap-2.5 active:opacity-75"
                        >
                          <StatusMark state={enabled ? "connected" : "off"} />
                          <View class="min-w-0 flex-1 gap-0.5">
                            <View class="flex-row items-center gap-1.5">
                              <Text
                                class={`min-w-0 shrink text-[12.5px] font-medium ${
                                  isSelected
                                    ? "text-accent-foreground"
                                    : enabled
                                      ? "text-foreground"
                                      : "text-muted-foreground"
                                }`}
                                style={{ numberOfLines: 1 }}
                              >
                                {tool.alias || backend}
                              </Text>
                              {origin ? <Chip label={`via ${origin}`} tone="accent" mono /> : null}
                              {tool.annotations?.destructiveHint || tool.requireConfirm ? (
                                <Chip label="guard" tone="danger" />
                              ) : tool.annotations?.readOnlyHint ? (
                                <Chip label="read" tone="outline" />
                              ) : null}
                            </View>
                            <Text
                              class="font-mono text-[11px] text-muted-foreground"
                              style={{ numberOfLines: 1 }}
                            >
                              {currentShimMode() === "all"
                                ? `${srv} · ${shimOf(srv, tool)}`
                                : currentShimMode() === "server"
                                  ? serverShimOf(srv, tool)
                                  : tool.cliCommand || commandOf(srv, tool.name, tool.alias || backend)}
                            </Text>
                          </View>
                        </Button>
                        <ToggleSwitch
                          checked={enabled}
                          onChange={(checked) => void toggleToolEnabled(tool, checked)}
                          label={`${tool.name} ${enabled ? "on" : "off"}`}
                        />
                      </View>
                    );
                  })
                )}
              </View>
            </Scroll>
          </View>

          <View class="min-w-0 flex-1 overflow-hidden rounded-xl border border-border bg-card">
            {activeTool() ? (
              <ToolInspector tool={activeTool() as ToolSummary} />
            ) : (
              <View class="flex-1 items-center justify-center p-6">
                <Text class="text-[12.5px] text-muted-foreground">
                  Select a tool to inspect its live schema and run it.
                </Text>
              </View>
            )}
          </View>
        </View>
      )}
    </View>
  );
}

function ShimModeSegment(props: {
  label: string;
  active: boolean;
  disabled: boolean;
  onPress: () => void;
}) {
  return (
    <Button
      accessibilityLabel={`CLI shims mode: ${props.label}`}
      onPress={() => {
        if (!props.disabled && !props.active) props.onPress();
      }}
      class={`shrink-0 rounded-md px-2 py-1 ${
        props.active ? "bg-accent" : "bg-transparent hover:bg-secondary/70"
      }${props.disabled ? " opacity-50" : ""}`}
    >
      <Text
        class={`text-[11.5px] font-medium ${
          props.active ? "text-accent-foreground" : "text-muted-foreground"
        }`}
      >
        {props.label}
      </Text>
    </Button>
  );
}

function ShimModeControl(props: {
  mode: ShimMode;
  disabled: boolean;
  onSelect: (mode: ShimMode) => void;
}) {
  return (
    <View class="shrink-0 flex-row items-center gap-0.5 rounded-lg border border-border bg-card p-0.5">
      <ShimModeSegment
        label="Server only"
        active={props.mode === "server"}
        disabled={props.disabled}
        onPress={() => props.onSelect("server")}
      />
      <ShimModeSegment
        label="All tools"
        active={props.mode === "all"}
        disabled={props.disabled}
        onPress={() => props.onSelect("all")}
      />
      <ShimModeSegment
        label="Off"
        active={props.mode === "off"}
        disabled={props.disabled}
        onPress={() => props.onSelect("off")}
      />
    </View>
  );
}

function ToolInspector(props: { tool: ToolSummary }) {
  const serverName = () => toolServerName(props.tool, servers().map((s) => s.name));
  const backendName = () => toolBackendName(props.tool, servers().map((s) => s.name));
  const originSource = () => mergedOrigin(props.tool, serverName());
  const properties = (): Record<string, JsonSchemaProperty> => props.tool.inputSchema?.properties ?? {};
  const requiredSet = () => new Set(props.tool.inputSchema?.required ?? []);
  const addedSet = () => new Set(props.tool.schemaDiff?.added ?? []);

  const shimMode = () => effectiveShimMode(shims(), status());

  const baseCli = () =>
    props.tool.cliCommand || commandOf(serverName(), props.tool.name, props.tool.alias || backendName());
  const baseServerShim = () => serverShimOf(serverName(), props.tool);
  const baseShim = () => shimOf(serverName(), props.tool);

  const liveCliCommand = () =>
    runnerMode() === "form"
      ? buildCliFlagPreview(baseCli(), properties(), formValues())
      : `${baseCli()} --json ${shellQuote(rawJson().trim() || "{}")}`;

  const liveServerShimCommand = () =>
    runnerMode() === "form"
      ? buildCliFlagPreview(baseServerShim(), properties(), formValues())
      : `${baseServerShim()} --json ${shellQuote(rawJson().trim() || "{}")}`;

  const liveShimCommand = () =>
    runnerMode() === "form"
      ? buildCliFlagPreview(baseShim(), properties(), formValues())
      : `${baseShim()} --json ${shellQuote(rawJson().trim() || "{}")}`;

  const setField = (key: string, val: string | boolean) => {
    formValues.set({ ...formValues(), [key]: val });
  };

  const isRunning = () => runningAction() !== null;

  const execute = async (confirmed: boolean, dryRun = false) => {
    const srv = serverName();
    const backend = backendName();
    if (!srv) return;
    const reqSeq = ++runReqSeq;
    runningAction.set(dryRun ? "dry-run" : "run");
    pendingConfirm.set(false);
    try {
      let req: CallRequest;
      if (runnerMode() === "json") {
        let parsed: unknown;
        try {
          parsed = JSON.parse(rawJson().trim() || "{}");
        } catch {
          lastRun.set({ ok: false, status: 400, error: "Raw JSON input is not valid JSON." });
          return;
        }
        if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
          lastRun.set({ ok: false, status: 400, error: "JSON arguments must be an object." });
          return;
        }
        req = {
          server: srv,
          tool: backend,
          json: parsed as Record<string, unknown>,
          confirmed: confirmed || undefined,
          dryRun: dryRun || undefined,
          source: "ui",
        };
      } else {
        req = {
          server: srv,
          tool: backend,
          argv: buildArgvFromForm(properties(), formValues()),
          confirmed: confirmed || undefined,
          dryRun: dryRun || undefined,
          source: "ui",
        };
      }

      const res = await api.callTool(baseUrl(), req);
      if (reqSeq !== runReqSeq) return;
      lastRun.set(res);
      if (!dryRun && res.confirmRequired) {
        pendingConfirm.set(true);
      } else if (res.ok && res.result?.structuredContent !== undefined) {
        outputTab.set("structured");
      } else {
        outputTab.set("text");
      }
    } catch (e) {
      if (reqSeq === runReqSeq) reportError(e);
    } finally {
      if (reqSeq === runReqSeq) runningAction.set(null);
    }
  };

  const resetInputs = () => {
    runReqSeq++;
    formValues.set({});
    rawJson.set("{}");
    runningAction.set(null);
    lastRun.set(null);
    pendingConfirm.set(false);
  };

  const dryRunPayloadText = (): string => {
    const dry = lastRun()?.dryRun;
    if (!dry) return "";
    return formatDryRunArguments(dry);
  };

  const resultDisplay = (): string => {
    const res = lastRun();
    if (!res) return "";
    if (!res.result) return res.help ?? "";
    if (outputTab() === "raw") return JSON.stringify(res.result, null, 2);
    if (outputTab() === "structured" && res.result.structuredContent !== undefined) {
      return JSON.stringify(res.result.structuredContent, null, 2);
    }
    return extractResultText(res.result) || JSON.stringify(res.result, null, 2);
  };

  return (
    <Scroll class="flex-1">
      <View class="gap-4 p-4">
        <View class="gap-1.5 border-b border-border pb-3.5">
          <View class="flex-row flex-wrap items-center gap-1.5">
            <Text class="text-[14.5px] font-semibold text-foreground">
              {props.tool.title || props.tool.alias || backendName()}
            </Text>
            <Chip label={serverName()} mono />
            {originSource() ? <Chip label={`via ${originSource()}`} tone="accent" mono /> : null}
            {props.tool.alias ? <Chip label={`backend: ${backendName()}`} mono /> : null}
            {props.tool.annotations?.readOnlyHint ? <Chip label="read-only" tone="accent" /> : null}
            {props.tool.annotations?.idempotentHint ? <Chip label="idempotent" tone="accent" /> : null}
            {props.tool.annotations?.destructiveHint ? <Chip label="destructive" tone="danger" /> : null}
            {props.tool.annotations?.openWorldHint ? <Chip label="open-world" tone="outline" /> : null}
            {props.tool.requireConfirm ? <Chip label="confirm required" tone="danger" /> : null}
          </View>
          {props.tool.description ? (
            <Text class="text-[12.5px] leading-5 text-muted-foreground">
              {props.tool.description}
            </Text>
          ) : null}
        </View>

        <View class="gap-1.5">
          <SectionLabel
            label="Live CLI Invocation"
            right={
              shimMode() === "off" ? (
                <Chip label="shims off" tone="outline" />
              ) : undefined
            }
          />
          <CopyStrip
            copyKey={`cli:${props.tool.name}`}
            label="CLI"
            text={liveCliCommand()}
            toastLabel="loom call command"
            compact
          />
          {shimMode() === "server" ? (
            <CopyStrip
              copyKey={`server-shim:${props.tool.name}`}
              label="Server shim"
              text={liveServerShimCommand()}
              toastLabel="server shim command"
              compact
            />
          ) : shimMode() === "all" ? (
            <CopyStrip
              copyKey={`shim:${props.tool.name}`}
              label="Shim"
              text={liveShimCommand()}
              toastLabel="shim command"
              compact
            />
          ) : null}
        </View>

        <View class="gap-2.5">
          <SectionLabel
            label="Arguments (Live inputSchema)"
            right={
              <View class="flex-row gap-1">
                <FilterPill
                  label="Form"
                  active={runnerMode() === "form"}
                  onPress={() => runnerMode.set("form")}
                />
                <FilterPill
                  label="JSON"
                  active={runnerMode() === "json"}
                  onPress={() => runnerMode.set("json")}
                />
              </View>
            }
          />

          {runnerMode() === "json" ? (
            <Input
              value={rawJson()}
              onChange={({ value }) => rawJson.set(value)}
              placeholder='{"query": "example"}'
              class={`${FIELD_CLASS} font-mono`}
            />
          ) : Object.keys(properties()).length === 0 ? (
            <Text class="text-[12px] text-muted-foreground">
              This tool takes no input flags.
            </Text>
          ) : (
            <View class="gap-2.5">
              {Object.entries(properties()).map(([propName, spec]) => {
                const kind = scalarSchemaType(spec);
                const isReq = requiredSet().has(propName);
                const isNew = addedSet().has(propName);
                const enums = Array.isArray(spec.enum) && spec.enum.length > 0 && spec.enum.length <= 6 ? spec.enum : null;
                return (
                  <View class="gap-1 rounded-lg border border-border bg-background/50 p-2.5">
                    <View class="flex-row items-center justify-between gap-2">
                      <View class="flex-row items-center gap-1.5">
                        <Text class="font-mono text-[12px] font-medium text-foreground">
                          {`--${kebab(propName)}`}
                        </Text>
                        <Chip label={kind} mono />
                        {isReq ? <Chip label="required" tone="outline" /> : null}
                        {isNew ? <Chip label="new" tone="accent" /> : null}
                      </View>
                      {kind === "boolean" ? (
                        <ToggleSwitch
                          checked={formValues()[propName] === true}
                          onChange={(checked) => setField(propName, checked)}
                          label={propName}
                        />
                      ) : null}
                    </View>
                    {spec.description ? (
                      <Text class="text-[11.5px] text-muted-foreground">{spec.description}</Text>
                    ) : null}
                    {kind !== "boolean" && enums ? (
                      <View class="flex-row flex-wrap gap-1 pt-0.5">
                        {enums.map((choice) => {
                          const text = typeof choice === "string" ? choice : JSON.stringify(choice);
                          return (
                            <FilterPill
                              label={text}
                              active={String(formValues()[propName] ?? "") === text}
                              onPress={() =>
                                setField(
                                  propName,
                                  String(formValues()[propName] ?? "") === text ? "" : text,
                                )
                              }
                            />
                          );
                        })}
                      </View>
                    ) : kind !== "boolean" ? (
                      <Input
                        value={String(formValues()[propName] ?? "")}
                        onChange={({ value }) => setField(propName, value)}
                        placeholder={
                          kind === "array"
                            ? "comma-separated values or JSON array"
                            : spec.default !== undefined
                              ? `default: ${String(spec.default)}`
                              : kind
                        }
                        class={COMPACT_FIELD_CLASS}
                      />
                    ) : null}
                  </View>
                );
              })}
            </View>
          )}
        </View>

        <View class="flex-row items-center gap-2">
          <Press
            label={runningAction() === "run" ? "Running…" : "Run Tool"}
            variant="primary"
            disabled={isRunning() || props.tool.enabled === false}
            onPress={() => void execute(false, false)}
          />
          <Press
            label={runningAction() === "dry-run" ? "Validating…" : "Dry Run"}
            variant="secondary"
            disabled={isRunning() || props.tool.enabled === false}
            onPress={() => void execute(false, true)}
          />
          <Press label="Clear" variant="ghost" onPress={resetInputs} />
          {props.tool.enabled === false ? (
            <Text class="text-[11.5px] text-muted-foreground">
              Enable this tool in the list to run it.
            </Text>
          ) : null}
        </View>

        {pendingConfirm() ? (
          <View class="gap-2.5 rounded-xl border border-destructive/40 bg-secondary p-3.5">
            <View class="gap-0.5">
              <Text class="text-[13px] font-medium text-destructive">Confirmation required</Text>
              <Text class="text-[12px] leading-5 text-foreground">
                {lastRun()?.error ||
                  "This tool is guarded as destructive or requires explicit confirmation before execution."}
              </Text>
            </View>
            <View class="flex-row items-center gap-2">
              <Press
                label="Confirm & Execute"
                variant="primary"
                disabled={isRunning()}
                onPress={() => void execute(true, false)}
              />
              <Press label="Cancel" onPress={() => pendingConfirm.set(false)} />
            </View>
          </View>
        ) : null}

        {lastRun() && !pendingConfirm() ? (
          <View class="gap-2.5 rounded-xl border border-border bg-background/60 p-3">
            <View class="flex-row flex-wrap items-center justify-between gap-2">
              <View class="flex-row flex-wrap items-center gap-1.5">
                <StatusMark
                  state={
                    !lastRun()?.ok || lastRun()?.result?.isError
                      ? "error"
                      : lastRun()?.dryRun
                        ? "idle"
                        : "connected"
                  }
                />
                <Text class="text-[12.5px] font-medium text-foreground">
                  {!lastRun()?.ok
                    ? "Refused"
                    : lastRun()?.dryRun
                      ? "Dry Run Validated"
                      : lastRun()?.result?.isError
                        ? "Tool reported error"
                        : "Succeeded"}
                </Text>
                {lastRun()?.dryRun ? <Chip label="not executed" tone="accent" /> : null}
                {lastRun()?.dryRun ? (
                  <Chip
                    label={
                      lastRun()?.dryRun?.requiresConfirm
                        ? "confirm required"
                        : "no confirm required"
                    }
                    tone={lastRun()?.dryRun?.requiresConfirm ? "danger" : "outline"}
                  />
                ) : null}
                {!lastRun()?.ok && lastRun()?.removed ? (
                  <Chip label="removed from schema" tone="danger" />
                ) : null}
                {lastRun()?.durationMs !== undefined ? (
                  <Chip label={`${lastRun()?.durationMs}ms`} mono />
                ) : null}
                {lastRun()?.cached ? <Chip label="cached" tone="accent" /> : null}
              </View>
              {lastRun()?.ok && lastRun()?.dryRun ? (
                <Press
                  label={copiedKey() === "dry-run-payload" ? "Copied" : "Copy JSON"}
                  compact
                  onPress={() =>
                    void copyWithFeedback(
                      "dry-run-payload",
                      dryRunPayloadText(),
                      "validated arguments",
                    )
                  }
                />
              ) : lastRun()?.ok ? (
                <View class="flex-row items-center gap-1">
                  <FilterPill
                    label="Text"
                    active={outputTab() === "text"}
                    onPress={() => outputTab.set("text")}
                  />
                  {lastRun()?.result?.structuredContent !== undefined ? (
                    <FilterPill
                      label="Structured"
                      active={outputTab() === "structured"}
                      onPress={() => outputTab.set("structured")}
                    />
                  ) : null}
                  <FilterPill
                    label="Raw"
                    active={outputTab() === "raw"}
                    onPress={() => outputTab.set("raw")}
                  />
                  <Press
                    label={copiedKey() === "tool-output" ? "Copied" : "Copy"}
                    compact
                    onPress={() =>
                      void copyWithFeedback("tool-output", resultDisplay(), "tool output")
                    }
                  />
                </View>
              ) : null}
            </View>

            {!lastRun()?.ok ? (
              <View class="gap-1">
                <Text class="text-[12px] text-destructive">{lastRun()?.error ?? "Call failed"}</Text>
                {lastRun()?.suggest ? (
                  <Text class="text-[11.5px] text-muted-foreground">
                    {`Did you mean --${lastRun()?.suggest}?`}
                  </Text>
                ) : null}
              </View>
            ) : lastRun()?.dryRun ? (
              <View class="gap-2">
                <View class="flex-row flex-wrap items-center gap-1.5">
                  <Text class="text-[11.5px] text-muted-foreground">Target</Text>
                  <Chip
                    label={`${lastRun()?.dryRun?.server || serverName()} / ${lastRun()?.dryRun?.tool || backendName()}`}
                    mono
                  />
                  {lastRun()?.dryRun?.backendTool &&
                  lastRun()?.dryRun?.backendTool !== lastRun()?.dryRun?.tool ? (
                    <Chip label={`backend: ${lastRun()?.dryRun?.backendTool}`} mono />
                  ) : null}
                  {lastRun()?.dryRun?.annotations?.readOnlyHint ? (
                    <Chip label="read-only" tone="accent" />
                  ) : null}
                  {lastRun()?.dryRun?.annotations?.idempotentHint ? (
                    <Chip label="idempotent" tone="accent" />
                  ) : null}
                  {lastRun()?.dryRun?.annotations?.destructiveHint ? (
                    <Chip label="destructive" tone="danger" />
                  ) : null}
                  {lastRun()?.dryRun?.annotations?.openWorldHint ? (
                    <Chip label="open-world" tone="outline" />
                  ) : null}
                </View>

                <View class="gap-1">
                  <SectionLabel label="Normalized Arguments" />
                  <View class="rounded-lg border border-border bg-card p-2.5">
                    <Text class="font-mono text-[11.5px] leading-5 text-foreground">
                      {dryRunPayloadText()}
                    </Text>
                  </View>
                </View>

                {lastRun()?.dryRun?.cliCommand ? (
                  <CopyStrip
                    copyKey="dry-run-cli"
                    label="CLI"
                    text={lastRun()?.dryRun?.cliCommand ?? ""}
                    toastLabel="validated CLI command"
                    compact
                  />
                ) : null}
              </View>
            ) : (
              <View class="rounded-lg border border-border bg-card p-2.5">
                <Text class="font-mono text-[11.5px] leading-5 text-foreground">
                  {resultDisplay() || "(empty result)"}
                </Text>
              </View>
            )}
          </View>
        ) : null}
      </View>
    </Scroll>
  );
}
