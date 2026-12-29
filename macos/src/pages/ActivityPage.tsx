// Activity page: live eventSeq-driven audit/trace feed and active async MCP tasks.

import { Scroll, signal, Text, View } from "nsh";
import { Button } from "nsh/base";
import { api, formatClock } from "../api";
import {
  Chip,
  EmptyState,
  FilterPill,
  Press,
  SectionLabel,
  StatusMark,
  type MarkState,
} from "../components/Ui";
import {
  baseUrl,
  refreshActivity,
  reportError,
  servers,
  showToast,
  tasks,
  traces,
} from "../store";
import type { TraceEntry } from "../types";

const serverFilter = signal<string>("all");
const statusFilter = signal<"all" | "ok" | "error" | "blocked" | "cached">("all");
const expandedTraceId = signal<number | null>(null);
const clearing = signal(false);

function traceMark(entry: TraceEntry): MarkState {
  if (entry.status === "ok") return "connected";
  if (entry.status === "blocked") return "idle";
  return "error";
}

function sourceLabel(source: string): string {
  if (source === "mcp") return "MCP";
  if (source === "cli") return "CLI";
  if (source === "ui") return "UI";
  return "Daemon";
}

function kindLabel(entry: TraceEntry): string {
  if (entry.tool) return `${entry.server} / ${entry.tool}`;
  return `${entry.server} · ${entry.kind.replaceAll("_", " ")}`;
}

