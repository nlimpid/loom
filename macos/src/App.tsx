import { effect, Scroll, signal, Text, View, type JSX } from "nsh";
import { Input, Switch } from "nsh/base";
import { api, DEFAULT_DAEMON, how, splitCommand, type ServerRow, type Status, type ToolRow } from "./api";

const daemon = signal(DEFAULT_DAEMON);
const status = signal<Status | null>(null);
const down = signal<string | null>(null);
const servers = signal<ServerRow[]>([]);
const tools = signal<ToolRow[]>([]);
const open = signal<string | null>(null);
const note = signal<string | null>(null);
const sheet = signal(false);

const name = signal("");
const kind = signal<"stdio" | "http">("stdio");
const command = signal("");
const url = signal("");
const about = signal("");

function say(e: unknown) {
  note.set(e instanceof Error ? e.message : String(e));
}

async function refresh() {
  const base = daemon().replace(/\/$/, "");
  try {
    const list = await api.servers(base);
    servers.set(list.servers);
    // Status is the header. A failure here must not throw away a list that
    // already loaded: the daemon is up if it answered either call.
    try {
      status.set(await api.status(base));
      down.set(null);
    } catch (e) {
      status.set(null);
      down.set(e instanceof Error ? e.message : String(e));
    }
    if (open() && !list.servers.some((row) => row.name === open())) open.set(null);
  } catch (e) {
    // A reload can fire this before the first answer lands. Keep the list
    // already shown; only a real failure clears it, and the next tick retries.
    if (servers().length === 0) {
      status.set(null);
      down.set(e instanceof Error ? e.message : String(e));
    }
  }
}

async function loadTools() {
  if (!status()) return;
  try {
    tools.set((await api.tools(daemon().replace(/\/$/, ""))).tools);
  } catch (e) {
    say(e);
  }
}

function App() {
  effect(() => {
    refresh();
    const timer = setInterval(refresh, 2000);
    return () => clearInterval(timer);
  });
  const up = status();
  return (
    <View class="flex-1 bg-background">
      <Header up={up} />
      <Scroll class="flex-1">
      <View class="gap-2 px-4 pb-6 pt-1">
        {note() ? <Banner text={note() ?? ""} /> : null}
        {up ? null : <Offline />}
        {up && servers().length === 0 && !sheet() ? <Empty /> : null}
        {servers().map((server) => (
          <ServerRow server={server} />
        ))}
        {sheet() ? <AddSheet /> : null}
      </View>
      </Scroll>
    </View>
  );
}

function Header(props: { up: Status | null }) {
  const address = props.up ? props.up.mcp : daemon();
  return (
    <View class="flex-row items-center gap-3 px-5 pb-3 pt-4">
      <View class="min-w-0 flex-1 gap-0.5">
        <Text class="text-[15px] font-semibold tracking-tight text-foreground">Library</Text>
        <Text class="text-[12px] text-muted-foreground" style={{ numberOfLines: 1 }}>
          {props.up
            ? `${props.up.enabled} of ${props.up.servers} behind the proxy · ${address}`
            : "the daemon is not running"}
        </Text>
      </View>
      <Press label={sheet() ? "Close" : "Add server"} primary onPress={() => sheet.set(!sheet())} />
    </View>
  );
}

function Banner(props: { text: string }) {
  return (
    <View class="rounded-lg bg-secondary px-3 py-2">
      <Text class="text-[12.5px] text-secondary-foreground">{props.text}</Text>
    </View>
  );
}

function Offline() {
  return (
    <View class="gap-1.5 rounded-xl border border-border bg-card px-4 py-3.5">
      <Text class="text-[13.5px] font-medium text-foreground">Start the daemon, then this list fills in.</Text>
      <Text class="text-[12.5px] leading-5 text-muted-foreground">
        loom serve · the window reads the daemon, it does not start it
      </Text>
    </View>
  );
}

function Empty() {
  return (
    <View class="items-center gap-1 px-6 py-10">
      <Text class="text-[13.5px] font-medium text-foreground">No servers yet</Text>
      <Text class="text-center text-[12.5px] leading-5 text-muted-foreground">
        Add one and every agent pointed at loom sees its tools, named server__tool. A schema change reaches them on its
        own.
      </Text>
    </View>
  );
}

