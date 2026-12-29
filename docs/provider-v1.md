# `loom-provider/v1` External CLI Provider Specification

`loom-provider/v1` lets any local CLI executable (for example `ops-cli` or an internal ops tool) expose live tools—and optional manifest discovery for resources and prompts—through Loom without implementing JSON-RPC, stdio framing, or an MCP server.

A CLI provider can run standalone or merge its capabilities seamlessly into an existing logical MCP server namespace via `mergeInto`.

---

## 1. Configuration

Register a CLI provider with `loom server add-cli` or in `loom.json`:

```json
{
  "name": "ops-cli",
  "enabled": true,
  "transport": "cli",
  "command": "ops-cli",
  "args": [],
  "manifestArgs": ["--loom-manifest"],
  "callArgs": ["--loom-call"],
  "mergeInto": "dbhub",
  "mergeOverride": false
}
```

| Field | Required | Default | Purpose |
| --- | --- | --- | --- |
| `transport` | yes | — | Must be `"cli"`. |
| `command` | yes | — | Executable binary name or path. |
| `args` | no | `[]` | Base arguments passed before `manifestArgs` / `callArgs`. |
| `manifestArgs` | no | `["--loom-manifest"]` | Arguments appended for capability discovery. |
| `callArgs` | no | `["--loom-call"]` | Arguments appended before `<tool_name>` on invocation. |
| `env` / `cwd` | no | inherited | Optional environment overrides and working directory. |
| `mergeInto` | no | `null` | Target logical server name (no self-merges, chains, or cycles). |
| `mergeOverride` | no | `false` | `false`: fill missing tools only; `true`: override matching tools on the target. |

---

## 2. Capability Discovery (`manifest`)

Loom spawns `<command> <args...> <manifestArgs...>` with `stdin` closed and reads one JSON object from `stdout`:

```json
{
  "protocol": "loom-provider/v1",
  "name": "ops-cli",
  "version": "1.0.0",
  "tools": [
    {
      "name": "list_approvals",
      "title": "List SQL Approvals",
      "description": "List recent SQL approval tickets",
      "inputSchema": {
        "type": "object",
        "properties": {
          "instance": { "type": "string", "description": "Optional target DB instance filter" },
          "limit": { "type": "integer", "default": 10 }
        }
      },
      "annotations": { "readOnlyHint": true, "destructiveHint": false }
    },
    {
      "name": "submit_approval",
      "title": "Submit SQL Approval",
      "description": "Submit a SQL change for review and approval",
      "inputSchema": {
        "type": "object",
        "properties": {
          "instance": { "type": "string", "description": "Target DB instance" },
          "sql": { "type": "string", "description": "DDL/DML statement" },
          "reason": { "type": "string", "description": "Change justification" }
        },
        "required": ["instance", "sql"]
      },
      "annotations": { "destructiveHint": true }
    }
  ],
  "resources": [],
  "resourceTemplates": [],
  "prompts": []
}
```

- `protocol` **must** equal `"loom-provider/v1"`; missing or unsupported values fail discovery cleanly.
- `tools` **must** be an array of standard MCP `Tool` objects (optional MCP `2025-11-25` `icons` arrays are also preserved). Entries with no `name` are skipped, and a non-empty array with zero named tools fails discovery. `inputSchema` is forwarded verbatim and never rewritten by Loom.
- **Annotations matter for Progressive MCP & guards:**
  - Setting `annotations.readOnlyHint: true` makes the tool eligible for `<target>__read_tool` (auto-approved in read-only clients like Codex) and read-only TTL caching.
  - Setting `annotations.destructiveHint: true` activates Loom's `guardDestructive` confirmation guard (`--yes` in CLI, `confirmed: true` in progressive `run_tool`).
- `resources`, `resourceTemplates`, and `prompts` are optional arrays using standard MCP shapes. In `loom-provider/v1`, these support **manifest discovery (`list_*`) only**; `resources/read`, `prompts/get`, and `completion/complete` are not yet supported on `transport: "cli"`.
- Non-zero exit codes fail discovery with `stderr` (or `stdout`) surfaced in `lastError`.

