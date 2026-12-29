// Add / Edit server form supporting stdio, CLI Provider (loom-provider/v1),
// Streamable HTTP, legacy SSE, and optional logical server merging.
// On edit, leaves saved headers/tokens untouched unless the user enters new ones.

import { effect, signal, Text, View, type Signal } from "nsh";
import { Button, Input } from "nsh/base";
import { api, how, isLocalTransport, joinArgsLine, splitArgsLine, splitCommand } from "../api";
import { baseUrl, refreshAll, reportError, servers, showToast } from "../store";
import type { AddServer, PatchServer, ServerSummary, TransportKind } from "../types";
import {
  COMPACT_FIELD_CLASS,
  FIELD_CLASS,
  FilterPill,
  Labeled,
  Press,
  ToggleSwitch,
} from "./Ui";

interface KeyValuePair {
  id: number;
  key: Signal<string>;
  value: Signal<string>;
}

let nextPairId = 1;

function makePair(key = "", value = ""): KeyValuePair {
  return { id: nextPairId++, key: signal(key), value: signal(value) };
}

export function ServerForm(props: {
  initial?: ServerSummary | null;
  onClose: () => void;
}) {
  const loadedKey = signal<string>("__unset__");
  const name = signal("");
  const transport = signal<TransportKind>("stdio");
  const command = signal("");
  const cliArgs = signal("");
  const manifestArgs = signal("");
  const callArgs = signal("");
  const cwd = signal("");
  const url = signal("");
  const token = signal("");
  const about = signal("");
  const mergeInto = signal("");
  const mergeOverride = signal(false);
  const envRows = signal<KeyValuePair[]>([]);
  const headerRows = signal<KeyValuePair[]>([]);
  const saving = signal(false);
  const formError = signal<string | null>(null);

  effect(() => {
    const init = props.initial ?? null;
    const key = init ? `edit:${init.name}` : "add";
    if (loadedKey() === key) return;
    loadedKey.set(key);
    name.set(init?.name ?? "");
    transport.set(init?.transport ?? "stdio");
    if (init?.transport === "cli") {
      command.set(init.command ?? "");
      cliArgs.set(joinArgsLine(init.args));
      manifestArgs.set(joinArgsLine(init.manifestArgs));
      callArgs.set(joinArgsLine(init.callArgs));
    } else if (init?.transport === "stdio") {
      command.set(how(init));
      cliArgs.set("");
      manifestArgs.set("");
      callArgs.set("");
    } else {
      command.set("");
      cliArgs.set("");
      manifestArgs.set("");
      callArgs.set("");
    }
    cwd.set(init?.cwd ?? "");
    url.set(init && !isLocalTransport(init.transport) ? (init.url ?? "") : "");
    token.set("");
    about.set(init?.about ?? "");
    mergeInto.set(init?.mergeInto ?? "");
    mergeOverride.set(Boolean(init?.mergeOverride));
    envRows.set([]);
    headerRows.set([]);
    formError.set(null);
  });

  const isEditing = () => Boolean(props.initial);

  const mergeTargets = () => {
    const selfName = (props.initial?.name ?? name()).trim();
    return servers().filter((srv) => srv.name !== selfName && !srv.mergeInto);
  };

  const removeRow = (list: typeof envRows, id: number) => {
    list.set(list().filter((row) => row.id !== id));
  };

  const addRow = (list: typeof envRows) => {
    list.set([...list(), makePair()]);
  };

  const submit = async () => {
    formError.set(null);
    const serverName = name().trim();
    if (!serverName) {
      formError.set("Enter a server name (letters, digits, '-' or '_').");
      return;
    }

    const kind = transport();
    const local = isLocalTransport(kind);
    const parsedCmd = local ? splitCommand(command()) : null;
    if (kind === "stdio" && !parsedCmd) {
      formError.set("Enter the command to launch the stdio MCP server.");
      return;
    }
    if (kind === "cli" && !parsedCmd) {
      formError.set("Enter the executable command for the CLI provider.");
      return;
    }
    if (!local && !url().trim()) {
      formError.set("Enter the remote MCP server URL.");
      return;
    }

    const mergeTarget = mergeInto().trim();
    const effectiveName = props.initial?.name ?? serverName;
    if (mergeTarget && mergeTarget === effectiveName) {
      formError.set("A server cannot merge into itself.");
      return;
    }

    const envMap: Record<string, string> = {};
    for (const row of envRows()) {
      const k = row.key().trim();
      if (k) envMap[k] = row.value();
    }

    const headerMap: Record<string, string> = {};
    for (const row of headerRows()) {
      const k = row.key().trim();
      if (k) headerMap[k] = row.value().trim();
    }
    const secret = token().trim();
    if (secret) {
      if (local) {
        if (!envMap.AUTHORIZATION) envMap.AUTHORIZATION = `Bearer ${secret}`;
      } else {
        headerMap.Authorization = secret.toLowerCase().startsWith("bearer ")
          ? secret
          : `Bearer ${secret}`;
      }
    }

    const parsedCliArgs = kind === "cli" ? splitArgsLine(cliArgs()) : [];
    const parsedManifestArgs = kind === "cli" ? splitArgsLine(manifestArgs()) : [];
    const parsedCallArgs = kind === "cli" ? splitArgsLine(callArgs()) : [];

    saving.set(true);
    try {
      const target = props.initial ?? null;
      if (target) {
        const patch: PatchServer = {
          transport: kind,
          about: about().trim() || null,
          mergeInto: mergeTarget || null,
          mergeOverride: mergeTarget ? mergeOverride() : false,
        };
        if (local && parsedCmd) {
          patch.command = parsedCmd.command;
          patch.args =
            kind === "cli" ? [...parsedCmd.args, ...parsedCliArgs] : parsedCmd.args;
          patch.manifestArgs = kind === "cli" ? parsedManifestArgs : [];
          patch.callArgs = kind === "cli" ? parsedCallArgs : [];
          patch.cwd = cwd().trim() || null;
          patch.url = null;
          if (Object.keys(envMap).length > 0) patch.env = envMap;
        } else {
          patch.url = url().trim();
          patch.command = null;
          patch.args = [];
          patch.manifestArgs = [];
          patch.callArgs = [];
          patch.cwd = null;
          if (Object.keys(headerMap).length > 0) patch.headers = headerMap;
        }
        await api.patchServer(baseUrl(), target.name, patch);
        showToast(`Updated ${target.name}`);
      } else {
        const body: AddServer =
          local && parsedCmd
            ? {
                name: serverName,
                enabled: true,
                transport: kind,
                command: parsedCmd.command,
                args:
                  kind === "cli" ? [...parsedCmd.args, ...parsedCliArgs] : parsedCmd.args,
                manifestArgs:
                  kind === "cli" && parsedManifestArgs.length > 0
                    ? parsedManifestArgs
                    : undefined,
                callArgs:
                  kind === "cli" && parsedCallArgs.length > 0 ? parsedCallArgs : undefined,
                cwd: cwd().trim() || undefined,
                env: Object.keys(envMap).length > 0 ? envMap : undefined,
                about: about().trim() || undefined,
                mergeInto: mergeTarget || undefined,
                mergeOverride: mergeTarget ? mergeOverride() : undefined,
              }
            : {
                name: serverName,
                enabled: true,
                transport: kind,
                url: url().trim(),
                headers: Object.keys(headerMap).length > 0 ? headerMap : undefined,
                about: about().trim() || undefined,
                mergeInto: mergeTarget || undefined,
                mergeOverride: mergeTarget ? mergeOverride() : undefined,
              };
        await api.add(baseUrl(), body);
        showToast(`Added ${serverName}`);
      }
      await refreshAll();
      props.onClose();
    } catch (e) {
      const msg = e instanceof Error ? e.message : String(e);
      formError.set(msg);
      reportError(e);
    } finally {
      saving.set(false);
    }
  };

  return (
    <View class="gap-3.5 rounded-xl border border-border bg-card p-4">
      <View class="flex-row items-center justify-between gap-2">
        <View class="gap-0.5">
          <Text class="text-[14px] font-semibold text-foreground">
            {isEditing() ? `Edit ${props.initial?.name ?? "server"}` : "Add MCP Server"}
          </Text>
          <Text class="text-[12px] text-muted-foreground">
            {isEditing()
              ? "Changes save to loom.json and reload the proxy automatically."
              : "Loom proxies tools, resources, and prompts and creates live CLI commands."}
          </Text>
        </View>
        <Press label="Close" compact variant="ghost" onPress={props.onClose} />
      </View>

      {formError() ? (
        <View class="rounded-lg border border-destructive/40 bg-secondary px-3 py-2">
          <Text class="text-[12px] text-destructive">{formError() ?? ""}</Text>
        </View>
      ) : null}

      <Labeled label="Transport">
        <View class="flex-row flex-wrap gap-1.5">
          <TransportChoice
            label="Stdio Command"
            active={transport() === "stdio"}
            onPress={() => transport.set("stdio")}
          />
          <TransportChoice
            label="CLI Provider"
            active={transport() === "cli"}
            onPress={() => transport.set("cli")}
          />
          <TransportChoice
            label="Streamable HTTP"
            active={transport() === "http"}
            onPress={() => transport.set("http")}
          />
          <TransportChoice
            label="Legacy SSE"
            active={transport() === "sse"}
            onPress={() => transport.set("sse")}
          />
        </View>
      </Labeled>

      {!isEditing() ? (
        <Labeled label="Name" hint="Used as <name>__<tool> and CLI server name">
          <Input
            value={name()}
            onChange={({ value }) => name.set(value)}
            placeholder={transport() === "cli" ? "ops-cli" : "github"}
            class={FIELD_CLASS}
          />
        </Labeled>
      ) : null}

      {isLocalTransport(transport()) ? (
        <View class="gap-3">
          {transport() === "cli" ? (
            <View class="gap-3">
              <View class="rounded-lg border border-border bg-background/60 px-3 py-2">
                <Text class="text-[11.5px] leading-5 text-muted-foreground">
                  Runs a stateless executable speaking loom-provider/v1 (e.g. ops-cli): discovers tools via manifest args and executes via call args with JSON on stdin.
                </Text>
              </View>
              <View class="flex-row gap-3">
                <View class="flex-1">
                  <Labeled label="Command">
                    <Input
                      value={command()}
                      onChange={({ value }) => command.set(value)}
                      placeholder="ops-cli"
                      class={FIELD_CLASS}
                    />
                  </Labeled>
                </View>
                <View class="flex-1">
                  <Labeled label="Args" hint="Optional base args">
                    <Input
                      value={cliArgs()}
                      onChange={({ value }) => cliArgs.set(value)}
                      placeholder="--profile prod"
                      class={FIELD_CLASS}
                    />
                  </Labeled>
                </View>
              </View>
              <View class="flex-row gap-3">
                <View class="flex-1">
                  <Labeled label="Manifest Args" hint="Default: --loom-manifest">
                    <Input
                      value={manifestArgs()}
                      onChange={({ value }) => manifestArgs.set(value)}
                      placeholder="--loom-manifest"
                      class={`${FIELD_CLASS} font-mono`}
                    />
                  </Labeled>
                </View>
                <View class="flex-1">
                  <Labeled label="Call Args" hint="Default: --loom-call">
                    <Input
                      value={callArgs()}
                      onChange={({ value }) => callArgs.set(value)}
                      placeholder="--loom-call"
                      class={`${FIELD_CLASS} font-mono`}
                    />
                  </Labeled>
                </View>
              </View>
            </View>
          ) : (
            <Labeled label="Command">
              <Input
                value={command()}
                onChange={({ value }) => command.set(value)}
                placeholder="npx -y @modelcontextprotocol/server-github"
                class={FIELD_CLASS}
              />
            </Labeled>
          )}
          <Labeled label="Working Directory" hint="Optional">
            <Input
              value={cwd()}
              onChange={({ value }) => cwd.set(value)}
              placeholder="/path/to/project"
              class={FIELD_CLASS}
            />
          </Labeled>
          <Labeled
            label="Environment Variables"
            hint={
              isEditing() && (props.initial?.envKeys?.length ?? 0) > 0
                ? `Saved keys: ${props.initial?.envKeys?.join(", ")} (add rows to replace)`
                : "Optional KEY / VALUE pairs"
            }
          >
            <View class="gap-1.5">
              {envRows().map((row) => (
                <View class="flex-row items-center gap-1.5">
                  <View class="flex-1">
                    <Input
                      value={row.key()}
                      onChange={({ value }) => row.key.set(value)}
                      placeholder="GITHUB_TOKEN"
                      class={COMPACT_FIELD_CLASS}
                    />
                  </View>
                  <View class="flex-1">
                    <Input
                      value={row.value()}
                      onChange={({ value }) => row.value.set(value)}
                      placeholder="value"
                      class={COMPACT_FIELD_CLASS}
                    />
                  </View>
                  <Press
                    label="Remove"
                    compact
                    variant="ghost"
                    onPress={() => removeRow(envRows, row.id)}
                  />
                </View>
              ))}
              <View class="flex-row">
                <Press label="+ Add env var" compact onPress={() => addRow(envRows)} />
              </View>
            </View>
          </Labeled>
        </View>
      ) : (
        <View class="gap-3">
          <Labeled label="Endpoint URL">
            <Input
              value={url()}
              onChange={({ value }) => url.set(value)}
              placeholder={
                transport() === "sse"
                  ? "http://127.0.0.1:3000/sse"
                  : "https://mcp.linear.app/mcp"
              }
              class={FIELD_CLASS}
            />
          </Labeled>
          <Labeled
            label="Bearer Token"
            hint={
              isEditing() && props.initial?.hasHeaders
                ? "Leave blank to keep existing token/headers"
                : "Optional; or sign in via OAuth after adding"
            }
          >
            <Input
              value={token()}
              onChange={({ value }) => token.set(value)}
              placeholder="Sent as Authorization: Bearer <token>"
              class={FIELD_CLASS}
            />
          </Labeled>
          <Labeled label="Custom Headers" hint="Optional (e.g. X-Api-Key)">
            <View class="gap-1.5">
              {headerRows().map((row) => (
                <View class="flex-row items-center gap-1.5">
                  <View class="flex-1">
                    <Input
                      value={row.key()}
                      onChange={({ value }) => row.key.set(value)}
                      placeholder="X-Api-Key"
                      class={COMPACT_FIELD_CLASS}
                    />
                  </View>
                  <View class="flex-1">
                    <Input
                      value={row.value()}
                      onChange={({ value }) => row.value.set(value)}
                      placeholder="secret"
                      class={COMPACT_FIELD_CLASS}
                    />
                  </View>
                  <Press
                    label="Remove"
                    compact
                    variant="ghost"
                    onPress={() => removeRow(headerRows, row.id)}
                  />
                </View>
              ))}
              <View class="flex-row">
                <Press label="+ Add header" compact onPress={() => addRow(headerRows)} />
              </View>
            </View>
          </Labeled>
        </View>
      )}

      <Labeled
        label="Merge into Logical Server"
        hint="Optional; expose tools under another server's namespace"
      >
        <View class="gap-2">
          <View class="flex-row flex-wrap gap-1.5">
            <FilterPill
              label="Standalone"
              active={mergeInto().trim() === ""}
              onPress={() => {
                mergeInto.set("");
                mergeOverride.set(false);
              }}
            />
            {mergeTargets().map((srv) => (
              <FilterPill
                label={srv.name}
                active={mergeInto().trim() === srv.name}
                onPress={() => mergeInto.set(srv.name)}
              />
            ))}
          </View>
          <Input
            value={mergeInto()}
            onChange={({ value }) => mergeInto.set(value)}
            placeholder="Standalone (leave blank) or target server name (e.g. dbhub)"
            class={COMPACT_FIELD_CLASS}
          />
          {mergeInto().trim() ? (
            <View class="flex-row items-center justify-between gap-3 rounded-lg border border-border bg-background/50 px-3 py-2">
              <View class="min-w-0 flex-1 gap-0.5">
                <Text class="text-[12.5px] font-medium text-foreground">
                  Override matching tools
                </Text>
                <Text class="text-[11.5px] leading-4 text-muted-foreground">
                  {`Replace same-named tools on ${mergeInto().trim()} instead of filling missing tools only.`}
                </Text>
              </View>
              <ToggleSwitch
                checked={mergeOverride()}
                onChange={(checked) => mergeOverride.set(checked)}
                label="Override matching tools"
              />
            </View>
          ) : null}
        </View>
      </Labeled>

      <Labeled label="Description" hint="Shown in MCP initialize instructions">
        <Input
          value={about()}
          onChange={({ value }) => about.set(value)}
          placeholder="One-line summary of what this server does"
          class={FIELD_CLASS}
        />
      </Labeled>

      <View class="flex-row items-center justify-end gap-2 border-t border-border pt-3">
        <Press label="Cancel" onPress={props.onClose} />
        <Press
          label={saving() ? "Saving…" : isEditing() ? "Save Changes" : "Add Server"}
          variant="primary"
          disabled={saving()}
          onPress={() => void submit()}
        />
      </View>
    </View>
  );
}

function TransportChoice(props: { label: string; active: boolean; onPress: () => void }) {
  return (
    <Button
      accessibilityLabel={props.label}
      onPress={props.onPress}
      class={`rounded-lg px-3 py-1.5 ${
        props.active ? "bg-accent" : "border border-border bg-background hover:bg-secondary"
      }`}
    >
      <Text
        class={`text-[12px] font-medium ${
          props.active ? "text-accent-foreground" : "text-muted-foreground"
        }`}
      >
        {props.label}
      </Text>
    </Button>
  );
}
