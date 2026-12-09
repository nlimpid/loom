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

Rust 1.88 or newer. `rust-toolchain.toml` pins 1.88, so rustup fetches it in this checkout.

## Use

```sh
loom server add github -- npx -y @modelcontextprotocol/server-github
loom server add-url docs https://example.test/mcp --about "project docs"
loom serve
loom mcp          # the JSON entry an agent pastes into its config
```

Adding an HTTP server prints the address of the sign-in page. Through `PUBLIC_URL` that address carries the daemon's token, because the page refuses a request without it; on this machine the page checks the peer instead, and the token stays out of the terminal. A server that wants a browser login shows a button there. The button opens loom's own page, which shows the authorization server's consent address; opening that and allowing it sends the browser back, and the callback writes the token into `loom.json` and into `loom.db` next to it. A running daemon notices the write and sends the token on the next call. `loom status` reads the same database, so the two agree.

`loom mcp` prints:

```json
{
  "mcpServers": {
    "loom": { "type": "http", "url": "http://127.0.0.1:3427/mcp" }
  }
}
```

`loom serve --stdio` speaks the same protocol on stdin and stdout, for an agent that only spawns a command. `loom serve --lan` listens on `0.0.0.0`.

`/mcp` runs tools, so it only answers local programs. A request whose `Origin` is not loopback gets 403. So does one whose `Host` is not `127.0.0.1`, `localhost` or `[::1]` on the daemon's port, which stops DNS rebinding. The origin in `PUBLIC_URL` passes both checks. A POST that is not `Content-Type: application/json` gets 415. On start the daemon creates `token` next to `loom.json` (32 random bytes as hex, mode 0600) and keeps it. With `--lan`, or any non-loopback listen address, the Host check is off and every `/mcp` request needs `Authorization: Bearer <token>`. `loom mcp --lan` prints the entry with that header. `/health` is not guarded.

The sign-in pages (`/` and `/login/<name>`) start logins, so they answer this machine only: a request from another address gets 403, even with `--lan`. Otherwise someone on the network could sign a server in with their own account, and your agent would write into it. Behind a portal (`PUBLIC_URL` set) every request arrives from loopback, so the pages require the token instead and answer 401 without it. The address `loom server add-url` and `loom status` print carries it as `?token=`; the page moves it into a cookie and drops it from the address. `/callback` stays open, because it only finishes a login whose random state and PKCE verifier the daemon handed out.

Servers live in `~/.config/loom/loom.json` (`$LOOM_HOME` or `$XDG_CONFIG_HOME/loom` override it). `loom server add` writes that file. A running daemon notices the write and reloads; a server whose command, args, env or URL changed is stopped and started again on the next call. `loom reload` rewrites the file in place, which is the same signal.

| Command | What it does |
| --- | --- |
| `loom serve [--addr host:port] [--lan] [--stdio]` | Run the daemon |
| `loom server add <name> -- <command> [args…]` | Add a stdio server. `--env KEY=VALUE`, `--cwd`, `--about` |
| `loom server add-url <name> <url>` | Add a Streamable HTTP server. `--transport sse` for the older transport. `--header 'Name: Value'` |
| `loom server list` | Show configured servers |
| `loom server remove <name>` | Remove one |
| `loom server enable\|disable <name>` | Leave it configured but stop serving it |
| `loom mcp [--format url] [--lan]` | Print the entry, or just the URL. `--lan` adds the bearer header a `--lan` daemon requires |
| `loom status` | Where it listens, which servers are on, and whether each is signed in |
| `loom reload` | Ask a running daemon to re-read `loom.json` |

An HTTP server's URL can be `http://` or `https://`; both go through reqwest on rustls, so no system OpenSSL is needed, and `--header` values are sent on every request. That holds for `--transport sse` too.

A stdio server is started on the first list or call and stopped after `idleSecs` (600) with nothing in flight. The tools it listed are kept, so a later list does not start it again; the next call does. A server whose process exits is dropped at once and started again on the next call, which lists it first. A server whose list failed is left out of `tools/list` for `retrySecs` (15) instead of being dialed for every list; a call still tries it.

## Dynamic schemas

`initialize` answers with `capabilities.tools.listChanged: true`.

A backend changes its tools in either of two ways, and both are forwarded:

- It sends `notifications/tools/list_changed`. A stdio server writes it on stdout. A Streamable HTTP server can put it in a POST reply or on its own event stream: after `initialize` loom holds a `GET` on the server's URL open for that stream, reopens it when the server closes it, and stops asking if the server answers 405. An SSE server sends it on the stream loom already reads; when that stream ends, the connection is dropped like a stdio server whose process exited. Loom marks that server's cached list stale, asks again, and sends the same notification to every session. Lists and calls that arrive meanwhile wait for that answer. A client holding the SSE stream (`GET /mcp`) receives it as an event. A client that only POSTs learns on its next `tools/list`.
- It says nothing, but the next `tools/list` differs. Loom finds out because it asks again: a call made against a list older than `revalidateSecs` (30) is answered from that list and re-lists behind it, and the first call after a server restarts lists the new process before the call reaches it. A list that differs replaces the cache, the old one is kept as the previous list, and every client is told, the same as for the notification. A call to a tool that was not in the client's last list still resolves: `<server>__<tool>` is enough, so a tool that appeared in the change can be called before the client has listed again.