---

## 3. Tool Invocation (`call`)

When a tool is called (via `/mcp`, `loom <server> <tool>`, thin shims, or async tasks), Loom spawns:

```text
<command> <args...> <callArgs...> <tool_name>
```

and writes a single newline-terminated JSON object to `stdin` before closing it:

```json
{
  "tool": "submit_approval",
  "arguments": { "instance": "prod-eu", "sql": "ALTER TABLE ...", "reason": "add idx" },
  "context": {
    "server": "dbhub",
    "provider": "ops-cli"
  }
}
```

- Timeout follows the target logical server's `callSecs` when merged (falling back to the provider's `callSecs` or global default `50`s), covering both stdin payload write and process exit.
- Cancellation (`notifications/cancelled` or `POST /api/tasks/:id/cancel`) terminates the child process immediately (`kill_on_drop`).

### Output Normalization & Exit Codes

Loom converts `stdout`, `stderr`, and exit status into an MCP `CallToolResult`:

1. **Native MCP `CallToolResult`** — `stdout` is a JSON object containing a `"content"` array: forwarded directly (`isError` forced `true` if exit code != `0`, defaulted `false` if omitted on exit `0`).
2. **Arbitrary JSON value** — any other valid JSON on `stdout`:
   - Exit `0`: wrapped as `{ "content": [{"type": "text", "text": "<json>"}], "structuredContent": <value>, "isError": false }`.
   - Non-zero exit: wrapped as `{ "content": [{"type": "text", "text": "<json>"}], "isError": true }` (omitting `structuredContent` to honor MCP's `isError: true` exemption).
3. **Plain text / failure** — non-JSON `stdout` (or combined `stdout`/`stderr` on non-zero exit): wrapped as `{ "content": [{"type": "text", "text": "<text>"}], "isError": <exit != 0> }`.

---

## 4. Capability Merge (`mergeInto`)

When `mergeInto` names a logical target server (e.g. `dbhub`):

- Provider tools are exposed under `<target>__<tool>` (MCP `full` mode), `<target>__find_tools` / `<target>__read_tool` / `<target>__run_tool` (MCP `progressive` mode), `loom <target> <tool>` (CLI), and thin shims (`<target> <tool>` in default `shimMode: "server"`, or `<target>-<tool>` when `shimMode: "all"`)—never duplicated under `<provider>__*`.
- Every tool records `originSource: "<provider>"` (`via ops-cli` in CLI and UI).
- **Conflict resolution:** Target native tools win unless `mergeOverride: true`. When multiple providers target the same server, they apply in alphabetical order by provider name—**first-wins** for `mergeOverride: false` and **last-wins** for `mergeOverride: true`.
- **Resilience, fallback & inherited policies:** Merged provider tools stay callable even while the primary target backend is offline or awaiting OAuth login; if `mergeInto` targets a disabled or unconfigured server, the provider falls back to standalone exposure under `<provider>` until the target is enabled. Merged calls inherit the target server's `guardDestructive`, `cacheTtlSecs`, `maxRetries`, `callSecs`, `includeTools`/`excludeTools`, `catalogMode`, per-tool `defaultArgs`/`fixedArgs`, and audit traces.

---

## 5. Quick Example (`ops-cli` -> `dbhub`)

```sh
# 1. Register ops-cli as a CLI provider merged into dbhub
loom server add-cli ops-cli \
  --merge-into dbhub \
  --manifest-arg loom-provider --manifest-arg manifest \
  --call-arg loom-provider --call-arg call \
  --about "SQL change approval workflows" \
  -- ops-cli

# 2. Discover unified capabilities (shows `dbhub/submit-approval  via ops-cli`)
loom search approval --server dbhub
loom describe dbhub submit-approval

# 3. Validate flags & destructive guard without executing
loom dbhub submit-approval --instance prod-eu --sql "CREATE INDEX ..." --dry-run

# 4. Execute (or invoke via /mcp `dbhub__run_tool` / `dbhub__submit_approval`)
loom dbhub submit-approval --instance prod-eu --sql "CREATE INDEX ..." --yes --output json
```
