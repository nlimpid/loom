// Loom macOS window root shell: compact Magpie-style sidebar + single quiet
// surface routing between Library, Tools & CLI, Enhancements, and Activity.

import { effect, Text, View } from "nsh";
import { Button } from "nsh/base";
import { Application, Menu } from "nsh/desktop";
import { promptForUpdate } from "nsh/updater";
import { effectiveShimMode, formatShimsTilePreview } from "./api";
import { Press, StatusMark } from "./components/Ui";
import { ActivityPage } from "./pages/ActivityPage";
import { EnhancementsPage } from "./pages/EnhancementsPage";
import { LibraryPage } from "./pages/LibraryPage";
import { ToolsPage } from "./pages/ToolsPage";
import {
  activeTab,
  baseUrl,
  copiedKey,
  copyWithFeedback,
  down,
  refreshToolsInBackground,
  restartingDaemon,
  restartManagedDaemon,
  servers,
  shims,
  startDaemonLoop,
  status,
  stopManagedDaemon,
  tasks,
  toast,
  tools,
  traces,
} from "./store";
import type { NavTab } from "./types";

function App() {
  effect(() => {
    // About in the first menu makes it the app menu, and NSH keeps the
    // standard items around it.
    Menu.setApplicationMenu([
      {
        label: "loom",
        submenu: [
          { role: "about" },
          { type: "separator" },
          {
            label: restartingDaemon() ? "Restarting Daemon…" : "Restart Daemon",
            disabled: restartingDaemon(),
            onSelect: () => void restartManagedDaemon(),
          },
          { label: "Check for Updates…", onSelect: () => promptForUpdate() },
          { type: "separator" },
          { role: "hide" },
          { role: "hideOthers" },
          { role: "showAll" },
          { type: "separator" },
          { role: "quit" },
        ],
      },
    ]);
  });

  effect(() => {
    // Check for Updates asks the same latest.json the install script reads.
    // In a development run the check does nothing.
    promptForUpdate({ quiet: true });
  });

  effect(() => Application.on("quit", () => stopManagedDaemon()));

  let prevTab: NavTab = activeTab();
  let wasOnline = false;
  effect(() => {
    const tab = activeTab();
    const online = status() !== null;
    const enteredTools = tab === "tools" && prevTab !== "tools";
    const cameOnlineOnTools = tab === "tools" && online && !wasOnline;
    prevTab = tab;
    wasOnline = online;
    if (online && (enteredTools || cameOnlineOnTools)) {
      void refreshToolsInBackground();
    }
  });

  effect(() => startDaemonLoop());

  return (
    <View class="flex-1 flex-row bg-background">
      <Sidebar />
      <View class="min-w-0 flex-1 bg-background">
        {toast() ? <ToastBar /> : null}
        {!status() ? (
          <View class="px-6 pt-5">
            <OfflineCard />
          </View>
        ) : null}
        {activeTab() === "library" ? <LibraryPage /> : null}
        {activeTab() === "tools" ? <ToolsPage /> : null}
        {activeTab() === "enhancements" ? <EnhancementsPage /> : null}
        {activeTab() === "activity" ? <ActivityPage /> : null}
      </View>
    </View>
  );
}

