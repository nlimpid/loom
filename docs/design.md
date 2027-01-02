# Loom Architecture & Design Specification

**Version:** `0.2.0` (`feat/mcp-proxy-enhance-cli`)  
**Scope:** Local Rust MCP proxy daemon (`src/`), Agent-First Dynamic CLI (`loom`), and native macOS AppKit window (`macos/`, built with `nsh.dev`).

---

## 1. Context, Goals & Real-World Drivers

Loom is a single local daemon that fronts multiple Model Context Protocol (MCP) servers behind one Streamable HTTP endpoint (`/mcp`), one token-gated Control API (`/api/*`), and one live-schema CLI (`loom`).

The foundational principle (see [AGENTS.md](../AGENTS.md)) is **automatic live-schema propagation**: MCP's `notifications/tools/list_changed` carries no diff, and a tool can gain, lose, or retype parameters while keeping its name. A statically generated CLI or stale client cache drifts immediately. In Loom, the daemon is the sole watcher of upstreams and the sole source of command/schema truth; every CLI call binds flags against the daemon's live schema at invocation time without rebuilding or reinstalling anything.

Four concrete enterprise drivers shaped the `0.2.0` architecture:

1. **Heavyweight tool catalog bloat (e.g., 155-tool OpenAPI MCPs):** Exposing ~200 raw tools across 5 servers consumes ~268 KB (~67,000 tokens) of `tools/list` schema before a conversation starts and degrades tool selection accuracy. Loom needs both MCP-side catalog shaping (`catalogMode: "progressive"`, glob curation, default/fixed args) and an ultra-compact Agent-First CLI (`loom skill` ~253 tokens, `loom search`).
2. **Repeated per-agent OAuth logins across multi-instance services:** Running multiple remote HTTP MCP instances (e.g., prod + staging database gateways) forces every coding agent (Claude Code, Codex, Cursor, Gemini CLI) to run its own OAuth browser flow and maintain separate expiring tokens. Loom centralizes OAuth 2.1 login, storage, and proactive refresh so signing in once serves every client and CLI.
3. **Incomplete upstream MCP servers needing external capabilities:** Some upstream MCPs omit workflows (e.g., change approval tickets) that already exist in internal CLIs. Rather than hardcoding proprietary bypasses inside Loom, Loom provides logical server composition (`mergeInto`) and a stateless external CLI provider contract (`transport: "cli"`, [`loom-provider/v1`](provider-v1.md)).
4. **Strict read-only client approval policies (e.g., Codex `approval: never`):** Non-interactive agent runners auto-approve MCP tools only when they declare `annotations.readOnlyHint: true`. A single generic `run_tool` meta-tool gets blocked on read-only queries, and legacy upstreams often omit `readOnlyHint`. Loom splits progressive execution into `find_tools`, server-enforced read-only `read_tool`, and `run_tool`, and lets operators overlay `ToolAnnotations` per tool.

---

## 2. Core Architectural Invariants & System Topology

### Invariants

1. **Verbatim upstream `inputSchema`:** Loom never rewrites a backend's `inputSchema`. Enhancements enrich *around* tools (metadata, annotations, icons, aliases, globs, default/fixed argument injection, structured output normalization, safety guards, caching, retries, rate limiting).
2. **`loom.json` is the single configuration source of truth:** Both the CLI and the macOS window edit `<state_dir>/loom.json` atomically (`0600` permissions via `.json.tmp` rename). The daemon polls `loom.json` mtime every `400 ms` (and responds immediately to Control API writes / `POST /api/reload`). All new fields use `#[serde(default)]` for full backward compatibility.
3. **One daemon, owned by `Loom.app`:** Direct terminal `loom serve` (without `--stdio`) is refused unless started by `Loom.app` (`LOOM_MANAGED_BY_APP=1`) or with hidden `--allow-standalone` (automated tests). CLI commands never spawn detached daemons behind the user's back.
4. **Window speaks Control API only:** The `macos/` TSX app communicates exclusively with `/api/*` using `Authorization: Bearer <token>` over `fetch()`. It never speaks MCP and never invents commands the daemon has not generated.
5. **Zero new Cargo dependencies:** All `0.2.0` features build cleanly with `--locked` using the pinned Rust `1.89.0` toolchain (`rust-toolchain.toml`) and existing crates (`tokio`, `reqwest`/rustls, `rusqlite`, `serde`/`serde_json`, `sha2`, `base64`, `getrandom`, `clap`, `anyhow`, `tracing`, `tracing-subscriber`).

### System Topology

```text
  MCP Clients (Codex / Claude / Cursor)       AI Agent / Human Terminal          Loom.app (macOS nsh.dev TSX)
                 │                                       │                                    │
        POST/GET /mcp                           loom <server> <tool>                  fetch /api/* (Bearer)
     (2024-11-05..2026-07-28)                   loom search / skill                + loom-native stdin pipe
                 │                              + thin server shims                           │
                 └──────────────────────────┬────────────┴────────────────────────────────────┘
                                            ▼
                     ┌───────────────────────────────────────────────────┐
                     │            Loom Daemon (`src/server.rs`)          │
                     │  • Dual-era /mcp + Resumable SSE EventStore (256) │
                     │  • Token-gated /api/* (`src/control.rs`)          │
                     │  • Lazy OnceCell OAuth LoginFlow (`src/auth.rs`)  │
                     └──────────────────────┬────────────────────────────┘
                                            ▼
                     ┌───────────────────────────────────────────────────┐
                     │       Pool & Composition (`src/pool.rs`)          │
                     │  • Logical server merge (`mergeInto`, provenance) │
                     │  • Enhancement pipeline (`src/enhance.rs`)        │
                     │  • Async Tasks (`src/tasks.rs`) & Audit (`audit`) │
                     │  • Live schema binding (`commands.rs`) & `shims`  │
                     └────┬────────────┬────────────┬────────────┬───────┘
                          ▼            ▼            ▼            ▼
                        stdio    Streamable HTTP   SSE      CLI Provider
                     (child proc)  (reqwest/SSE) (legacy) (`loom-provider/v1`)
```