function toggleRow(serverName: string) {
  const next = open() === serverName ? null : serverName;
  open.set(next);
  if (next) loadTools();
}

function ServerRow(props: { server: ServerRow }) {
  const server = props.server;
  const expanded = open() === server.name;
  const mine = tools().filter((tool) => tool.name.startsWith(`${server.name}__`));
  const toggle = async (enabled: boolean) => {
    try {
      await api.enabled(daemon().replace(/\/$/, ""), server.name, enabled);
      await refresh();
    } catch (e) {
      say(e);
    }
  };
  const remove = async () => {
    try {
      await api.remove(daemon().replace(/\/$/, ""), server.name);
      note.set(`removed ${server.name}`);
      await refresh();
    } catch (e) {
      say(e);
    }
  };
  return (
    <View class="overflow-hidden rounded-xl border border-border bg-card">
      <View class="flex-row items-center gap-3 px-3.5 py-3">
        <View
          role="button"
          accessibilityLabel={server.name}
          onPress={() => toggleRow(server.name)}
          class="min-w-0 flex-1 flex-row items-center gap-3 active:opacity-70"
        >
          <Mark on={server.enabled} />
          <View class="min-w-0 flex-1 gap-0.5">
            <Text class="text-[13.5px] font-medium text-foreground" style={{ numberOfLines: 1 }}>
              {server.name}
            </Text>
            <Text class="text-[12px] text-muted-foreground" style={{ numberOfLines: 1 }}>
              {server.about || how(server) || server.transport}
            </Text>
          </View>
        </View>
        <Switch
          checked={server.enabled}
          onChange={({ checked }) => toggle(checked)}
          accessibilityLabel={`${server.name} ${server.enabled ? "on" : "off"}`}
          trackClass="h-5 w-9 rounded-full bg-muted p-0.5 checked:bg-primary"
          thumbClass="size-4 rounded-full bg-card shadow-sm checked:translate-x-4"
        />
      </View>
      {expanded ? (
        <View class="gap-3 border-t border-border px-3.5 py-3">
          <Meta k="Transport" v={server.transport} />
          <Meta k={server.transport === "stdio" ? "Command" : "URL"} v={how(server) || "—"} />
          {server.cwd ? <Meta k="Directory" v={server.cwd} /> : null}
          {server.hasHeaders ? <Meta k="Headers" v="set, kept off this list" /> : null}
          <View class="gap-1.5">
            <Text class="text-[11px] font-medium uppercase tracking-wide text-muted-foreground">Tools</Text>
            {mine.length === 0 ? (
              <Text class="text-[12.5px] leading-5 text-muted-foreground">
                None listed yet. A server that changes a tool's schema says so, and the next list is the new one.
              </Text>
            ) : (
              mine.map((tool) => <ToolLine tool={tool} />)
            )}
          </View>
          <View class="flex-row">
            <Press label="Remove" danger onPress={remove} />
          </View>
        </View>
      ) : null}
    </View>
  );
}

function Mark(props: { on: boolean }) {
  return (
    <View
      class={`size-2 rounded-full ${props.on ? "bg-primary" : "border border-muted-foreground/50 bg-transparent"}`}
    />
  );
}

function Meta(props: { k: string; v: string }) {
  return (
    <View class="flex-row gap-3">
      <Text class="w-20 text-[12px] text-muted-foreground">{props.k}</Text>
      <Text class="min-w-0 flex-1 text-[12.5px] text-foreground" style={{ numberOfLines: 2 }}>
        {props.v}
      </Text>
    </View>
  );
}

function ToolLine(props: { tool: ToolRow }) {
  const args = Object.keys(props.tool.inputSchema?.properties ?? {});
  return (
    <View class="gap-0.5 rounded-lg bg-secondary px-2.5 py-1.5">
      <Text class="font-mono text-[11.5px] text-foreground">{props.tool.name}</Text>
      <Text class="text-[11.5px] text-muted-foreground" style={{ numberOfLines: 1 }}>
        {props.tool.description || (args.length ? args.join(", ") : "no arguments")}
      </Text>
    </View>
  );
}