Re-listing is driven by calls, never by a timer, so a stopped server is not woken to be polled. A `tools/list` from a client answers from the cache whenever there is one. Two callers that need the same re-list share it.

A change is a change in a tool's name, description, `inputSchema` or `outputSchema`. Each tool's key is a SHA-256 of those, with object keys sorted, and a server's fingerprint is a hash of its sorted tool keys, so key order and list order are not changes.

When a backend rejects a call (JSON-RPC `-32602` or `-32601`, or a result with `isError: true`) and the list loom held was not just asked for, loom lists once more. If the tool's key moved, the result carries `_meta["loom/schema"]`: the top-level properties the change `added`, `removed` and `retyped`, the ones it made required (`requiredAdded`) or optional (`requiredRemoved`), whether the tool is still `listed`, and when loom saw the change (`changedAt`, Unix seconds). The call is not sent again. A 401 that says the token expired is the same rule: the token is refreshed, and the call is not sent again.

`tools/call` of an unknown name comes back as an MCP tool error, not a transport error, naming the tool. A backend that cannot be reached is left out of `tools/list`, not failed as a whole. Servers are listed at the same time, so one slow server does not hold the others.

Each server's last list, and the previous list with when it changed, is saved to `schemas/<server>.json` in the state directory. A restarted daemon answers `tools/list` from those files without starting any server. The first call to a server lists it again before the call is sent; when the list differs from the saved one, clients are told, the same as for any other change. A file saved for a different command or URL under the same name is ignored. Removing a server, or pointing its name at another command or URL, deletes its file; disabling it does not. Files for names no longer in `loom.json` are deleted when the daemon starts.

### From the command line

`loom call [--json OBJ|@FILE|-] [--output text|json] <server> <tool> [flags]` is one `POST /api/call` to the running daemon. The daemon reads the flags against that server's schema as it is now, so the flags a tool takes are the ones it lists today. Only the named server is started or listed. `loom call <server> <tool> --help` prints the schema as flags.

- Names are matched in kebab case: `create_issue`, `create-issue` and `createIssue` are one name, and an exact match wins. Two listed names that fold together are refused as ambiguous, naming both.
- A boolean flag is `--x` or `--x=false`, and `--no-x` when the schema has no `no-x`. A string takes the next word as typed, even `-5` or `0123`. An integer keeps every digit. Repeating an array flag appends, including one whose items are objects. Anything else is read as JSON, or sent as a string.
- `--json` is the base the flags are laid over. After the tool name, `--json`, `--output` and `--help` are loom's only when the schema has no property of that name.
- A call is made against the cached list. A refusal (unknown tool, unknown flag, missing or bad value) is made only after listing that server again, so a flag the backend added without saying so is accepted. An unknown flag is refused only when the schema closes its properties; with `additionalProperties: true` or a top-level `anyOf`, `oneOf`, `allOf` or `$ref`, it is sent and the backend decides.
- An unknown flag says why. A flag that was in the list before the server's last change says when it went: `--limit was removed from the schema at 14:02 UTC`, with `removed: true` in the 422. Otherwise a flag close to a current one gets `did you mean --limit` and `suggest`, and anything else gets the tool's flags. `--help` marks each flag that change added, `new since 14:02 UTC`.
- A tool call is never resent. A 401 whose challenge says the token expired is refreshed, and that call still comes back as the refusal: the tool may already have run, so it is not sent a second time. The next call dials with the new bearer. A `tools/list` is not a call and is asked again after that refresh.
- `--output text` prints each text item, a one-line note for any other item, and `structuredContent` when there is no text. A tool error goes to stderr. `--output json` prints the raw result.
- Exit codes: 0 done, 1 the tool reported an error, 2 refused, 3 the daemon or the backend could not be reached.
- The route needs `Authorization: Bearer` with the token the daemon writes to `token` in the state directory (mode 0600). `loom call` reads it from there.

## What it does not do

- No resources or prompts. `resources/list` and `prompts/list` answer empty.
- No login for a server that will not register an unknown client. GitHub's remote server is one of those: it needs a personal access token in `--header`. A server that does register one, as Linear does, is signed in from the page at `/`: the button opens loom's page, which shows that server's consent address, and the callback writes the token. A refresh token from that login is exchanged when the access token is inside its last minute, and once after a 401, so the browser step is not repeated for every expiry. The page and `loom status` show when the access token expires.
- One set of servers for every client. Magpie's per-agent ticks and per-project sets are not here.