### State Directory Layout

Resolved in order: `$LOOM_HOME` → `$XDG_CONFIG_HOME/loom` → `$HOME/.config/loom`.

| Path | Mode | Purpose |
| --- | --- | --- |
| `loom.json` | `0600` | Server definitions, global timing/shim settings, and `enhancements` map |
| `token` | `0600` | 32-byte random hex daemon bearer token (required by `/api/*`, LAN `/mcp`, and `PUBLIC_URL` login pages) |
| `listen` | default | Actual bound `host:port` written on `TcpListener::bind` (rewrites `0.0.0.0` → `127.0.0.1`, `::` → `::1`) |
| `loom.db` | `0600` | SQLite OAuth 2.1 state: client registrations, refresh/access tokens, expiry timestamps, login status |
| `schemas/<server>.json` | default | Persisted latest and previous `ListedTools` + `changedAt` for warm restarts and schema-diff diagnostics |
| `shims/` (or `shimsDir`) | `0755` scripts | Daemon-managed `# loom-managed-shim` POSIX wrappers (`shimMode`: `server` default, `all`, or `off`) |
| `outputs/` | dir `0700`, files `0600` | Atomic spill-to-file full CLI outputs when stdout exceeds `--max-chars` |

---

## 3. Capability 1 — Dual-Era MCP Proxy (`/mcp`)

Implemented in `src/protocol.rs`, `src/backend.rs`, `src/pool.rs`, and `src/server.rs`.

### Dual-Era Protocol Negotiation

- **Supported versions (`SUPPORTED_VERSIONS`):** `2026-07-28`, `2025-11-25` (default `PROTOCOL_VERSION`), `2025-06-18`, `2025-03-26`, `2024-11-05`.
- **Version resolution precedence on `POST /mcp`:** `params._meta["io.modelcontextprotocol/protocolVersion"]` → `params.protocolVersion` → `MCP-Protocol-Version` HTTP header → session's negotiated version → default `2025-11-25`.
- **Response headers:** Every JSON and SSE `/mcp` response echoes `MCP-Protocol-Version` and `Mcp-Session-Id`. `Mcp-Method` and `Mcp-Name` routing headers are accepted and logged for observability.
- **Stateless `2026-07-28` support:**
  - `server/discover` RPC returns `{ protocolVersion, supportedVersions, capabilities, serverInfo, instructions }` without requiring a prior `initialize` handshake (unversioned requests without `MCP-Protocol-Version` or `_meta["io.modelcontextprotocol/protocolVersion"]` default to `2026-07-28`).
  - `tools/list` responses in stateless era (`>= 2026-07-28`) include `ttlMs: 30000` and `cacheScope: "session"`.
- **Capabilities advertised** in both `initialize` and `server/discover`: `tools.listChanged: true`, `resources`, `prompts`, `completions`, and `tasks` (`list`, `cancel`, `requests.tools.call`).

### Resumable SSE & Session Lifecycle

- **Resumable `GET /mcp`:** Outbound `notifications/tools/list_changed` events are assigned monotonic IDs and stored in a bounded ring buffer (`EventStore`, capacity `256`). A reconnecting client sending `Last-Event-ID: <id>` immediately replays missed events before streaming live updates (`id: <seq>\nevent: message\ndata: <json>\n\n`).
- **Session expiry:** Idle sessions are swept after `LOOM_SESSION_TTL_SECS` (default `1800`s / 30 min); `DELETE /mcp` removes the session immediately (`204`).
- **HTTP connection semantics:** `/api/*` responses send `Connection: close` cleanly (without a conflicting `keep-alive` header) and close the socket immediately so concurrent `fetch()` requests from NSH QuickJS never stall.
- **Stdio gateway mode:** `loom serve --stdio` serves the exact same JSON-RPC engine line-delimited on stdin/stdout (with `notifications/tools/list_changed` fanout and `notifications/cancelled` forwarding).

### Full Primitive Proxying & Upstream Transports

| Upstream Transport | Implementation (`src/backend.rs`, `src/cli_provider.rs`) | Schema Change Delivery |
| --- | --- | --- |
| `stdio` | Child process, newline-delimited JSON-RPC, idle stop after `idleSecs` (`600`s) | `notifications/tools/list_changed` on stdout + call-driven revalidation |
| `http` | Streamable HTTP (`reqwest`/rustls), `MCP-Protocol-Version`, concurrent POSTs, standing `GET` SSE listener (stops on `405`) | POST response, standing `GET` SSE stream, or call-driven revalidation |
| `sse` | Legacy `2024-11-05` HTTP+SSE (`endpoint` discovery + event stream) | SSE stream (closes slot on EOF so the next call reconnects lazily) |
| `cli` | Stateless `loom-provider/v1` child process (`manifestArgs` / `callArgs`) | Call-driven revalidation, explicit refresh, or `pollSecs` |