export function ActivityPage() {
  const filteredTraces = (): TraceEntry[] => {
    const srv = serverFilter();
    const st = statusFilter();
    return traces().filter((entry) => {
      if (srv !== "all" && entry.server !== srv) return false;
      if (st === "ok") return entry.status === "ok";
      if (st === "error") return entry.status === "error" || entry.status === "tool_error";
      if (st === "blocked") return entry.status === "blocked";
      if (st === "cached") return Boolean(entry.cached);
      return true;
    });
  };

  const clearAll = async () => {
    clearing.set(true);
    try {
      await api.clearTraces(baseUrl());
      expandedTraceId.set(null);
      await refreshActivity();
      showToast("Cleared activity log");
    } catch (e) {
      reportError(e);
    } finally {
      clearing.set(false);
    }
  };

  return (
    <View class="flex-1 bg-background">
      <View class="gap-3 px-6 pb-3 pt-5">
        <View class="flex-row items-center justify-between gap-3">
          <View class="min-w-0 flex-1 gap-0.5">
            <Text class="text-[16px] font-semibold tracking-tight text-foreground">Activity</Text>
            <Text class="text-[12px] text-muted-foreground" style={{ numberOfLines: 1 }}>
              Live audit feed of proxied MCP calls, CLI invocations, schema changes, and async tasks.
            </Text>
          </View>
          <View class="flex-row items-center gap-2">
            <Press label="Refresh" onPress={() => void refreshActivity()} />
            <Press
              label={clearing() ? "Clearing…" : "Clear"}
              disabled={clearing() || traces().length === 0}
              onPress={() => void clearAll()}
            />
          </View>
        </View>

        <View class="flex-row flex-wrap items-center justify-between gap-2">
          <View class="flex-row flex-wrap gap-1.5">
            <FilterPill
              label="All servers"
              count={traces().length}
              active={serverFilter() === "all"}
              onPress={() => serverFilter.set("all")}
            />
            {servers().map((srv) => (
              <FilterPill
                label={srv.name}
                active={serverFilter() === srv.name}
                onPress={() => serverFilter.set(srv.name)}
              />
            ))}
          </View>

          <View class="flex-row gap-1">
            <FilterPill
              label="All"
              active={statusFilter() === "all"}
              onPress={() => statusFilter.set("all")}
            />
            <FilterPill
              label="OK"
              active={statusFilter() === "ok"}
              onPress={() => statusFilter.set("ok")}
            />
            <FilterPill
              label="Errors"
              active={statusFilter() === "error"}
              onPress={() => statusFilter.set("error")}
            />
            <FilterPill
              label="Blocked"
              active={statusFilter() === "blocked"}
              onPress={() => statusFilter.set("blocked")}
            />
            <FilterPill
              label="Cached"
              active={statusFilter() === "cached"}
              onPress={() => statusFilter.set("cached")}
            />
          </View>
        </View>
      </View>

      <Scroll class="flex-1">
        <View class="gap-3 px-6 pb-8 pt-1">
          {tasks().length > 0 ? (
            <View class="gap-2 rounded-xl border border-border bg-card p-3.5">
              <SectionLabel label={`Async Tasks (${tasks().length})`} />
              <View class="gap-1.5">
                {tasks().map((task) => (
                  <View class="flex-row items-center justify-between gap-2 rounded-lg bg-secondary/70 px-3 py-2">
                    <View class="min-w-0 flex-1 flex-row items-center gap-2">
                      <StatusMark
                        state={
                          task.status === "working"
                            ? "idle"
                            : task.status === "completed"
                              ? "connected"
                              : task.status === "cancelled"
                                ? "off"
                                : "error"
                        }
                      />
                      <Text class="text-[12.5px] font-medium text-foreground" style={{ numberOfLines: 1 }}>
                        {task.server && task.tool ? `${task.server} / ${task.tool}` : task.taskId}
                      </Text>
                      <Chip label={task.taskId} mono />
                    </View>
                    <Chip
                      label={task.status}
                      tone={
                        task.status === "failed"
                          ? "danger"
                          : task.status === "completed" || task.status === "working"
                            ? "accent"
                            : "neutral"
                      }
                    />
                  </View>
                ))}
              </View>
            </View>
          ) : null}

          {filteredTraces().length === 0 ? (
            <EmptyState
              title="No activity recorded yet"
              body="Run a tool from Tools & CLI, invoke `loom call`, or connect an MCP client to /mcp to inspect live calls, cache hits, guard blocks, and schema changes."
            />
          ) : (
            <View class="overflow-hidden rounded-xl border border-border bg-card">
              {filteredTraces().map((entry, idx) => (
                <View class={idx > 0 ? "border-t border-border" : ""}>
                  <Button
                    accessibilityLabel={`trace-${entry.id}`}
                    onPress={() =>
                      expandedTraceId.set(expandedTraceId() === entry.id ? null : entry.id)
                    }
                    class="flex-row items-center gap-2.5 px-3.5 py-2.5 hover:bg-secondary/50 active:opacity-75"
                  >
                    <StatusMark state={traceMark(entry)} />
                    <Text class="w-16 shrink-0 font-mono text-[11px] text-muted-foreground">
                      {formatClock(entry.timestamp)}
                    </Text>
                    <Chip label={sourceLabel(entry.source)} tone={entry.source === "mcp" ? "accent" : "neutral"} />
                    <Text
                      class="min-w-0 flex-1 font-mono text-[12px] text-foreground"
                      style={{ numberOfLines: 1 }}
                    >
                      {kindLabel(entry)}
                    </Text>
                    {entry.cached ? <Chip label="cached" tone="accent" /> : null}
                    {entry.retries && entry.retries > 0 ? (
                      <Chip label={`retry x${entry.retries}`} tone="outline" />
                    ) : null}
                    {entry.status === "blocked" ? (
                      <Chip label="blocked" tone="danger" />
                    ) : entry.status !== "ok" ? (
                      <Chip label={entry.status.replaceAll("_", " ")} tone="danger" />
                    ) : null}
                    <Text class="w-14 shrink-0 text-right font-mono text-[11.5px] text-muted-foreground">
                      {`${entry.durationMs}ms`}
                    </Text>
                  </Button>

                  {expandedTraceId() === entry.id ? (
                    <View class="gap-2 border-t border-border bg-background/50 px-4 py-3">
                      <View class="flex-row flex-wrap gap-3">
                        <Text class="text-[11.5px] text-muted-foreground">{`Kind: ${entry.kind}`}</Text>
                        <Text class="text-[11.5px] text-muted-foreground">{`Status: ${entry.status}`}</Text>
                        <Text class="text-[11.5px] text-muted-foreground">{`Source: ${entry.source}`}</Text>
                      </View>
                      {entry.argsPreview ? (
                        <View class="gap-1">
                          <Text class="text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
                            Arguments (redacted)
                          </Text>
                          <View class="rounded-lg border border-border bg-card px-2.5 py-2">
                            <Text class="font-mono text-[11.5px] text-foreground">
                              {entry.argsPreview}
                            </Text>
                          </View>
                        </View>
                      ) : null}
                      {entry.summary ? (
                        <View class="gap-1">
                          <Text class="text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
                            Summary
                          </Text>
                          <Text
                            class={`text-[12px] leading-5 ${
                              entry.status === "ok" ? "text-foreground" : "text-destructive"
                            }`}
                          >
                            {entry.summary}
                          </Text>
                        </View>
                      ) : null}
                    </View>
                  ) : null}
                </View>
              ))}
            </View>
          )}
        </View>
      </Scroll>
    </View>
  );
}