function Sidebar() {
  const mcpUrl = () => status()?.mcp || `${baseUrl()}/mcp`;
  const pathExport = () =>
    shims()?.pathExport || `export PATH="${status()?.shimsDir || "~/.config/loom/shims"}:$PATH"`;
  const topProtocol = () => status()?.protocolVersions?.[0] ?? "2025-11-25";
  const activeTaskCount = () =>
    status()?.activeTasks ?? tasks().filter((t) => t.status === "working").length;

  return (
    <View class="w-[200px] shrink-0 justify-between border-r border-border bg-card">
      <View class="gap-4 p-3.5">
        <View class="gap-1 px-1.5 pt-1">
          <View class="flex-row items-center justify-between gap-2">
            <View class="flex-row items-center gap-2">
              <StatusMark state={status() ? "connected" : "off"} />
              <Text class="text-[14.5px] font-semibold tracking-tight text-foreground">loom</Text>
            </View>
            <View class="rounded-md bg-secondary px-1.5 py-0.5">
              <Text class="font-mono text-[10.5px] text-muted-foreground">
                {status() ? topProtocol() : "offline"}
              </Text>
            </View>
          </View>
          <Text class="font-mono text-[11px] text-muted-foreground" style={{ numberOfLines: 1 }}>
            {status()?.listen || baseUrl().replace(/^https?:\/\//, "")}
          </Text>
        </View>

        <View class="gap-1">
          <NavRow
            tab="library"
            label="Library"
            count={`${servers().filter((s) => s.enabled).length}/${servers().length}`}
          />
          <NavRow
            tab="tools"
            label="Tools & CLI"
            count={String(status()?.totalTools ?? tools().length)}
          />
          <NavRow
            tab="enhancements"
            label="Enhancements"
            count={String(servers().length)}
          />
          <NavRow
            tab="activity"
            label="Activity"
            count={
              activeTaskCount() > 0 ? `${activeTaskCount()} active` : String(traces().length)
            }
          />
        </View>
      </View>

      <View class="gap-2 border-t border-border p-3">
        <QuickCopyTile
          copyKey="sidebar-mcp-url"
          label="MCP Endpoint"
          preview={mcpUrl().replace(/^https?:\/\//, "")}
          value={mcpUrl()}
          toastLabel="MCP endpoint URL"
        />
        <QuickCopyTile
          copyKey="sidebar-shims-path"
          label="CLI Shims PATH"
          preview={formatShimsTilePreview(shims(), status())}
          off={(shims() !== null || status() !== null) && effectiveShimMode(shims(), status()) === "off"}
          value={pathExport()}
          toastLabel="CLI PATH snippet"
        />
      </View>
    </View>
  );
}

function NavRow(props: { tab: NavTab; label: string; count: string }) {
  return (
    <Button
      accessibilityLabel={props.label}
      onPress={() => activeTab.set(props.tab)}
      class={`flex-row items-center justify-between gap-2 rounded-lg px-2.5 py-2 ${
        activeTab() === props.tab ? "bg-accent" : "bg-transparent hover:bg-secondary/70"
      }`}
    >
      <Text
        class={`text-[13px] ${
          activeTab() === props.tab
            ? "font-semibold text-accent-foreground"
            : "font-medium text-foreground/85"
        }`}
      >
        {props.label}
      </Text>
      <Text
        class={`font-mono text-[11px] ${
          activeTab() === props.tab ? "text-accent-foreground/85" : "text-muted-foreground"
        }`}
      >
        {props.count}
      </Text>
    </Button>
  );
}

function QuickCopyTile(props: {
  copyKey: string;
  label: string;
  preview: string;
  value: string;
  toastLabel: string;
  off?: boolean;
}) {
  return (
    <Button
      accessibilityLabel={`Copy ${props.label}`}
      onPress={() => void copyWithFeedback(props.copyKey, props.value, props.toastLabel)}
      class="gap-0.5 rounded-lg border border-border bg-background/70 px-2.5 py-2 hover:bg-secondary active:opacity-75"
    >
      <View class="flex-row items-center justify-between gap-1">
        <Text class="text-[10.5px] font-medium uppercase tracking-wide text-muted-foreground">
          {props.label}
        </Text>
        <Text
          class={`text-[10.5px] font-medium ${
            copiedKey() === props.copyKey ? "text-primary" : "text-muted-foreground"
          }`}
        >
          {copiedKey() === props.copyKey ? "Copied" : "Copy"}
        </Text>
      </View>
      <View class="flex-row items-center gap-1.5">
        {props.off ? <StatusMark state="off" /> : null}
        <Text
          class={`min-w-0 flex-1 font-mono text-[11px] ${
            props.off ? "text-muted-foreground" : "text-foreground"
          }`}
          style={{ numberOfLines: 1 }}
        >
          {props.preview}
        </Text>
      </View>
    </Button>
  );
}

function ToastBar() {
  return (
    <View class="px-6 pt-3">
      <View
        class={`flex-row items-center justify-between gap-2 rounded-lg border px-3 py-2 ${
          toast()?.tone === "error"
            ? "border-destructive/40 bg-card"
            : "border-border bg-card"
        }`}
      >
        <Text
          class={`min-w-0 flex-1 text-[12px] ${
            toast()?.tone === "error" ? "text-destructive" : "text-foreground"
          }`}
          style={{ numberOfLines: 2 }}
        >
          {toast()?.text ?? ""}
        </Text>
        <Press label="Dismiss" compact variant="ghost" onPress={() => toast.set(null)} />
      </View>
    </View>
  );
}

function OfflineCard() {
  return (
    <View class="flex-row items-center justify-between gap-4 rounded-xl border border-border bg-card px-4 py-3.5">
      <View class="min-w-0 flex-1 gap-1">
        <View class="flex-row items-center gap-2">
          <StatusMark state="off" />
          <Text class="text-[13.5px] font-medium text-foreground">
            {restartingDaemon()
              ? "Restarting the Loom daemon"
              : down()
                ? "Loom daemon is offline"
                : "Starting the Loom daemon"}
          </Text>
        </View>
        <Text class="text-[12.5px] leading-5 text-muted-foreground">
          {down()
            ? `Loom manages its own daemon automatically (${down()}).`
            : "Loom manages its own daemon automatically. This message clears as soon as it answers."}
        </Text>
      </View>
      <Press
        label={restartingDaemon() ? "Restarting…" : "Restart Daemon"}
        disabled={restartingDaemon()}
        onPress={() => void restartManagedDaemon()}
      />
    </View>
  );
}

export { App };