Proxied MCP methods:

- **Tools:** `tools/list` (with optional `cursor` + `pageSize` pagination), `tools/call` (`<server>__<tool>` via `names::router_name`, collision disambiguation via `names::uniquify`).
- **Resources:** `resources/list`, `resources/templates/list`, `resources/read` (routed via cached URI-to-server registry in `Pool`, falling back to enabled servers; returns empty fallback on upstream `-32601`).
- **Prompts:** `prompts/list` (namespaced `<server>__<prompt>`), `prompts/get`.
- **Completions:** `completion/complete` (routes prompt/resource completion references to owning upstream).
- **Cancellation:** Active downstream `(session, requestId)` calls register a `oneshot::Sender<()>` in `Front::in_flight`; `notifications/cancelled` signals the upstream backend (`notifications/cancelled` for MCP backends or `kill_on_drop` for CLI providers).

### Cache Freshness & Instant Startup Architecture

- **Lazy connection pool:** Backends are never dialed on daemon startup. Disk snapshots in `schemas/<server>.json` warm `tools/list` and `GET /api/tools?cachedOnly=true` immediately.
- **Call-driven revalidation:** Lists older than `revalidateSecs` (`30`s) answer from cache and trigger a deduplicated background re-list. Failed servers are held out of `tools/list` for `retrySecs` (`15`s); direct calls still retry.
- **Schema diff injection:** When a backend rejects a call (`-32601`, `-32602`, or `isError: true`) and the cached list is older than `EXPLAIN_MIN_AGE` (`2`s), Loom triggers a fresh re-list; if the tool's SHA-256 key (`Tool::key` over `[name, description, inputSchema, outputSchema]` with sorted keys) changed, Loom attaches `_meta["loom/schema"]` (`server`, `tool`, `added`, `removed`, `retyped`, `requiredAdded`, `requiredRemoved`, `listed`, `changedAt`) without resending the call.
- **Startup latency optimizations:**
  1. `Front::login` uses a lazy `tokio::sync::OnceCell<LoginFlow>` initialized in `spawn_blocking` only on first OAuth request—avoiding synchronous OS root certificate loading before `TcpListener::bind`.
  2. Initial shim sync runs in a background `spawn_blocking` task after `Pool::start`.
  3. `GET /api/tools?cachedOnly=true` returns an instant zero-network snapshot so the macOS window never stalls on remote HTTPS servers at boot.

---

## 4. Capability 2 — Protocol Enhancement Pipeline, Async Tasks & Auth Broker

### Enhancement Pipeline (`src/enhance.rs`, `src/pool.rs`, `src/audit.rs`)

Per-server policies live in `Config.enhancements[server]` (with `config::load` also merging inline `servers[].{enhance,callSecs,pollSecs}` for hand-edited configs).

| Stage | Config Keys | Behavior & Safety Rule |
| --- | --- | --- |
| **Catalog Filtering** | `includeTools`, `excludeTools`, `tools[t].enabled` | Case-insensitive `*` globs matching backend name or alias; `enabled: false` hides and refuses calls. |
| **Metadata & Icon Overlays** | `tools[t].{alias,title,description,annotations,icons}` | Overlays non-schema metadata and MCP `2025-11-25` `icons`; strips `outputSchema` for clients `< 2025-06-18`. Never touches `inputSchema`. |
| **Arg Presets** | `tools[t].{defaultArgs,fixedArgs}` | `defaultArgs` fills omitted keys; `fixedArgs` always overrides keys before validation/cache/execution. |
| **Background Schema Poller** | `pollSecs` | Opt-in per-server timer (`>= 1`s) calling `relist_held` to synthesize `notifications/tools/list_changed` for static backends that never emit notifications. |
| **Destructive / Confirm Guard** | `guardDestructive`, `tools[t].requireConfirm` | Blocks execution unless `confirmed: true` (`--yes` in CLI, inline confirm in UI, `confirmed: true` in progressive `run_tool`). Returns `403 { kind: "confirm_required" }` on `/api/call` or `isError: true` on `/mcp`. |
| **Concurrency & Rate Limit** | `maxConcurrency`, `rateLimitRpm` | Per-server `tokio::sync::Semaphore` (5s acquire timeout) and sliding 60-second window RPM limiter. |
| **Read-Only TTL Cache** | `cacheTtlSecs`, `tools[t].cacheTtlSecs` | Bounded in-memory cache (`512` entries max), keyed by `(server, tool, sha256(args))`. **Strictly active only when effective `readOnlyHint == true`** and `isError != true`. Invalidated per server on `list_changed`, config change, refresh, or reconnect. |
| **Safe Idempotent Retries** | `maxRetries` | Exponential backoff on transient transport or HTTP `408`/`429`/`5xx` errors. **Strictly limited to `readOnlyHint == true` or `idempotentHint == true`**; never retries `GuardError`, JSON-RPC `RpcError`, or non-idempotent tools. |
| **Structured Output Bridge** | `normalizeStructuredOutput` | When `isError != true`: parses pure-JSON single text items into `structuredContent`, mirrors `structuredContent` into a JSON text item when missing, and strips `structuredContent` (after ensuring text mirror) for clients `< 2025-06-18`. Never normalizes when `isError: true`. |
| **Redacted Audit Ring Buffer** | Built-in (`src/audit.rs`) | 500-entry bounded `VecDeque<TraceEntry>` + monotonic `eventSeq` (`AtomicU64`). Records `tool_call`, `schema_change`, `resource_read`, `prompt_get`, `server_event` across `mcp`, `cli`, `ui`, `daemon`, `auth`. Normalizes `-` to `_` and recursively redacts sensitive keys (`key`, `token`, `secret`, `password`, `passwd`, `authorization`, `api_key`, `apikey`, `access_key`, `credential`, `private_key`, `cookie`, `bearer`, `jwt`, covering hyphenated variants like `x-api-key` and `private-key`) to `"[REDACTED]"`. |

