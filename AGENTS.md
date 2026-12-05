# loom

A local MCP proxy. The daemon in `src/` is the engine. The Mac app in `macos/` is a Native Shell window that talks to the daemon's control API. The window never starts the process and never speaks MCP itself.

## What to keep

- One Streamable HTTP endpoint, `/mcp`, in front of every enabled server. Tools are named `<server>__<tool>`.
- A backend's `inputSchema` is forwarded as the backend listed it. A `notifications/tools/list_changed` drops that server's cache and is sent to every connected client. The next `tools/list` is the schema a call is checked against.
- `loom.json` is the source of truth. The CLI and the window both write it. The daemon reloads when the file changes, and the control API applies the new config itself so the window does not wait on the watcher.

## Rust

Follow [fast/rust-style](https://github.com/fast/rust-style). `rustfmt.toml` is that guide's formatting. In particular:

- Module headers are `//!`, then `use` imports, then items. Import intra-crate items with `use crate::...`. Do not spell `crate::` inline.
- Three visibility tiers: private, `pub`, `pub(crate)`. No `pub(super)`.
- `Result` for a failure a caller can handle. `Option` for absence. Do not widen a signature to `Result` for a bug.
- Document the caller's contract, not the lock. A test guards a behavior a caller relies on.

## The window

The look is magpie's Library page: one quiet surface, a list of rows, an indigo accent, system text. Do not invent a second palette. State that is off is a hollow mark, not only a dimmer color.