function AddSheet() {
  const submit = async () => {
    const serverName = name().trim();
    if (!serverName) return say(new Error("a server needs a name"));
    const stdio = kind() === "stdio" ? splitCommand(command()) : null;
    if (kind() === "stdio" && !stdio) return say(new Error("say the command"));
    if (kind() === "http" && !url().trim()) return say(new Error("say the URL"));
    const body =
      kind() === "stdio" && stdio
        ? { name: serverName, enabled: true, transport: "stdio" as const, ...stdio, about: about().trim() || undefined }
        : { name: serverName, enabled: true, transport: "http" as const, url: url().trim(), about: about().trim() || undefined };
    try {
      await api.add(daemon().replace(/\/$/, ""), body);
      name.set("");
      command.set("");
      url.set("");
      about.set("");
      sheet.set(false);
      note.set(`added ${serverName}`);
      await refresh();
    } catch (e) {
      say(e);
    }
  };
  return (
    <View class="gap-3 rounded-xl border border-border bg-card p-4">
      <Text class="text-[13.5px] font-medium text-foreground">Add a server</Text>
      <View class="flex-row gap-1.5">
        <Choice label="Command" on={kind() === "stdio"} onPress={() => kind.set("stdio")} />
        <Choice label="URL" on={kind() === "http"} onPress={() => kind.set("http")} />
      </View>
      <Labeled label="Name">
        <Input value={name()} onChange={({ value }) => name.set(value)} placeholder="github" class={field} />
      </Labeled>
      {kind() === "stdio" ? (
        <Labeled label="Command">
          <Input
            value={command()}
            onChange={({ value }) => command.set(value)}
            placeholder="npx -y @modelcontextprotocol/server-github"
            class={field}
          />
        </Labeled>
      ) : (
        <Labeled label="URL">
          <Input
            value={url()}
            onChange={({ value }) => url.set(value)}
            placeholder="http://127.0.0.1:3000/mcp"
            class={field}
          />
        </Labeled>
      )}
      <Labeled label="What it is for">
        <Input
          value={about()}
          onChange={({ value }) => about.set(value)}
          placeholder="shown to the model, one line"
          class={field}
        />
      </Labeled>
      <View class="flex-row justify-end gap-2 pt-1">
        <Press label="Cancel" onPress={() => sheet.set(false)} />
        <Press label="Add" primary onPress={submit} />
      </View>
    </View>
  );
}

const field =
  "rounded-lg border border-input bg-background px-3 py-2 text-[13px] text-foreground placeholder:text-muted-foreground";

function Labeled(props: { label: string; children: JSX.Element }) {
  return (
    <View class="gap-1.5">
      <Text class="text-[11px] font-medium uppercase tracking-wide text-muted-foreground">{props.label}</Text>
      {props.children}
    </View>
  );
}

function Choice(props: { label: string; on: boolean; onPress: () => void }) {
  return (
    <View
      role="button"
      onPress={props.onPress}
      class={`rounded-lg px-3 py-1.5 ${props.on ? "bg-primary" : "bg-secondary"}`}
    >
      <Text class={`text-[12.5px] font-medium ${props.on ? "text-primary-foreground" : "text-secondary-foreground"}`}>
        {props.label}
      </Text>
    </View>
  );
}

function Press(props: { label: string; onPress: () => void; primary?: boolean; danger?: boolean }) {
  const tone = props.primary ? "bg-primary active:opacity-80" : "bg-secondary hover:bg-secondary/70";
  const ink = props.danger ? "text-destructive" : props.primary ? "text-primary-foreground" : "text-secondary-foreground";
  return (
    <View role="button" accessibilityLabel={props.label} onPress={props.onPress} class={`rounded-lg px-3 py-1.5 ${tone}`}>
      <Text class={`text-[12.5px] font-medium ${ink}`}>{props.label}</Text>
    </View>
  );
}

export { App };
