# loom

MCP for the command line. Add a server once. Each tool it lists becomes a command, and a change to that tool's schema is already in effect the next time the command runs.

```
agent  ──HTTP──▶  loom :3427/mcp  ──stdio/http──▶  github
                                      ──stdio/http──▶  linear
                                      ──stdio/http──▶  …
```

An agent that takes an MCP server is given one entry, `loom`. Each backend tool is named `<server>__<tool>`. The schema the client sees is the schema the backend listed, not a rewritten one. When that schema changes, loom sends `notifications/tools/list_changed` and the next `tools/list` is the schema a call will be checked against.

This is the part of [magpie](https://github.com/yetone/magpie)'s MCP hub worth keeping on its own: one process in front of every server, a cached `tools/list` that is dropped when the server says `notifications/tools/list_changed`, and `listChanged: true` advertised at `initialize` so a client that only refreshes when the server says it can still does. Magpie does the first in `internal/library/mcp_hub.go` and the last in `internal/claudebridge/mcp.go`. Loom is that, as a Rust daemon, without the rest of magpie.

## Install

On a Mac:

```sh
curl -fsSL https://raw.githubusercontent.com/nlimpid/loom/main/install.sh | sh
```

That puts `loom.app` in `/Applications` (or `~/Applications`) and copies the daemon to `~/.local/bin/loom`. The command is the daemon, not the window. Running it again reads `latest.json` from the newest GitHub release, checks the archive's SHA-256, and replaces the app when the version there is newer. The app does the same check when it opens, and from Check for Updates in the menu.

`LOOM_VERSION=0.0.1`, or `--version 0.0.1`, installs that release. `--check` says whether a newer one is out and installs nothing.

From a checkout, the daemon alone:

```sh
cargo install --path .
```

Rust 1.80 or newer.

## Use

```sh
loom server add github -- npx -y @modelcontextprotocol/server-github
loom server add-url docs https://example.test/mcp --about "project docs"
loom serve
loom mcp          # the JSON entry an agent pastes into its config
```

`loom mcp` prints:

```json
{
  "mcpServers": {
    "loom": { "type": "http", "url": "http://127.0.0.1:3427/mcp" }
  }
}
```

A tool is also a command. `loom call` asks the running daemon for the schema it has now, checks the flags against that schema, and only then calls. A flag the schema no longer has is refused by name. A flag the schema just gained is accepted, with no new binary and no reinstall. `loom call github create-issue --help` prints that schema.

```sh
loom call github create-issue --title "the build fails"
loom install          # one shim per tool, in ~/.config/loom/bin
```

`loom install` writes shims that exec `loom call`. A shim carries no schema, so a stale one still works. Run it again after adding a server. A schema change does not need it.

`loom serve --stdio` speaks the same protocol on stdin and stdout, for an agent that only spawns a command. `loom serve --lan` listens on `0.0.0.0`.

Servers live in `~/.config/loom/loom.json` (`$LOOM_HOME` or `$XDG_CONFIG_HOME/loom` override it). `loom server add` writes that file. A running daemon notices the write and reloads; a server whose command, args, env or URL changed is stopped and started again on the next call. `loom reload` rewrites the file in place, which is the same signal.

| Command | What it does |
| --- | --- |
| `loom serve [--addr host:port] [--lan] [--stdio]` | Run the daemon |
| `loom server add <name> -- <command> [args…]` | Add a stdio server. `--env KEY=VALUE`, `--cwd`, `--about` |
| `loom server add-url <name> <url>` | Add a Streamable HTTP server. `--transport sse` for the older transport. `--header 'Name: Value'` |
| `loom server list` | Show configured servers |
| `loom server remove <name>` | Remove one |
| `loom server enable\|disable <name>` | Leave it configured but stop serving it |
| `loom mcp [--format url]` | Print the entry, or just the URL |
| `loom status` | Where it listens and which servers are on |
| `loom reload` | Ask a running daemon to re-read `loom.json` |
| `loom call <server> <tool> [--flag value]…` | Run a tool by the schema the daemon has now |
| `loom install [--bin dir]` | Write one shim per tool. A schema change needs no reinstall |

A stdio server is started on the first list or call and stopped after `idleSecs` (600) with nothing in flight. The tools it listed are kept, so a later list does not start it again; the next call does. A server that died is started again on that call.

## Dynamic schemas

`initialize` answers with `capabilities.tools.listChanged: true`.

A backend changes its tools in either of two ways, and both are forwarded:

- It sends `notifications/tools/list_changed`. Loom drops that server's cached list, asks again, and sends the same notification to every client that has initialized. A client holding the SSE stream (`GET /mcp`) receives it as an event. A client that only POSTs learns on its next `tools/list`, which is no longer the cached one.
- It says nothing, but the next `tools/list` differs. The cache is replaced. A call to a tool that was not in the client's last list still resolves: `<server>__<tool>` is enough, so a tool that appeared in the change can be called before the client has listed again.

`tools/call` of an unknown name comes back as an MCP tool error, not a transport error, naming the tool. A backend that cannot be reached is left out of `tools/list`, not failed as a whole.

## What it does not do

- No resources or prompts. `resources/list` and `prompts/list` answer empty.
- No OAuth. An HTTP backend takes the headers you set with `--header`.
- No HTTPS to a backend. Put TLS in front of loom, or point it at `http://`.
- One set of servers for every client. Magpie's per-agent ticks and per-project sets are not here.

## The Mac app

`macos/` is a [Native Shell](https://nsh.dev) window. Opening the app starts the daemon it shipped, unless one is already answering on port 3427, and then talks to that daemon's control API. The window does not speak MCP. A tool row shows the command it became: `loom call github create-issue`.

The packaged app checks `nsh.json`'s updater, `nlimpid/loom`, for `latest.json` on the newest GitHub release. A newer version is downloaded, checked, and replaces the app. That is the same file `install.sh` reads, so an update from the menu and an update from the script install the same bytes. A release is an archive named `loom-<version>-<os>-<arch>.tar.gz` (a `.zip` on Windows), plus `latest.json` written by `nsh update-manifest`. v0.0.1 was published before that, as `loom-0.0.1-macos.zip`; the script still installs it, and the next release is the first the app can replace itself with.

```sh
loom serve
cd macos && nsh run --target macos
```

The window is one list, in the shape of magpie's Library page: a row per server, a mark that is filled when the server is on and hollow when it is off, and the address of the proxy in the header. Opening a row shows the command and the tools the daemon is serving, each named `<server>__<tool>` with the description the backend gave. Add server writes `loom.json` through `POST /api/servers`, and the daemon applies it at once.

The control API, on the same port as `/mcp`:

| | |
| --- | --- |
| `GET /api/status` | Whether the daemon is up, where it listens, the MCP URL |
| `GET /api/servers` | The configured servers. Header values are not returned |
| `POST /api/servers` | Add or replace one |
| `POST /api/servers/<name>/enabled` | `{"enabled": true}` |
| `DELETE /api/servers/<name>` | Remove one |
| `GET /api/tools` | The tools being served, as a client would list them |

## Layout

| | |
| --- | --- |
| `src/server.rs` | Streamable HTTP at `/mcp`, the control API, and the stdio adapter |
| `src/control.rs` | The routes the Mac app calls |
| `macos/` | The Native Shell window |
| `src/pool.rs` | One connection per server, the cache, the schema bus |
| `src/backend.rs` | stdio, Streamable HTTP, and SSE |
| `src/names.rs` | `<server>__<tool>`, the same rule magpie's hub uses |
| `src/protocol.rs` | JSON-RPC and the MCP messages loom speaks |
| `src/config.rs` | `loom.json` |
| `src/cli.rs`, `src/main.rs` | The command |

## Tests

```sh
cargo test
```

`tests/schema_change.rs` starts a backend that grows a tool's `inputSchema` and sends `notifications/tools/list_changed`. The pool's notice carries the grown schema, and the next `tools/list` is that schema, not the one from before the call. `tests/http_roundtrip.rs` does `initialize`, `tools/list` and `tools/call` over HTTP.

## License

[MIT](LICENSE)