### Proxy-Synthesized Async Tasks (`src/tasks.rs`)

Any synchronous upstream tool gains MCP async task semantics without upstream changes:

- Sending `tools/call` with `params.task` or `_meta["io.modelcontextprotocol/task"]` (both direct `/mcp` calls and progressive `read_tool`/`run_tool`), or `POST /api/call` with `async: true`, checks enable/guard policies synchronously, forwards the requested `ttl` and negotiated `protocolVersion`, spawns the backend call in a Tokio task (inserting the task slot under lock before spawning so immediate completions never race), and returns a `CreateTaskResult` carrying both `2026-07-28` top-level fields (`resultType: "task"`, `taskId`, `status`, `ttl`, `pollInterval`) and the `2025-11-25` nested `task` object.
- MCP methods: `tasks/get`, `tasks/result` (blocks up to `30`s via race-free `tokio::sync::Notify`), `tasks/list`, `tasks/cancel`.
- Cancellation sends the upstream `oneshot` cancellation hook first and waits a `250 ms` grace window before fallback `AbortHandle::abort()`, ensuring `notifications/cancelled` flushes upstream cleanly.
- Bounded to `256` tasks (evicting oldest terminal tasks when full) with default `ttl` of `300,000 ms` (clamped `1s..1h`) and `pollInterval` of `500 ms`.

### Centralized Single-Login OAuth 2.1 Broker (`src/auth.rs`, `src/store.rs`, `src/login_page.rs`)

- **Discovery chain (`auth::discover`):**
  1. Path-aware RFC 9728 metadata: `{origin}/.well-known/oauth-protected-resource{path}`.
  2. Live endpoint probe for `401 WWW-Authenticate: Bearer ... resource_metadata="..."` (also extracting `scope="..."`).
  3. Root fallback: `{origin}/.well-known/oauth-protected-resource`.
  4. Authorization server metadata: RFC 8414 `{issuer}/.well-known/oauth-authorization-server` → OIDC Discovery 1.0 `{issuer}/.well-known/openid-configuration` (path-aware and bare variants) → legacy origin AS fallback.
- **Flow:** Dynamic Client Registration (DCR, re-registered if callback URI moves) → PKCE `S256` + RFC 8707 `resource` parameter → browser consent → `/callback` token exchange → Streamable HTTP `initialize` + `Mcp-Session-Id` + `tools/list` verification (supporting both JSON and multi-event SSE responses) → atomic write to `loom.json` (`Authorization: Bearer`) and SQLite `loom.db` (`0600`).
- **Proactive & 401 refresh:** Tokens within 60s of expiry or rejected with an expiry 401 challenge are refreshed once under a per-server mutex (`Pool::refresh_locks`, preventing refresh-token rotation races). Tool calls are never resent after a 401 refresh; `tools/list` retries once.
- **Shared access:** Every MCP client (`/mcp`), CLI invocation, and desktop window shares the single authenticated session in Loom (`loom server login <name>`, `loom server logout <name>`, `loom auth status`).

---

## 5. Capability 3 — Capability Composition (`mergeInto`) & External CLI Provider

Implemented in `src/config.rs`, `src/cli_provider.rs`, `src/pool.rs`, and `src/control.rs`. Full wire protocol specification is in [docs/provider-v1.md](provider-v1.md).

### Logical Server Merge (`mergeInto`)

- Any enabled server (`stdio`, `http`, `sse`, or `cli`) may specify `mergeInto: "<target>"` and optional `mergeOverride: bool` (default `false`).
- **Validation (`Config::validate_merges`):** Strictly rejects self-merges (`A -> A`), chained merges (`A -> B -> C`), and cycles (`A -> B -> A`) on config load and on every API/CLI write.
- **Unified namespace:** Merged provider tools are exposed under `<target>__<tool>` (MCP), `loom <target> <tool>` (CLI), and `<target>` shims—never duplicated under `<provider>__*` and never generating orphan `<provider>` shims.
- **Conflict resolution & provenance:** Target native tools win unless `mergeOverride: true`. When multiple providers target the same server, they apply in alphabetical order by provider name—**first-wins** for `mergeOverride: false` and **last-wins** for `mergeOverride: true`. Every tool carries `originSource` (shown as `via <provider>` in CLI and UI).
- **Resilience, fallback & policy inheritance:** Merged provider tools remain available even if the primary target backend is temporarily offline or awaiting OAuth login; if `mergeInto` names a disabled or unconfigured target, the provider falls back to standalone exposure under `<provider>` (including `<provider>` shims) until the target is enabled. Calls route transparently to the owning physical backend while inheriting the target logical server's enhancement policies (`guardDestructive`, cache, retries, globs, `catalogMode`, argument presets, `callSecs` falling back to provider/global, and audit traces).

### External CLI Provider (`transport: "cli"`, `loom-provider/v1`)

Allows any local executable (such as `ops-cli`) to contribute MCP tools in ~20 lines with zero JSON-RPC boilerplate:

- **Discovery:** `<command> <args...> <manifestArgs...>` (default `["--loom-manifest"]`) → stdout JSON with `"protocol": "loom-provider/v1"` and `"tools": [...]` (+ optional `resources`, `resourceTemplates`, `prompts`, and per-tool `icons`). Disk schema cache fingerprints include `manifestArgs` and `callArgs` so edits invalidate stale snapshots. Note: in v1, `resources`, `resourceTemplates`, and `prompts` support manifest discovery (`list_*`) only; `resources/read`, `prompts/get`, and `completion/complete` are not yet supported on `transport: "cli"`.
- **Invocation:** `<command> <args...> <callArgs...> <tool>` (default `["--loom-call"]`) with stdin `{ "tool", "arguments", "context": { "server", "provider" } }`. Stdin write and process completion run together inside the call timeout and cancellation hook.
- **Output normalization:** Accepts native MCP `CallToolResult` (`content` array), arbitrary JSON (auto-wrapped into `content` text + `structuredContent` on exit `0`, or text-only with `isError: true` and no `structuredContent` on non-zero exit), or plain text/stderr. Non-zero exit codes always force `isError: true`.

---

## 6. Capability 4 — Heavyweight MCP Shaping

Implemented in `src/enhance.rs`, `src/pool.rs`, and `src/server.rs`.

1. **Glob curation (`includeTools` / `excludeTools`):** Case-insensitive `*` wildcard filters evaluated against both backend names and aliases.
2. **Argument presets (`defaultArgs` / `fixedArgs`):** Applied before validation/dry-run preview/cache/execution so repetitive parameters (environment, workspace, project) need not be repeated on every call, without altering upstream `inputSchema`.
3. **Progressive MCP Catalog (`catalogMode: "progressive"`):**
   - Over `/mcp` `tools/list`, a server in `progressive` mode collapses its entire curated tool list into **3 compact meta-tools**:
     - **`<server>__find_tools`** (`readOnlyHint: true`, `destructiveHint: false`, `idempotentHint: true`, `openWorldHint: false`): relevance search over the server's curated tools returning `tool`, `backendName`, `originSource`, `description`, `readOnly`, `requireConfirm`, `compactSchema`, and usage hints.
     - **`<server>__read_tool`** (`readOnlyHint: true`, `destructiveHint: false`, `idempotentHint: true`): takes `{ tool, arguments? }` and **strictly enforces server-side** that effective `readOnlyHint == true` (merging upstream annotations + Loom `ToolPolicy` overlay) before touching the backend. Unannotated or mutating tools are refused (`isError: true`, recorded as `blocked` in audit) with instructions to use `<server>__run_tool`. This guarantees read-only auto-approval in strict clients like Codex (`approval: never`) without creating a write bypass.
     - **`<server>__run_tool`** (`readOnlyHint: false`): takes `{ tool, arguments?, confirmed? }` and runs any curated tool through the full guard/cache/retry/audit pipeline.
   - Direct `<server>__<tool>` calls over `/mcp` continue to work if a client already knows the name, and the Dynamic CLI (`loom search`, `loom tools`, `loom <server> <tool>`) always sees the full curated catalog.

---

## 7. Capability 5 — Agent-First Dynamic CLI

Implemented in `src/commands.rs`, `src/cli.rs`, `src/cli_output.rs`, `src/shims.rs`, and `src/main.rs`.

### Live-Schema Flag Binding (`src/commands.rs`)

`loom [--home DIR] call <server> [<tool> [flags...]]` (and direct shorthand `loom [--home DIR] <server> [<tool> [flags...]]` via `#[command(external_subcommand)]`) forwards raw `argv` to `POST /api/call`. The daemon binds flags against the server's current `inputSchema`:

- **Name folding:** Kebab/snake/camel case fold together (`create_issue` == `create-issue` == `createIssue`), exact match wins, ambiguous folds fail naming both.
- **Type-aware parsing & `--` escape hatch:** Booleans (`--flag`, `--flag=false`, `--no-flag`), strings preserved verbatim (`-5`, `0123`), integers/numbers parsed strictly, repeatable arrays (including object arrays), JSON fallback for nested objects, `--json OBJ|@FILE|-` base payload merged beneath flags. Trailing CLI wrapper flags (`--dry-run`, `--async`, `--max-chars`, `--no-truncate`) are parsed after `<tool>` unless preceded by `--`; `--help`, `--output`, and `--json` defer to tool properties of the same name when present in the live schema.
- **Live schema adaptation:** Before refusing a call (unknown tool, unknown flag, missing/bad value), `POST /api/call` re-lists the server once unconditionally (`relist = true`) against the live backend before returning the final `422`/`404`. Open schemas (`additionalProperties: true` or top-level `anyOf`/`oneOf`/`allOf`/`$ref`) pass extra flags through to the backend. Removed flags cite when they were removed (`removed: true`); typos emit Levenshtein suggestions (`suggest`).
- **Config reload:** `loom reload` reads `loom.json` through `config::load` (preserving inline `servers[].{enhance,callSecs,pollSecs}`) and touches the file to notify the daemon watcher.

### Agent-First Ergonomics

