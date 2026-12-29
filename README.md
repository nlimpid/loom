# loom

<p align="center"><img src="macos/assets/icon.png" width="128" alt="loom"></p>

A local MCP proxy, protocol enhancement layer, and Agent-First dynamic CLI—managed by a quiet Magpie-style macOS app (`nsh.dev`).

One daemon, one Streamable HTTP endpoint (`/mcp`), many backends (`stdio`, `http`, `sse`, and `loom-provider/v1` external CLIs). When a backend changes a tool's schema, every connected MCP client and every CLI invocation sees the change immediately—zero rebuilds, zero stale flags.

```text
MCP clients (Codex / Claude / Cursor) ──HTTP──▶  loom :3427/mcp  ──stdio/http/sse──▶  deploy-hub (155 tools)
AI agents / terminal (`loom ...`)     ──API───▶  Loom.app daemon ──http + OAuth────▶  dbhub* (shared login)
Loom.app (macOS nsh.dev TSX)          ──API───▶  (/api/*)        ──cli (mergeInto)─▶  ops-cli (loom-provider/v1)
```

For full architectural rationale, invariants, Control API contracts, and real-world benchmark data, see **[docs/design.md](docs/design.md)** and **[docs/provider-v1.md](docs/provider-v1.md)**.

---

## Core Capabilities

1. **Dual-Era MCP Proxy (`/mcp` + `--stdio`)**
   - Negotiates MCP `2024-11-05` through `2026-07-28` (`server/discover`, `MCP-Protocol-Version`, `Mcp-Method`/`Mcp-Name`, `_meta` version headers, `ttlMs`/`cacheScope`, `Last-Event-ID` resumable SSE).
   - Proxies `tools/*` (with pagination), `resources/*`, `prompts/*`, `completion/complete`, and `notifications/cancelled`.
   - Forwards `inputSchema` verbatim—never rewrites an upstream schema—and propagates `notifications/tools/list_changed` + `_meta["loom/schema"]` diffs on schema changes.
2. **Protocol Enhancements, Heavyweight Shaping & Capability Merge**
   - **Enhancement pipeline:** per-tool enable/disable, aliases, `title`/`description`/`ToolAnnotations`/`icons` overlays, `structuredContent` ↔ text normalization (honoring `isError: true` exemption), opt-in background schema polling (`pollSecs`), destructive confirmation guards (`guardDestructive` / `requireConfirm`), read-only TTL caching, safe idempotent retries, concurrency/RPM limits, proxy-synthesized **Async Tasks** (`tasks/get|result|list|cancel`), and a 500-entry secret-redacted audit ring buffer.
   - **Centralized Single-Login OAuth 2.1 Broker:** RFC 9728 `WWW-Authenticate` + OIDC fallback discovery, DCR + PKCE `S256` + RFC 8707 resource indicators, private `0600` SQLite token store (`loom.db`), and proactive refresh—sign in once in Loom, shared across all agents and CLI.
   - **Heavyweight MCP Shaping:** `includeTools`/`excludeTools` globs, `defaultArgs`/`fixedArgs` presets, and **`catalogMode: "progressive"`** collapsing massive servers into 3 compact meta-tools (`<server>__find_tools`, server-enforced read-only `<server>__read_tool` with `readOnlyHint: true`, and `<server>__run_tool`)—cutting 199-tool `/mcp` catalogs by **~96%**.
   - **Logical Server Merge & External CLI Provider:** Merge tools from another MCP or any stateless CLI implementing [`loom-provider/v1`](docs/provider-v1.md) (`transport: "cli"`, tools + manifest discovery for resources/prompts) directly into an existing logical server (`mergeInto: "dbhub"`).
3. **Agent-First Dynamic CLI (`loom`)**
   - Live-schema flag binding (`loom <server> <tool> [flags]` or `loom call ...`) with kebab/snake/camel matching, typo suggestions, removed-flag timestamps, `--dry-run`, `--async`, `--yes`, and `--output text|json|raw`.
   - Progressive discovery & context protection: `loom search`, `loom tools --compact`, `loom describe`, `loom skill` (~250-token guide for `AGENTS.md`/`SKILL.md`), structured self-healing JSON errors with inline compact `schema` + `nextCommand`, and private `0600` spill-to-file truncation (`--max-chars`, default `24000` in `text` mode).
   - Clean thin PATH shims (`shimMode: "server"` by default—one `<server>` command per server; opt into `all` or `off`), live shell completions (`loom completions zsh|bash|fish`), full `resource`/`prompt`/`task` subcommands, and `loom server import claude`.
4. **Application-Owned Lifecycle & Native macOS UI (`macos/`)**
   - Built with `nsh.dev` (native AppKit from TSX) following Magpie's quiet Library surface, indigo accent, and hollow-ring off marks across 4 tabs: **Library**, **Tools & CLI**, **Enhancements**, and **Activity**.
   - `Loom.app` exclusively manages the HTTP daemon lifecycle via a piped `stdin` handle (`LOOM_MANAGED_BY_APP=1`): cold startup binds TCP in ~4–5 ms, and quitting `Loom.app` shuts the daemon down cleanly in ~1–2 ms.

