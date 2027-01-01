# loom

The purpose is MCP for the command line. A person adds a server once. Every tool that server lists becomes a command, and a later change to that tool's schema is already in effect the next time the command runs. Nobody rebuilds, reinstalls, or edits a flag by hand.

The soul of the project is that last step, and it is automatic. MCP only says that the list changed: `notifications/tools/list_changed` carries no diff, and a tool can gain or lose a field while keeping its name. A CLI compiled from an old schema cannot notice. So the command is a thin entry that asks the daemon what the schema is now, checks the flags against that, and only then calls. The daemon is the only place that watches the backends and the only writer of the command surface. The Mac window adds a server and shows what the daemon generated. It is not a second source of commands.

## What that requires

- One Streamable HTTP endpoint, `/mcp`, in front of every enabled server. Tools are named `<server>__<tool>`. That name is how a command finds its tool.
- A backend's `inputSchema` is forwarded as the backend listed it. Loom does not rewrite a schema to make a nicer flag. A `notifications/tools/list_changed` drops that server's cache. The next `tools/list` is the schema a call is checked against, for an MCP client and for a CLI invocation alike.
- A command does not trust a generated shim. `loom call` reads the live schema, refuses a flag the schema no longer has, and accepts a flag the schema just gained. Help text is that schema. Regenerating the shim is a convenience, not the check.
- `loom.json` is the source of truth for which servers exist. The CLI and the window both write it. The daemon reloads when the file changes. The command list is derived from the servers' live tools, not stored as a second config the user maintains.

## Rust

Rust is the language for the daemon and the `loom` binary. The work is a long-running process that owns child processes, a file watcher, HTTP, and stdio sessions, and the command a person types cannot depend on a runtime installed beside it. Do not move the daemon to another language without a reason that beats that.

Follow [fast/rust-style](https://github.com/fast/rust-style). `rustfmt.toml` is that guide's formatting. In particular:

- Module headers are `//!`, then `use` imports, then items. Import intra-crate items with `use crate::...`. Do not spell `crate::` inline.
- Three visibility tiers: private, `pub`, `pub(crate)`. No `pub(super)`.
- `Result` for a failure a caller can handle. `Option` for absence. Do not widen a signature to `Result` for a bug.
- Document the caller's contract, not the lock. A test guards a behavior a caller relies on.

## The window

The look is magpie's Library page: one quiet surface, a list of rows, an indigo accent, system text. Do not invent a second palette. State that is off is a hollow mark, not only a dimmer color.

The window talks to the daemon's control API. It does not speak MCP, and it does not invent a command the daemon has not generated.

## Shipping

Push changes directly to `main`. Do not open feature branches or pull requests unless asked. Direct pushes only work when `main` has the same discipline as a PR workflow: full automated validation and a complete audit trail.

### Before pushing

Run the checks CI enforces locally so `main` stays green:

- `cargo +nightly fmt --all -- --check --config-path rustfmt.toml`
- `cargo clippy --locked --all-targets -- -D warnings`
- `cargo test --locked`
- `sh -n install.sh && bash -n .agents/setup .agents/resume`
- When `macos/` changed: `RUSTUP_TOOLCHAIN=stable "$HOME/.nsh/bin/nsh" check .` inside `macos/`

### Commit audit trail

A commit on `main` must carry an audit trail as good as a PR's. The record is not just the diff; it is everything that led up to it:

- Write a clear subject and body explaining *why* the change was made, what broke or what contract changed, and how it was verified.
- Link every agent-produced commit to the thread or session that produced it with a trailer (for Amp, `Amp-Thread-ID: <url>`; for another agent, an equivalent `Session:` or `Thread:` trailer).

### Automated CI and releases

Every change runs through the full validation pipeline in `.github/workflows/ci.yml`:

- **Tests & static checks (`build`)**: pinned Rust toolchain, nightly `rustfmt`, `clippy -D warnings`, and `cargo test --locked`.
- **Infrastructure checks (`infra`)**: shell syntax and permissions (`install.sh`, `.agents/*`), JSON/YAML config validation, and `rust-toolchain.toml` ↔ `Cargo.toml` pin sync.
- **Security checks (`security`)**: RustSec vulnerability audit (`cargo audit` on `Cargo.lock` and `macos/ext/loom-native/Cargo.lock`) and secret scanning (`gitleaks` with `.gitleaks.toml`).
- **macOS build & package (`macos`)**: runs only after `build`, `infra`, and `security` pass; builds the release daemon, runs `nsh check .`, and packages ad-hoc signed `loom.app`.

Bad changes block `main`:

- If any check fails, no version is minted and no release is published.
- Do not stack unrelated work on a red `main`. Fix or revert the failing change first so `main` returns to green.

Once all validation jobs pass on `main`, the `release` job records the path from commit to deployment and automatically publishes a new version:

- Runs on `main` are serialized so releases publish in push order.
- CI mints a UTC time-based SemVer version (`YYYY.MMDD.N`, with no leading zero on `MMDD`, e.g. `2026.405.0`, incrementing `N` from `0` for additional pushes on the same UTC day) and stamps it into the daemon binary, `loom.app`, and `latest.json`.
- CI records a GitHub `release` deployment, attaches SLSA build provenance attestations for the archive and `latest.json`, tags `v<version>` on the validated commit, and publishes the GitHub release with user-facing notes plus an audit & deployment trail linking the commit SHA, compare range, extracted thread/session trailers, CI run, and archive SHA-256.
- Do not manually bump versions in `Cargo.toml`, `Cargo.lock`, or `macos/nsh.json`, and do not push manual `v*` release tags for routine changes.
- Release notes come from `CHANGES.md` when updated since the previous `v*` tag, and otherwise from the commit subjects since that tag. Update `CHANGES.md` in the same commit when a change merits custom release notes.