| Capability | CLI Interface | Contract / Default |
| --- | --- | --- |
| **Cross-server search** | `loom search [QUERY...] [--server NAME] [--limit 15] [--json]` | Ranked relevance over name/alias/server/title/param names/descriptions (`GET /api/search`) |
| **Token-compact catalog** | `loom tools [server] [--all] [--compact] [--json]` | `--compact` prints 1-line-per-tool without padding or shim columns |
| **Live schema & diff** | `loom describe <server> <tool> [--json]` | Live flags, `new since` markers, annotations, policy, `originSource`, diff |
| **Validate without executing** | `loom <server> <tool> --dry-run [flags]` | Runs live schema binding, `defaultArgs`/`fixedArgs`, and guard check; never dials backend |
| **Self-healing errors** | `--output json` (or default `text`) on `422`/`403`/`404` | `stderr` receives structured JSON (`ok: false`, `exitCode`, `kind`, `error`, `flag`, `suggest`, `removed`, `missingRequired`, `nextCommand`, inline compact `schema`) or readable equivalent so agents self-correct in 1 turn |
| **Spill-to-file context guard** | `--max-chars N`, `--no-truncate`, `LOOM_MAX_OUTPUT_CHARS` | Default `24,000` chars in `text` mode; unlimited in `raw`/`json` unless set (`0` = unlimited). Full output atomically spilled to `<state_dir>/outputs/<ts>-<server>-<tool>.<ext>` (`0600`, dir `0700`); JSON mode returns valid `{ truncated, totalChars, previewChars, savedTo, preview }` |
| **Agent Skill generator** | `loom skill [--server NAME] [--json]` | ~250-token Markdown for `AGENTS.md`/`SKILL.md` (`GET /api/skill` + offline `loom.json`/`schemas/` fallback) |
| **MCP primitives** | `loom resource list\|templates\|read`, `loom prompt list\|get`, `loom call --async` + `loom task list\|get\|wait\|cancel` | Exposes resources, prompts, and async tasks (`completion/complete` is proxied on `/mcp`, while `POST /api/complete` powers shell tab completion). `resource read`, `prompt get`, and `task wait` support `--output text\|json\|raw` and spill-to-file (`--max-chars`/`--no-truncate`); `list`/`templates`/`get`/`cancel` accept `--json` |
| **Thin shims (`shimMode`)** | `loom shims list\|path\|sync\|mode <server\|all\|off>\|clean` | Default `shimMode: "server"` creates only per-server `<server>` wrappers (skipping reserved POSIX names, never overwriting unmanaged files) and auto-prunes stale `# loom-managed-shim` scripts |
| **Live shell completions** | `loom completions zsh\|bash\|fish` + hidden `loom __complete` | Queries `POST /api/complete` at Tab time (exit 0 silently if offline); covers subcommands, direct `<server>`, and managed shims |
| **Client config import** | `loom server import claude [--path] [--names a,b] [--all] [--include-projects] [--replace] [--dry-run]` | Imports `~/.claude.json` with prefix filter, deduplication, and zero secret printing |

**CLI exit codes:** `0` done, `1` tool error (`isError: true`) or general CLI error, `2` refused (bad flags, destructive guard, unknown command, direct `loom serve`), `3` daemon (`Loom.app`) or backend unreachable.

---

## 8. Capability 6 — Application-Owned Lifecycle & Magpie `nsh.dev` TSX UI

Implemented in `macos/ext/loom-native/src/lib.rs`, `macos/src/**`, `macos/nsh.json`, and `macos/theme.json`.

### Application-Owned Daemon Lifecycle

1. **Exclusive ownership:** Running `loom serve` directly from a terminal exits with code `2` (`loom: the daemon is managed by Loom.app...`). `Loom.app` spawns `~/.local/bin/loom serve --addr 127.0.0.1:3427` (passing the default loopback address explicitly) with `LOOM_MANAGED_BY_APP=1` and a piped `stdin` handle held in `loom-native`'s process-global `MANAGED_DAEMON` mutex.
2. **Zero-polling teardown:** Inside `loom serve`, `wait_stdin_eof()` awaits EOF on `tokio::io::stdin()`. Quitting, restarting, or crashing `Loom.app` closes the pipe immediately; `loom-native` waits up to `1000 ms` (`EOF_GRACE_PERIOD`) for clean exit before fallback `SIGKILL`, while the daemon itself cancels `Front::serve`, drains backends (up to `2 s`), and normally exits `0` in ~1.3 ms.
3. **Apple Silicon safe binary install:** `loom-native::install_binary` compares `0o755` mode, file size, and streaming 64 KiB byte chunks before copying the bundled daemon (`Contents/Resources/nsh/assets/bin/loom`) to `~/.local/bin/loom`. When identical, it skips the 14 MB copy completely. When updating, it writes a sibling `.loom.tmp.<pid>.<seq>`, sets `0o755`, and atomically `fs::rename`s onto a fresh inode so macOS AMFI never invalidates cached Mach-O code signatures.
4. **Native state reads & fast readiness:** Because packaged `nsh` apps sandbox `fs/promises` and strip `LOOM_HOME`/`XDG_CONFIG_HOME` from `process.env`, `loom-native` exposes `Daemon.boundAddress()`, `Daemon.token()`, `Daemon.start()`, `Daemon.stop()`, and `Daemon.restart()`. `macos/src/daemon.ts` polls readiness with fast backoff (`20 ms` × 10 → `50 ms` × 20 → `100 ms`).

### Magpie `nsh.dev` TSX Architecture