---

## Install & Run

### Build from source (macOS)

Rust `1.88.0` (`rust-toolchain.toml`) builds the daemon/CLI; stable Rust + [`nsh`](https://nsh.dev) builds the macOS app.

```sh
# 1. Build the release daemon/CLI
cargo build --locked --release

# 2. Package and ad-hoc sign Loom.app (bundles the daemon inside the app)
mkdir -p macos/bin && cp target/release/loom macos/bin/loom
(cd macos && RUSTUP_TOOLCHAIN=stable "$HOME/.nsh/bin/nsh" package --target macos --sign -)
rm -f macos/bin/loom

# 3. Install to /Applications and launch (Loom.app installs ~/.local/bin/loom and manages the daemon)
rm -rf /Applications/loom.app && cp -R macos/.nsh/out/loom.app /Applications/loom.app
open /Applications/loom.app
```

> **Note:** On macOS, the local HTTP daemon is managed exclusively by `Loom.app` (running `loom serve` directly in a terminal exits with code `2` and prompts you to open `/Applications/loom.app`). `loom serve --stdio` remains available for stdio-only MCP clients.

---

## Quick Start

```sh
# Import existing servers from Claude Code (e.g. deploy-hub + dbhub*)
loom server import claude --names deploy-hub,dbhub

# Or add servers manually
loom server add github -- npx -y @modelcontextprotocol/server-github
loom server add-url docs https://example.test/mcp --about "Project docs"
loom server add-cli ops-cli --merge-into dbhub -- ops-cli

# Sign in once to OAuth servers (shared across all MCP clients and CLI)
loom server login dbhub
loom auth status

# Shape a heavyweight server for MCP clients
loom server enhance deploy-hub --catalog-mode progressive --guard-destructive true

# Connect an MCP client (Codex, Claude Code, Cursor) to Loom's single endpoint
loom mcp

# Or use Agent-First Dynamic CLI directly
loom skill                                   # ~250-token prompt guide for AGENTS.md
loom search "deploy" --server deploy-hub     # ranked cross-server search
loom describe deploy-hub list-applications   # live schema, annotations, recent diff
loom deploy-hub list-applications --dry-run  # validate flags without calling backend
loom deploy-hub list-applications --limit 5  # live call (auto-spills huge text outputs)

# Optional: put thin per-server shims on PATH (5 server commands, not 199 tool commands)
eval "$(loom shims path)"
loom shims mode server   # server (default) | all | off
```

### CLI Reference

All commands accept global `--home <DIR>` (overrides `$LOOM_HOME` / `~/.config/loom`).

| Command | What it does |
| --- | --- |
| `loom <server> [<tool> [flags…]]` | Direct shorthand for `loom call` |
| `loom call [--dry-run] [--async] [--json OBJ\|@FILE\|-] [--output text\|json\|raw] [--max-chars N] [--no-truncate] [--yes] <server> [<tool> [flags…]]` | Bind flags against the live schema and invoke a tool (or list a server's tools / print `--help`) |
| `loom search [QUERY…] [--server NAME] [--limit 15] [--json]` | Ranked cross-server tool discovery |
| `loom tools [server] [--all] [--compact] [--json]` | List live tools (`--compact` for token-frugal 1-line output) |
| `loom describe <server> <tool> [--json]` | Inspect live flags, annotations, policy, `originSource`, and schema diff |
| `loom inspect <server> [--json]` | Inspect server status, auth, latency/call stats, merges, and enhancements |
| `loom skill [--server NAME] [--json]` | Emit compact ~250-token Markdown skill instructions for coding agents |
| `loom resource list\|templates\|read <uri>` | List or read aggregated MCP resources |
| `loom prompt list\|get <server> <name>` | List or render aggregated MCP prompts |
| `loom task list\|get\|wait\|cancel <id>` | Manage proxy-synthesized async tool tasks |
| `loom logs [--server NAME] [--limit 50] [--json]` | Read redacted daemon audit/trace ring buffer |
| `loom server list\|add\|add-url\|add-cli\|merge\|unmerge\|login\|logout\|enable\|disable\|remove\|enhance\|import` | Manage backends, merges, shared OAuth login, shaping, and Claude Code import |
| `loom tool enable\|disable\|policy <server> <tool>` | Configure per-tool overlays, annotations, aliases, guards, and default/fixed args |
| `loom auth status [--json]` | Show centralized OAuth/credential state across servers |
| `loom shims list\|path\|sync\|mode <server\|all\|off>\|clean` | Manage daemon-owned thin PATH shims |
| `loom completions zsh\|bash\|fish` | Output live-querying shell completion script (`loom __complete`) |
| `loom mcp [--format url] [--lan]` | Print MCP client config snippet or URL |
| `loom status` / `loom reload` | Show daemon/server status or trigger `loom.json` reload |
| `loom serve --stdio` | Run MCP over stdin/stdout (HTTP daemon is managed by `Loom.app`) |

**Exit codes (`loom call` / direct calls):** `0` succeeded, `1` tool returned `isError: true`, `2` refused (invalid flags, confirmation guard, unknown command), `3` `Loom.app` daemon or upstream backend unreachable.

---

## Security

- `/mcp` rejects non-loopback `Origin` (`403`), non-loopback `Host` on loopback binds (`403`, unless matching `PUBLIC_URL`), and non-`application/json` POSTs (`415`). Non-loopback (`--lan`) requires `Authorization: Bearer <token>`.
- `/api/*` always requires `Authorization: Bearer <token>` (`<state_dir>/token`, `0600`).
- Browser sign-in pages (`/` and `/login/<name>`) answer loopback peers only (`403` from remote peers), or require the daemon token (`HttpOnly; SameSite=Strict` cookie) behind `PUBLIC_URL`.
- `loom.json`, `token`, `loom.db`, and spilled outputs in `<state_dir>/outputs/` are written with mode `0600` (directory `0700`); sensitive keys are recursively redacted in audit traces.

---

## Layout

| Path | Responsibility |
| --- | --- |
| `src/server.rs` | Dual-era `/mcp` Streamable HTTP, `EventStore` resumable SSE, progressive meta-tools, stdio gateway, lazy `LoginFlow`, HTTP guards |
| `src/pool.rs` | Lazy connection pool, logical server `mergeInto`, revalidation, schema bus, resources/prompts/completions routing |
| `src/enhance.rs` | Composable enhancement pipeline (globs, overlays, guards, read-only cache, idempotent retries, RPM/concurrency limits, structured output) |
| `src/tasks.rs` | Proxy-synthesized MCP async task manager (`tasks/get|result|list|cancel`) |
| `src/audit.rs` | 500-entry redacted audit ring buffer and monotonic `eventSeq` |
| `src/cli_provider.rs` | Stateless `loom-provider/v1` external CLI provider backend (`transport: "cli"`) |
| `src/backend.rs` | `stdio`, Streamable HTTP (`GET` SSE + concurrent POST), and legacy `sse` clients |
| `src/control.rs` | Full `/api/*` Control API for CLI and `Loom.app` |
| `src/commands.rs` | Live-schema flag binding, `compact_schema`, help/describe/output formatting |
| `src/shims.rs` | Daemon-managed `# loom-managed-shim` thin wrappers (`server` / `all` / `off`) |
| `src/config.rs` | `loom.json` schema, merge cycle validation, `state_dir`, `token`, `listen` |
| `src/auth.rs`, `src/store.rs`, `src/login_page.rs` | OAuth 2.1 RFC 9728 + OIDC discovery, DCR/PKCE, SQLite token store, proactive refresh, sign-in pages |
| `src/protocol.rs`, `src/names.rs`, `src/saved.rs`, `src/schema_diff.rs` | JSON-RPC/MCP protocol types, `<server>__<tool>` naming, disk schema persistence, schema diffing |
| `src/cli.rs`, `src/cli_output.rs`, `src/main.rs` | `loom` CLI subcommands, spill-to-file context protection, dynamic completions, Claude Code importer |
| `macos/` | Native macOS `nsh.dev` TSX UI (`Library`, `Tools & CLI`, `Enhancements`, `Activity`), `loom-native` Rust bridge, and app icon |
| `docs/design.md`, `docs/provider-v1.md` | Full architecture specification and `loom-provider/v1` external CLI provider contract |

---

## Development & Tests

```sh
# Format (rustfmt.toml uses nightly options) & lint
cargo +nightly fmt --all -- --check --config-path rustfmt.toml
cargo clippy --locked --all-targets -- -D warnings

# Run all offline Rust unit & integration test suites (requires python3 on PATH)
cargo test --locked -- --skip github_ --skip linear_ --skip sentry_ --skip domaintools_

# Optional live-network OAuth/token integration suite (`tests/auth.rs`)
cargo test --locked --test auth

# Type-check macOS nsh.dev TSX app & loom-native crate
(cd macos && RUSTUP_TOOLCHAIN=stable "$HOME/.nsh/bin/nsh" check .)
RUSTUP_TOOLCHAIN=stable cargo test --manifest-path macos/ext/loom-native/Cargo.toml
```

Key integration suites under `tests/`: `proxy_v2.rs` (dual-era `/mcp`, resumable SSE, resources/prompts/completions, async tasks), `enhancements.rs` (middleware pipeline, guards, cache, retries, structured output), `composition.rs` (`loom-provider/v1`, `mergeInto`, globs, arg presets, progressive `find_tools`/`read_tool`/`run_tool`), `agent_api.rs` (search, dry-run, self-healing errors, skill, primitives), `dynamic_cli.rs` (live-schema CLI, shims, spill-to-file, Claude import, App-only daemon guard, stdin-EOF shutdown), `schema_change.rs`, `freshness.rs`, `window_api.rs`, `call_api.rs`, `http_guard.rs`, `http_roundtrip.rs`, `refresh.rs`, `session_expiry.rs`, `private_files.rs`, and optional `everything_server.rs` / live-network `auth.rs`.

## License

[MIT](LICENSE)
