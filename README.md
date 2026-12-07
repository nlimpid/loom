# loom

<p align="center"><img src="assets/loom.svg" width="128" alt="loom"></p>

A local MCP proxy. One daemon, one Streamable HTTP endpoint, many backends. When a backend changes a tool's input schema, every connected client is told.

```
agent  ──HTTP──▶  loom :3427/mcp  ──stdio/http──▶  github
                                      ──stdio/http──▶  linear
                                      ──stdio/http──▶  …
```

An agent that takes an MCP server is given one entry, `loom`. Each backend tool is named `<server>__<tool>`. The schema the client sees is the schema the backend listed, not a rewritten one. When that schema changes, loom sends `notifications/tools/list_changed` and the next `tools/list` is the schema a call will be checked against.

This is the part of [magpie](https://github.com/yetone/magpie)'s MCP hub worth keeping on its own: one process in front of every server, a cached `tools/list` that is dropped when the server says `notifications/tools/list_changed`, and `listChanged: true` advertised at `initialize` so a client that only refreshes when the server says it can still does. Magpie does the first in `internal/library/mcp_hub.go` and the last in `internal/claudebridge/mcp.go`. Loom is that, as a Rust daemon, without the rest of magpie.

## Install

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

Adding an HTTP server prints the address of the sign-in page. A server that wants a browser login shows a button there; clicking it opens that server's consent page, and the redirect back writes the token into `loom.json` and into `loom.db` next to it. A running daemon notices the write and sends the token on the next call. `loom status` reads the same database, so the two agree.

`loom mcp` prints:

```json
{
  "mcpServers": {
    "loom": { "type": "http", "url": "http://127.0.0.1:3427/mcp" }
  }
}
```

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
| `loom status` | Where it listens, which servers are on, and whether each is signed in |
| `loom reload` | Ask a running daemon to re-read `loom.json` |

A stdio server is started on the first list or call and stopped after `idleSecs` (600) with nothing in flight. The tools it listed are kept, so a later list does not start it again; the next call does. A server that died is started again on that call.

## Dynamic schemas

`initialize` answers with `capabilities.tools.listChanged: true`.

A backend changes its tools in either of two ways, and both are forwarded:

- It sends `notifications/tools/list_changed`. Loom drops that server's cached list, asks again, and sends the same notification to every client that has initialized. A client holding the SSE stream (`GET /mcp`) receives it as an event. A client that only POSTs learns on its next `tools/list`, which is no longer the cached one.
- It says nothing, but the next `tools/list` differs. The cache is replaced. A call to a tool that was not in the client's last list still resolves: `<server>__<tool>` is enough, so a tool that appeared in the change can be called before the client has listed again.

`tools/call` of an unknown name comes back as an MCP tool error, not a transport error, naming the tool. A backend that cannot be reached is left out of `tools/list`, not failed as a whole.

## What it does not do

- No resources or prompts. `resources/list` and `prompts/list` answer empty.
- No login for a server that will not register an unknown client. GitHub's remote server is one of those: it needs a personal access token in `--header`. A server that does register one, as Linear does, is signed in from the page at `/`: the button opens that server's own consent page, and the callback writes the token. A refresh token from that login is exchanged when the access token is inside its last minute, and once after a 401, so the browser step is not repeated for every expiry. The page and `loom status` show when the access token expires.
- HTTPS backends are spoken. `loom server add-url` takes an `https://` URL.
- One set of servers for every client. Magpie's per-agent ticks and per-project sets are not here.

## Layout

| | |
| --- | --- |
| `src/server.rs` | Streamable HTTP at `/mcp`, and the stdio adapter |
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

`tests/schema_change.rs` starts a backend that grows a tool's `inputSchema` and sends `notifications/tools/list_changed`. The pool's notice carries the grown schema, and the next `tools/list` is that schema, not the one from before the call. `tests/http_roundtrip.rs` does `initialize`, `tools/list` and `tools/call` over HTTP. Both of those backends are a Python script in the test, which is enough to pin the protocol but not a server anyone else runs.

`tests/everything_server.rs` is the check against a server other people run: [`@modelcontextprotocol/server-everything`](https://github.com/modelcontextprotocol/servers/tree/main/src/everything), the reference server the MCP project publishes, at `2.4.1`. It needs no token. The test lists its tools as `everything__echo`, calls `echo`, and waits for the `notifications/tools/list_changed` that its `trigger-list-changed` tool sends. It is skipped unless the package is installed, so a checkout with no Node still passes `cargo test`:

```sh
npm install -g @modelcontextprotocol/server-everything@2.4.1
cargo test --test everything_server
```

`LOOM_EVERYTHING` points at `dist/index.js` of a copy that is not on the global npm root.

`tests/auth.rs` covers the ways a server that wants a token takes one. GitHub's remote server (`api.githubcopilot.com/mcp/`) and Linear's (`mcp.linear.app/mcp`) both want `Authorization: Bearer`, and each answers a missing token with a different 401 from a rejected one. Sentry's remote server takes an upstream token as `Authorization: Sentry-Bearer` and rejects a bad one inside `whoami`, after listing. DomainTools takes the key in `X-Api-Key` and names that header when it is wrong. A stdio server gets its token from the environment loom was configured with, which `tests/gated.mjs` checks by refusing any other value. These hit the public servers, so they need a network; none of them needs an account.

## License

[MIT](LICENSE)