- **Framework:** Native macOS AppKit shell compiled from TSX (`nsh` 0.11.1, SolidJS-style fine-grained signals, Tailwind classes, single `macos/theme.json` palette with indigo `#4f46e5`/`#a5b4fc` accent, `980×660` default / `760×520` min, 1024×1024 macOS icon at `macos/assets/icon.png` compiled into `AppIcon.icns`).
- **Visual contract:** Off/disabled states render as a **hollow ring** (`border` + transparent fill), never merely a dimmer color.
- **State sync:** `macos/src/store.ts` loads `status`, `servers`, `tools?cachedOnly=true`, `traces`, `tasks`, `shims`, and `mcp-config` on boot without blocking on remote HTTPS servers, then polls lightweight `GET /api/events?since=<seq>` every `1.5 s`.
- **4-Page Information Architecture** (`200px` sidebar + quiet main canvas):
  1. **Library (`LibraryPage.tsx` + `ServerForm.tsx`):** Server list with status marks, transport/tool/enhancement/merge chips (`cli`, `merged (+N)`, `-> target`), switches, expandable detail panels (OAuth `Sign in` / `Sign out`, telemetry, quick actions), Add/Edit modal (`stdio`, `http`, `sse`, `cli` + `mergeInto`/`mergeOverride`), and collapsible **Connect MCP Clients** card (`Claude`, `Cursor`, `Codex`, `Generic`, and **`Agent CLI`** skill with live `~N tokens` chip).
  2. **Tools & CLI (`ToolsPage.tsx`):** Search + server filter, CLI Shims bar (`Server only` | `All tools` | `Off` selector + `Sync Shims` + copy `export PATH=...`), per-tool enable switches, `via <originSource>` provenance chips, and **Live Tool Inspector & Runner** (live `inputSchema` form/JSON modes, `Dry Run` preview, `Run Tool`, inline confirmation banner on `403 confirm_required`, Text/Structured/Raw output).
  3. **Enhancements (`EnhancementsPage.tsx`):** Server selector (with redirect notice when selecting a `mergeInto` provider), automatic protocol upgrades summary, **Heavyweight MCP Shaping** (`Full catalog` vs `Progressive (find + read + run)`, `includeTools`/`excludeTools` globs), middleware settings (`normalizeStructuredOutput`, `guardDestructive`, `pollSecs` min `1`s, `cacheTtlSecs`, `maxRetries`, `callSecs`, `maxConcurrency`, `rateLimitRpm` 60s sliding window), and per-tool policy overlays (`enabled`, `alias`, `readOnlyHint`/`idempotentHint`/`destructiveHint` toggles, `requireConfirm`).
  4. **Activity (`ActivityPage.tsx`):** Newest-first live audit feed (`GET /api/traces`) with server and status filters (`All`, `OK`, `Errors`, `Blocked`, `Cached`), expandable redacted arguments/summary, Clear button, and active/recent Async Tasks panel (`GET /api/tasks`).

### Control API Summary (`src/control.rs`, `src/server.rs`)

All `/api/*` routes require `Authorization: Bearer <token>`, support CORS (`GET, POST, PATCH, DELETE, OPTIONS`), and return JSON with `Connection: close`. An unauthenticated `GET /health` liveness probe (`{ "ok": true }`) is served alongside `/api/*`.

| Method & Route | Purpose |
| --- | --- |
| `GET /health` | Unauthenticated liveness probe (`{ "ok": true }`) |
| `GET /api/status` | Daemon version, listen/MCP URLs, `shimsDir`, `shimMode`, logical server/tool counts, `activeTasks`, `protocolVersions`, `eventSeq` |
| `GET /api/events?since=<seq>` | Lightweight change poll (`{ eventSeq, changed }`) |
| `POST /api/reload` | Reload `loom.json` immediately |
| `GET /api/mcp-config` | Client connection config (`{ url, stdioCommand, snippets: { claude, cursor, codex, generic } }`) |
| `GET /api/skill[?server=]` | Compact Markdown Agent CLI skill (`{ markdown, servers, tools, estimatedTokens }`) |
| `GET /api/auth/status` | Centralized OAuth/credential state for every configured server |
| `GET /api/servers` / `POST /api/servers` | List server snapshots / add or replace server |
| `GET /api/servers/:name` / `PATCH /api/servers/:name` / `DELETE /api/servers/:name` | Server detail (`server`, `tools`, `recentTraces`), partial update (preserves omitted secret headers and omitted `enhance` fields/policies), remove |
| `POST /api/servers/:name/{enabled,refresh,reconnect,login}` | Toggle enabled, force re-list + cache clear, reconnect, initiate OAuth login flow |
| `DELETE /api/servers/:name/auth` | Sign out: strip `Authorization` header, clear SQLite tokens, drop connection & cache |
| `POST /api/servers/:name/tools/:tool/policy` | Full-replace per-tool `ToolPolicy` overlay for `:tool` (empty `{}` removes the override) |
| `GET /api/tools[?server=&includeDisabled=&cachedOnly=]` | Live or zero-network cached tool catalog with `originSource` and schema diffs |
| `GET /api/tools/:server/:tool` | Tool detail, live `cliHelp`, `compactSchema`, policy, annotations, diff |
| `GET /api/search?q=&server=&limit=` | Ranked cross-server relevance tool search |
| `POST /api/call` | Live-schema flag binding, `help`, `dryRun`, `async`, guarded execution, self-healing errors |
| `GET /api/resources[?server=]` / `GET /api/resource-templates[?server=]` / `POST /api/resources/read` | Aggregated MCP resources list, templates, and traced read |
| `GET /api/prompts[?server=]` / `POST /api/prompts/get` | Aggregated MCP prompts list and traced render |
| `GET /api/tasks` / `GET /api/tasks/:id` / `POST /api/tasks/:id/{wait,cancel}` | Proxy-synthesized async task inspection, notify-based wait (`0..300s`), and cancel |
| `GET /api/traces[?server=&limit=&since=]` / `DELETE /api/traces` | Read or clear redacted 500-entry audit ring buffer |
| `GET /api/shims` / `POST /api/shims/sync` | Inspect shims; sync/prune shims (optional `{ mode }` persists `shimMode`) |
| `POST /api/complete` | Live shell completion candidates for subcommands, direct `<server>`, tools, flags, enums |