## Layout

| | |
| --- | --- |
| `src/server.rs` | Streamable HTTP at `/mcp`, and the stdio adapter |
| `src/pool.rs` | One connection per server, the cache, the schema bus |
| `src/saved.rs` | Each server's last tool list, on disk |
| `src/backend.rs` | stdio, Streamable HTTP, and SSE |
| `src/schema_diff.rs` | What changed between two `inputSchema`s, and the wording for an argument a tool does not take |
| `src/names.rs` | `<server>__<tool>`, the same rule magpie's hub uses |
| `src/protocol.rs` | JSON-RPC and the MCP messages loom speaks |
| `src/commands.rs` | Flags bound to a live schema, and help from it |
| `src/control.rs` | `POST /api/call`, the route `loom call` uses |
| `src/config.rs` | `loom.json`, the state directory, the daemon token |
| `src/auth.rs` | The browser login: register, consent, the code exchange, refresh |
| `src/login_page.rs` | The sign-in pages |
| `src/store.rs` | The login database |
| `src/lib.rs` | The engine the daemon and the tests share |
| `src/cli.rs`, `src/main.rs` | The command |
| `macos/` | The window. It talks to the daemon's control API and starts nothing the daemon has not generated |

## Tests

```sh
cargo test
```

The stand-ins are Python, so `python3` has to be on `PATH`. A checkout without it fails the tests that start one, not the ones that speak HTTP themselves.

`tests/schema_change.rs` starts a backend that grows a tool's `inputSchema` and sends `notifications/tools/list_changed`. The pool's notice carries the grown schema, and the next `tools/list` is that schema, not the one from before the call. The same file runs a Streamable HTTP backend that sends the notification only on its `GET` stream, never in a POST reply, so it reaches the pool only through the stream loom holds open. `tests/freshness.rs` covers when the cache is trusted: a silent change is found after `revalidateSecs`, a list does not start a stopped server, a crashed backend is started and listed again on the next call, a failing server is not dialed again within `retrySecs`, concurrent calls share one re-list, and a rejected call carries the schema change. `tests/http_roundtrip.rs` does `initialize`, `tools/list` and `tools/call` over HTTP. Those backends are each a Python script in the test, which is enough to pin the protocol but not a server anyone else runs.

`tests/everything_server.rs` is the check against a server other people run: [`@modelcontextprotocol/server-everything`](https://github.com/modelcontextprotocol/servers/tree/main/src/everything), the reference server the MCP project publishes, at `2.4.1`. It needs no token. The test lists its tools as `everything__echo`, calls `echo`, and waits for the `notifications/tools/list_changed` that its `trigger-list-changed` tool sends. It is skipped unless the package is installed, so a checkout with no Node still passes `cargo test`:

```sh
npm install -g @modelcontextprotocol/server-everything@2.4.1
cargo test --test everything_server
```

`LOOM_EVERYTHING` points at `dist/index.js` of a copy that is not on the global npm root.

`tests/broken_config.rs` is a `loom.json` that will not parse: `loom server add` fails and the file is unchanged. `tests/login_begin.rs` is the browser step after `add-url`, through to the consent address. `tests/window_api.rs` is the window's routes, including a server it added showing on the sign-in page and leaving when it is removed. `tests/bound_addr.rs` is `loom serve --addr` writing the address it bound, and `loom mcp` printing that instead of the port in the file. `tests/session_expiry.rs` drops a session that went quiet and keeps one that kept listing. `tests/refresh.rs` refreshes a rejected token and does not send the tool call a second time. `tests/refresh_keeps_list.rs` keeps a server's tool list across that refresh. `tests/call_api.rs`, `tests/http_calls.rs`, `tests/http_guard.rs`, `tests/proxy.rs`, `tests/router_suffix.rs`, `tests/persisted_lists.rs`, `tests/malformed_tool.rs`, `tests/sign_in_guard.rs` and `tests/private_files.rs` cover the call route, concurrent HTTP calls, who may reach `/mcp`, the proxy, suffixed tool names, lists kept across a restart, a tool with no name, who may open the sign-in pages, and the mode of the files that hold tokens.

`tests/auth.rs` covers the ways a server that wants a token takes one. GitHub's remote server (`api.githubcopilot.com/mcp/`) and Linear's (`mcp.linear.app/mcp`) both want `Authorization: Bearer`, and each answers a missing token with a different 401 from a rejected one. Sentry's remote server takes an upstream token as `Authorization: Sentry-Bearer` and rejects a bad one inside `whoami`, after listing. DomainTools takes the key in `X-Api-Key` and names that header when it is wrong. A stdio server gets its token from the environment loom was configured with, which `tests/gated.mjs` checks by refusing any other value. These hit the public servers, so they need a network; none of them needs an account.

## License

[MIT](LICENSE)