---

## 9. Security & Privacy Boundaries

- **DNS rebinding & browser isolation (`/mcp`):** Rejects non-loopback `Origin` (`403`), non-loopback `Host` on loopback binds (`403`, unless matching `PUBLIC_URL`), and non-`application/json` POSTs (`415`). Non-loopback (`--lan`) requires constant-time verified `Authorization: Bearer <token>` (`401`).
- **Sign-in page guard (`/` and `/login/:name`):** Loopback peer IP only when `PUBLIC_URL` is unset (`403` from remote peers even under `--lan`), or gated by the daemon token when `PUBLIC_URL` is configured (`?token=` moved to an `HttpOnly; SameSite=Strict` cookie `loom_token` via `303`). `/callback` stays reachable only for active daemon-issued random `state` + PKCE `verifier` entries.
- **Secret files at `0600`:** `loom.json`, `token`, `loom.db`, and spilled CLI outputs under `outputs/` (directory `0700`) are written owner-only.
- **Zero-secret telemetry & import:** `AuditLog` normalizes `-` to `_` and recursively masks sensitive keys (including `api-key`, `x-api-key`, `private-key`, `cookie`, `bearer`, `jwt`); `ServerSnapshot` exposes `hasHeaders` and `envKeys` only (never values); `loom server import claude` never prints raw header/env values or query secrets.
- **Read-only & destructive boundaries:** `<server>__read_tool` strictly enforces effective `readOnlyHint == true` server-side; `guardDestructive` and `requireConfirm` block unconfirmed calls across both `/mcp` and `/api/call`.

---

## 10. Empirical Evaluation & Explicit Trade-Offs

### Measured Performance & Token Efficiency

Evaluated live against 5 real signed-in Streamable HTTP servers (`199` total tools: 1 × `155`-tool OpenAPI server + 4 × `11`-tool database gateway servers) using `codex-cli 0.171.0` with a DeepSeek model via a local OpenAI-compatible gateway (`reasoning=low`):

1. **Daemon cold startup (release binary):**
   - Empty state dir → TCP bind: **3.52–3.98 ms** (median **3.56 ms**).
   - Heavy state dir (10 remote HTTPS servers, 150 cached tools): **4.92–5.57 ms** to bind; stdin-EOF clean shutdown: **1.27–1.31 ms**.
2. **Schema catalog footprint (199 live tools):**
   - Raw full MCP catalog: **268,119 B (~67,029 tokens)**.
   - 1 server Progressive + 4 servers Full (46 tools): **65,139 B (~16,284 tokens, -75.7%)**.
   - **All 5 servers Progressive (15 meta-tools: `find_tools` + `read_tool` + `run_tool`):** **11,055 B (~2,763 tokens, -95.9%)**.
   - **Loom Dynamic CLI (`loom skill`):** **1,009 B (~253 tokens, -99.6%)**.
3. **End-to-end Codex + DeepSeek read-only tasks:**
   - **Before `read_tool` split (default `approval: never`, no bypass):** MCP calls to `run_tool` and unannotated `dbhub__search_api` failed immediately (`MCP tool call requires approval`).
   - **After `read_tool` split + `readOnlyHint: true` overlay (default `approval: never`, zero bypass):**
     - Heavy 155-tool discovery + read-only list (`find_tools` → `read_tool`): **0 errors**, **41.3 s** (2.1× faster than pre-split 86.2 s).
     - Shared-auth `dbhub` read-only call (`dbhub__read_tool`): **0 errors**, **1 tool call**, **30.2 s** (2.9× faster than pre-split 88.3 s), **69,969 input tokens (-41.6%)**, **303 output tokens (-71%)**, zero browser logins required by Codex.
   - **Dynamic CLI vs pre-split MCP across 3 read-only tasks:** CLI cut total input tokens by **53.4%** (uncached input tokens by **81.7%**) and improved tool classification accuracy when querying multi-instance servers.

### Explicit Trade-Offs & Non-Goals

- **No schema rewriting:** Loom intentionally refuses to synthesize nicer flags by mutating upstream `inputSchema`; doing so breaks parity with upstream validation and hides drift.
- **No per-project / per-agent server profiles yet:** One enabled server set serves all local clients. Grouping/profiles can be layered on top of `loom.json` later if needed.
- **OAuth DCR required for browser login:** Remote servers without a Dynamic Client Registration endpoint (e.g., static-client OAuth like Slack or PAT-only servers like GitHub remote) use static `--header` configuration rather than Loom's DCR browser flow.
- **Single-level merge only:** Chained `mergeInto` (`A -> B -> C`) is intentionally disallowed to keep provenance, conflict resolution, and cache invalidation simple and deterministic.
- **In-memory audit & async task state:** Both `AuditLog` (500 entries) and `TaskManager` (256 tasks) are intentionally bounded and ephemeral across daemon restarts to avoid unbounded disk growth.
