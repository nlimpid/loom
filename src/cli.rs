//! The `loom` command.
//!
//! The daemon is the engine. The CLI talks to the running daemon's Control API
//! for live tool discovery, execution, inspection, traces, shims, and shell
//! completion, and writes `loom.json` atomically when configuring servers or
//! offline policies.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;

use anyhow::anyhow;
use anyhow::Context;
use anyhow::Result;
use clap::Args;
use clap::Parser;
use clap::Subcommand;
use loom::commands;
use loom::commands::OutputMode;
use loom::config::CatalogMode;
use loom::config::Config;
use loom::config::ServerConfig;
use loom::config::ShimMode;
use loom::config::Transport;
use loom::config::{self};
use serde_json::Value;

pub const MANAGED_BY_APP_ENV: &str = "LOOM_MANAGED_BY_APP";
pub const MAX_OUTPUT_CHARS_ENV: &str = "LOOM_MAX_OUTPUT_CHARS";

#[derive(Parser)]
#[command(
    name = "loom",
    version,
    about = "MCP proxy daemon. One server in front of many, with live tool schemas."
)]
pub struct Cli {
    /// State directory. Defaults to `$LOOM_HOME` or `~/.config/loom`.
    #[arg(long, global = true)]
    pub home: Option<PathBuf>,

    /// Deprecated compatibility flag; the daemon is managed exclusively by Loom.app.
    #[arg(long, global = true, hide = true)]
    pub no_auto_start: bool,

    #[command(subcommand)]
    pub cmd: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Run the proxy daemon (managed by Loom.app; use `--stdio` for stdio MCP).
    Serve {
        /// Listen address, `host:port`. Overrides loom.json.
        #[arg(long)]
        addr: Option<String>,
        /// Listen on 0.0.0.0 instead of 127.0.0.1.
        #[arg(long)]
        lan: bool,
        /// Speak MCP on stdin/stdout instead of HTTP.
        #[arg(long)]
        stdio: bool,
        /// Internal flag for automated tests to run a standalone HTTP daemon.
        #[arg(long, hide = true)]
        allow_standalone: bool,
    },
    /// Add, remove, list, enable, merge, or enhance servers behind the proxy.
    Server {
        #[command(subcommand)]
        cmd: ServerCmd,
    },
    /// Inspect centralized OAuth and credential status across configured servers.
    Auth {
        #[command(subcommand)]
        cmd: AuthCmd,
    },
    /// Enable, disable, or attach per-tool overlays and guards.
    Tool {
        #[command(subcommand)]
        cmd: ToolCmd,
    },
    /// Print the MCP entry an agent should use.
    Mcp {
        /// `json` (default) or `url`.
        #[arg(long, default_value = "json")]
        format: String,
        /// The daemon runs with `serve --lan`: include its bearer token.
        #[arg(long)]
        lan: bool,
    },
    /// Search live enabled tools across servers by keywords, names, aliases, or flags.
    Search {
        /// Search keywords (omit to list top enabled tools alphabetically).
        #[arg(value_name = "QUERY")]
        query: Vec<String>,
        /// Filter to one server.
        #[arg(long)]
        server: Option<String>,
        /// Maximum matching tools to display (1..=100).
        #[arg(long, default_value_t = 15)]
        limit: usize,
        /// Print raw JSON response.
        #[arg(long)]
        json: bool,
    },
    /// Call one tool: `loom call [--dry-run] [--async] [--json OBJ|@FILE|-] [--output
    /// text|json|raw] [--max-chars N] [--no-truncate] [--yes] <server> [<tool> [flags]]`.
    ///
    /// Omitting `<tool>` prints the live tool list for `<server>`. The daemon
    /// reads flags against the live schema; `loom call <server> <tool> --help`
    /// prints that schema. Exit codes: 0 done, 1 tool error, 2 refused, 3
    /// daemon or backend unreachable.
    #[command(disable_help_flag = true)]
    Call {
        /// The words are read by `loom call` itself, not by clap: after the
        /// tool name, `--json`, `--output` and `--help` belong to the tool
        /// whenever its schema has a property of that name.
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "ARGS"
        )]
        words: Vec<String>,
    },
    /// List live tools across enabled servers.
    Tools {
        /// Filter to one server.
        server: Option<String>,
        /// Include tools disabled by loom policy.
        #[arg(long)]
        all: bool,
        /// Token-compact 1-line-per-tool output without table padding or shims.
        #[arg(long)]
        compact: bool,
        /// Print raw JSON response.
        #[arg(long)]
        json: bool,
    },
    /// Generate a compact ~250-token Markdown skill guide for `AGENTS.md` / `SKILL.md`.
    Skill {
        /// Limit skill summary to one server.
        #[arg(long)]
        server: Option<String>,
        /// Print raw JSON response (`{ markdown, servers, tools, estimatedTokens }`).
        #[arg(long)]
        json: bool,
    },
    /// List, inspect templates, or read MCP resources across enabled servers.
    #[command(visible_alias = "resources")]
    Resource {
        #[command(subcommand)]
        cmd: ResourceCmd,
    },
    /// List or render MCP prompts across enabled servers.
    #[command(visible_alias = "prompts")]
    Prompt {
        #[command(subcommand)]
        cmd: PromptCmd,
    },
    /// Inspect, wait on, or cancel proxy-managed async tool tasks.
    #[command(visible_alias = "tasks")]
    Task {
        #[command(subcommand)]
        cmd: TaskCmd,
    },
    /// Inspect one tool's live schema, annotations, policy, and recent diff.
    Describe {
        server: String,
        tool: String,
        /// Print raw JSON response.
        #[arg(long)]
        json: bool,
    },
    /// Inspect one server's live health, auth, metrics, and enhancements.
    Inspect {
        server: String,
        /// Print raw JSON response.
        #[arg(long)]
        json: bool,
    },
    /// Read recent proxy audit and trace logs from the daemon.
    Logs {
        /// Filter to one server.
        #[arg(long)]
        server: Option<String>,
        /// Maximum entries to show.
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Print raw JSON response.
        #[arg(long)]
        json: bool,
    },
    /// Manage thin executable CLI shims synced by the daemon.
    Shims {
        #[command(subcommand)]
        cmd: ShimsCmd,
    },
    /// Generate dynamic shell completion scripts (`zsh`, `bash`, `fish`).
    Completions {
        /// Target shell: `zsh`, `bash`, or `fish`.
        shell: String,
    },
    /// Dynamic completion helper queried by shell completion scripts.
    #[command(name = "__complete", hide = true)]
    Complete {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        words: Vec<String>,
    },
    /// Ask a running daemon for its status, or read loom.json.
    Status,
    /// Tell a running daemon to reload loom.json.
    Reload,
    /// Direct shorthand for `loom call <server> [<tool> [flags...]]`.
    #[command(external_subcommand)]
    External(Vec<String>),
}

#[derive(Subcommand)]
pub enum ResourceCmd {
    /// List available resources across enabled servers.
    List {
        /// Filter to one server.
        server: Option<String>,
        /// Filter to one server (flag form).
        #[arg(long = "server", value_name = "NAME", conflicts_with = "server")]
        server_opt: Option<String>,
        /// Print raw JSON response.
        #[arg(long)]
        json: bool,
    },
    /// List available resource URI templates across enabled servers.
    Templates {
        /// Filter to one server.
        server: Option<String>,
        /// Filter to one server (flag form).
        #[arg(long = "server", value_name = "NAME", conflicts_with = "server")]
        server_opt: Option<String>,
        /// Print raw JSON response.
        #[arg(long)]
        json: bool,
    },
    /// Read a resource by URI.
    Read {
        uri: String,
        /// Pin the read to a specific server.
        #[arg(long)]
        server: Option<String>,
        /// `text` (default), `json`, or `raw`.
        #[arg(long, default_value = "text")]
        output: String,
        /// Maximum characters before spilling full output to a private file (`0` = unlimited).
        #[arg(long)]
        max_chars: Option<usize>,
        /// Disable output truncation.
        #[arg(long)]
        no_truncate: bool,
    },
}

#[derive(Subcommand)]
pub enum PromptCmd {
    /// List available prompts across enabled servers.
    List {
        /// Filter to one server.
        server: Option<String>,
        /// Filter to one server (flag form).
        #[arg(long = "server", value_name = "NAME", conflicts_with = "server")]
        server_opt: Option<String>,
        /// Print raw JSON response.
        #[arg(long)]
        json: bool,
    },
    /// Render a prompt from a server.
    Get {
        server: String,
        name: String,
        /// Prompt argument, `KEY=VALUE`, repeatable.
        #[arg(long = "arg", value_name = "KEY=VALUE")]
        args: Vec<String>,
        /// Base JSON arguments object, `@file`, or `-` for stdin.
        #[arg(long, value_name = "OBJ|@FILE|-")]
        json_args: Option<String>,
        /// `text` (default), `json`, or `raw`.
        #[arg(long, default_value = "text")]
        output: String,
        /// Maximum characters before spilling full output to a private file (`0` = unlimited).
        #[arg(long)]
        max_chars: Option<usize>,
        /// Disable output truncation.
        #[arg(long)]
        no_truncate: bool,
    },
}

#[derive(Subcommand)]
pub enum TaskCmd {
    /// List proxy-managed async tasks.
    List {
        /// Print raw JSON response.
        #[arg(long)]
        json: bool,
    },
    /// Inspect one async task's status and result (if finished).
    Get {
        id: String,
        /// Print raw JSON response.
        #[arg(long)]
        json: bool,
    },
    /// Wait until an async task completes, fails, is cancelled, or times out.
    Wait {
        id: String,
        /// Maximum seconds to wait (1..=300, default 30).
        #[arg(long, default_value_t = 30)]
        timeout: u64,
        /// `text` (default), `json`, or `raw`.
        #[arg(long, default_value = "text")]
        output: String,
        /// Maximum characters before spilling full output to a private file (`0` = unlimited).
        #[arg(long)]
        max_chars: Option<usize>,
        /// Disable output truncation.
        #[arg(long)]
        no_truncate: bool,
    },
    /// Cancel a running async task and forward `notifications/cancelled` upstream.
    Cancel {
        id: String,
        /// Print raw JSON response.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum ServerCmd {
    /// List configured servers.
    List,
    /// Add a stdio server: `loom server add github -- npx -y @modelcontextprotocol/server-github`.
    Add {
        name: String,
        /// What this server is for, shown to the model.
        #[arg(long)]
        about: Option<String>,
        /// Environment entries, `KEY=VALUE`, repeatable.
        #[arg(long = "env", value_name = "KEY=VALUE")]
        env: Vec<String>,
        /// Working directory for the command.
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Command and arguments, after `--`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Add a Streamable HTTP or SSE server.
    AddUrl {
        name: String,
        url: String,
        /// `http` (default) or `sse`.
        #[arg(long, default_value = "http")]
        transport: String,
        #[arg(long)]
        about: Option<String>,
        /// Header, `Name: Value`, repeatable.
        #[arg(long = "header", value_name = "NAME: VALUE")]
        headers: Vec<String>,
    },
    /// Add an external `loom-provider/v1` CLI provider (`transport: "cli"`).
    AddCli {
        name: String,
        /// Manifest discovery argument (repeatable; defaults to `--loom-manifest`).
        #[arg(long = "manifest-arg", value_name = "ARG")]
        manifest_args: Vec<String>,
        /// Invocation argument before `<tool>` (repeatable; defaults to `--loom-call`).
        #[arg(long = "call-arg", value_name = "ARG")]
        call_args: Vec<String>,
        /// Optional target logical server to merge this provider's tools into.
        #[arg(long)]
        merge_into: Option<String>,
        /// Override same-named tools on the merge target instead of filling gaps only.
        #[arg(long)]
        merge_override: bool,
        /// What this provider is for, shown to the model.
        #[arg(long)]
        about: Option<String>,
        /// Environment entries, `KEY=VALUE`, repeatable.
        #[arg(long = "env", value_name = "KEY=VALUE")]
        env: Vec<String>,
        /// Working directory for the command.
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Command and base arguments, after `--`.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Merge a provider's capabilities into a target logical server namespace.
    Merge {
        provider: String,
        target: String,
        /// Override same-named tools on `target` (default: fill missing tools only).
        #[arg(long = "override")]
        merge_override: bool,
    },
    /// Detach a merged provider back into its own standalone server namespace.
    Unmerge { provider: String },
    /// Sign in once to an OAuth HTTP/SSE server via Loom's centralized auth broker.
    Login {
        name: String,
        /// Print the authorization URL without opening a browser automatically.
        #[arg(long)]
        no_open: bool,
    },
    /// Sign out of a server and clear its stored OAuth credentials.
    Logout { name: String },
    /// Remove a server.
    Remove { name: String },
    /// Enable a server.
    Enable { name: String },
    /// Disable a server without removing it.
    Disable { name: String },
    /// Configure enhancement middleware policies for a server.
    Enhance(ServerEnhanceArgs),
    /// Import MCP server entries from an existing client config.
    Import {
        #[command(subcommand)]
        cmd: ImportSourceCmd,
    },
}

#[derive(Subcommand)]
pub enum ImportSourceCmd {
    /// Import MCP servers from Claude Code (`~/.claude.json`).
    Claude {
        /// Path to Claude Code JSON config (defaults to `~/.claude.json`).
        #[arg(long)]
        path: Option<PathBuf>,
        /// Comma-separated server names or prefixes to import (e.g. `deploy-hub,dbhub`).
        #[arg(long, value_delimiter = ',')]
        names: Vec<String>,
        /// Import all top-level and deduplicated project-scoped servers.
        #[arg(long)]
        all: bool,
        /// Include deduplicated project-scoped `projects.*.mcpServers` entries.
        #[arg(long)]
        include_projects: bool,
        /// Overwrite servers that already exist in `loom.json`.
        #[arg(long)]
        replace: bool,
        /// Show planned changes without modifying `loom.json`.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
pub enum AuthCmd {
    /// Show OAuth / credential status for every configured server.
    Status {
        /// Print raw JSON response.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
pub struct ServerEnhanceArgs {
    pub name: String,
    /// Normalize JSON text <-> structuredContent (`true` or `false`).
    #[arg(long)]
    pub normalize_output: Option<bool>,
    /// Block tools marked `destructiveHint: true` unless `--yes` (`true` or `false`).
    #[arg(long)]
    pub guard_destructive: Option<bool>,
    /// Background schema poll interval in seconds (`0` disables).
    #[arg(long)]
    pub poll_secs: Option<u64>,
    /// Read-only tool response cache TTL in seconds (`0` disables).
    #[arg(long)]
    pub cache_ttl: Option<u64>,
    /// Max automatic retries for read-only/idempotent tools (`0` disables).
    #[arg(long)]
    pub max_retries: Option<u8>,
    /// Max concurrent in-flight calls to this server (`0` disables).
    #[arg(long)]
    pub max_concurrency: Option<usize>,
    /// Max calls per minute to this server (`0` disables).
    #[arg(long)]
    pub rate_limit: Option<u32>,
    /// Per-server timeout in seconds (`0` resets to global `callSecs`).
    #[arg(long)]
    pub call_secs: Option<u64>,
    /// MCP `/mcp` catalog mode: `full` or `progressive` (find_tools + read_tool + run_tool).
    #[arg(long)]
    pub catalog_mode: Option<String>,
    /// Comma-separated case-insensitive `*` include globs (`""` clears).
    #[arg(long)]
    pub include_tools: Option<String>,
    /// Comma-separated case-insensitive `*` exclude globs (`""` clears).
    #[arg(long)]
    pub exclude_tools: Option<String>,
}

#[derive(Subcommand)]
pub enum ToolCmd {
    /// Enable one tool on a server.
    Enable { server: String, tool: String },
    /// Hide and block one tool on a server.
    Disable { server: String, tool: String },
    /// Set per-tool overlays, annotations, or confirmation guards.
    Policy(ToolPolicyArgs),
}

#[derive(Debug, Args)]
pub struct ToolPolicyArgs {
    pub server: String,
    pub tool: String,
    /// Enable or disable this tool (`true` or `false`).
    #[arg(long)]
    pub enabled: Option<bool>,
    /// Exposed alias (`<server>__<alias>`); pass empty string to clear.
    #[arg(long)]
    pub alias: Option<String>,
    /// Display title overlay; pass empty string to clear.
    #[arg(long)]
    pub title: Option<String>,
    /// Description overlay; pass empty string to clear.
    #[arg(long)]
    pub description: Option<String>,
    /// `readOnlyHint` annotation override (`true` or `false`).
    #[arg(long)]
    pub read_only: Option<bool>,
    /// `destructiveHint` annotation override (`true` or `false`).
    #[arg(long)]
    pub destructive: Option<bool>,
    /// `idempotentHint` annotation override (`true` or `false`).
    #[arg(long)]
    pub idempotent: Option<bool>,
    /// `openWorldHint` annotation override (`true` or `false`).
    #[arg(long)]
    pub open_world: Option<bool>,
    /// Require `--yes` confirmation before execution (`true` or `false`).
    #[arg(long)]
    pub require_confirm: Option<bool>,
    /// Per-tool read-only cache TTL override in seconds (`0` clears).
    #[arg(long)]
    pub cache_ttl: Option<u64>,
    /// JSON object of default arguments to fill when omitted (`{}` clears).
    #[arg(long)]
    pub default_args: Option<String>,
    /// JSON object of fixed arguments always injected on call (`{}` clears).
    #[arg(long)]
    pub fixed_args: Option<String>,
}

#[derive(Subcommand)]
pub enum ShimsCmd {
    /// List generated CLI shims.
    List {
        /// Print raw JSON response.
        #[arg(long)]
        json: bool,
    },
    /// Print the `export PATH=...` snippet for generated shims.
    Path,
    /// Ask the running daemon to resync all shims from live tools.
    Sync {
        /// Print raw JSON response.
        #[arg(long)]
        json: bool,
    },
    /// Set which shims the daemon manages (`server`, `all`, or `off`).
    Mode {
        /// `server` (default: per-server shims only), `all` (server + flat tool shims), or `off`.
        mode: String,
        /// Print raw JSON response.
        #[arg(long)]
        json: bool,
    },
    /// Remove all `# loom-managed-shim` scripts from the shims directory.
    Clean,
}

pub fn apply_home(home: &Option<PathBuf>) {
    if let Some(home) = home {
        std::env::set_var(config::STATE_DIR_ENV, home);
    }
}

pub fn managed_by_app() -> bool {
    std::env::var(MANAGED_BY_APP_ENV)
        .ok()
        .as_deref()
        .map(str::trim)
        == Some("1")
}

pub fn default_claude_config_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?;
    Ok(PathBuf::from(home).join(".claude.json"))
}

/// One server definition parsed from Claude Code's config JSON.
#[derive(Debug, Clone)]
pub struct ImportedServer {
    pub config: ServerConfig,
    /// `"top-level"` or `"project"`
    pub scope: &'static str,
}

/// Parse Claude Code's `.claude.json` `mcpServers` (top-level and optionally
/// deduplicated `projects.*.mcpServers`) into Loom [`ServerConfig`] entries,
/// optionally filtered by exact name or prefix in `names`.
pub fn parse_claude_mcp_servers(
    raw: &Value,
    names: &[String],
    include_projects: bool,
) -> Result<Vec<ImportedServer>> {
    let filters: Vec<String> = names
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let mut out: Vec<ImportedServer> = Vec::new();
    let mut seen_names: BTreeSet<String> = BTreeSet::new();
    let mut seen_endpoints: BTreeSet<String> = BTreeSet::new();

    if let Some(top) = raw.get("mcpServers").and_then(Value::as_object) {
        let mut keys: Vec<&String> = top.keys().collect();
        keys.sort();
        for key in keys {
            if let Some(server) = convert_claude_server(key, &top[key]) {
                let norm_name = commands::kebab(&server.name);
                let endpoint = server_dedup_key(&server);
                seen_names.insert(norm_name);
                if let Some(ep) = endpoint {
                    seen_endpoints.insert(ep);
                }
                if filters.is_empty() || matches_import_filter(&server.name, &filters) {
                    out.push(ImportedServer {
                        config: server,
                        scope: "top-level",
                    });
                }
            }
        }
    }

    if include_projects || !filters.is_empty() {
        if let Some(projects) = raw.get("projects").and_then(Value::as_object) {
            let mut proj_keys: Vec<&String> = projects.keys().collect();
            proj_keys.sort();
            for pk in proj_keys {
                let Some(servers) = projects[pk].get("mcpServers").and_then(Value::as_object)
                else {
                    continue;
                };
                let mut skeys: Vec<&String> = servers.keys().collect();
                skeys.sort();
                for key in skeys {
                    let Some(server) = convert_claude_server(key, &servers[key]) else {
                        continue;
                    };
                    let norm_name = commands::kebab(&server.name);
                    let endpoint = server_dedup_key(&server);
                    if seen_names.contains(&norm_name)
                        || endpoint
                            .as_ref()
                            .is_some_and(|ep| seen_endpoints.contains(ep))
                    {
                        continue;
                    }
                    if !filters.is_empty() && !matches_import_filter(&server.name, &filters) {
                        continue;
                    }
                    seen_names.insert(norm_name);
                    if let Some(ep) = endpoint {
                        seen_endpoints.insert(ep);
                    }
                    out.push(ImportedServer {
                        config: server,
                        scope: "project",
                    });
                }
            }
        }
    }

    Ok(out)
}

fn matches_import_filter(name: &str, filters: &[String]) -> bool {
    let name_l = name.to_ascii_lowercase();
    let name_k = commands::kebab(name);
    filters.iter().any(|f| {
        let fl = f.to_ascii_lowercase();
        let fk = commands::kebab(f);
        name_l == fl || name_k == fk || name_l.starts_with(&fl) || name_k.starts_with(&fk)
    })
}

fn server_dedup_key(server: &ServerConfig) -> Option<String> {
    if let Some(url) = &server.url {
        let tr = match server.resolved_transport() {
            Transport::Http => "http",
            Transport::Sse => "sse",
            Transport::Stdio => "stdio",
            Transport::Cli => "cli",
        };
        return Some(format!("{tr}:{}", url.trim_end_matches('/')));
    }
    server
        .command
        .as_ref()
        .map(|cmd| format!("stdio:{cmd}:{}", server.args.join("\0")))
}

fn convert_claude_server(raw_name: &str, spec: &Value) -> Option<ServerConfig> {
    let obj = spec.as_object()?;
    let name = sanitize_server_name(raw_name);
    if name.is_empty() {
        return None;
    }
    let mut server = ServerConfig::blank();
    server.name = name;
    server.enabled = true;

    if let Some(url) = obj
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let raw_type = obj
            .get("type")
            .or_else(|| obj.get("transport"))
            .and_then(Value::as_str)
            .unwrap_or("http");
        server.transport = if raw_type.eq_ignore_ascii_case("sse") {
            Transport::Sse
        } else {
            Transport::Http
        };
        server.url = Some(url.to_string());
        if let Some(hdrs) = obj.get("headers").and_then(Value::as_object) {
            let mut map = BTreeMap::new();
            for (k, v) in hdrs {
                if let Some(val) = v.as_str() {
                    map.insert(k.clone(), val.to_string());
                }
            }
            server.headers = map;
        }
    } else if let Some(cmd) = obj
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        server.transport = Transport::Stdio;
        server.command = Some(cmd.to_string());
        if let Some(args) = obj.get("args").and_then(Value::as_array) {
            server.args = args
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
        }
        if let Some(env) = obj.get("env").and_then(Value::as_object) {
            let mut map = BTreeMap::new();
            for (k, v) in env {
                if let Some(val) = v.as_str() {
                    map.insert(k.clone(), val.to_string());
                }
            }
            server.env = map;
        }
        if let Some(cwd) = obj
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            server.cwd = Some(PathBuf::from(cwd));
        }
    } else {
        return None;
    }

    server.validate().ok()?;
    Some(server)
}

fn sanitize_server_name(raw: &str) -> String {
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    out = out.trim_matches('-').to_string();
    if out.len() > 48 {
        out.truncate(48);
    }
    out
}

pub fn read_config() -> Result<Config> {
    config::load(&config::config_path())
}

pub fn write_config(cfg: &Config) -> Result<()> {
    config::save(&config::config_path(), cfg)?;
    Ok(())
}

pub fn upsert(cfg: &mut Config, server: ServerConfig) -> Result<()> {
    server.validate()?;
    if let Some(existing) = cfg.servers.iter_mut().find(|s| s.name == server.name) {
        *existing = server;
    } else {
        cfg.servers.push(server);
    }
    Ok(())
}

pub fn set_enabled(cfg: &mut Config, name: &str, enabled: bool) -> Result<()> {
    let server = cfg
        .servers
        .iter_mut()
        .find(|s| s.name == name)
        .ok_or_else(|| anyhow!("no server {name}"))?;
    server.enabled = enabled;
    Ok(())
}

pub fn remove(cfg: &mut Config, name: &str) -> Result<()> {
    let before = cfg.servers.len();
    cfg.servers.retain(|s| s.name != name);
    if cfg.servers.len() == before {
        anyhow::bail!("no server {name}");
    }
    cfg.remove_enhancements(name);
    Ok(())
}

pub fn parse_env(pairs: &[String]) -> Result<std::collections::BTreeMap<String, String>> {
    let mut out = std::collections::BTreeMap::new();
    for pair in pairs {
        let (k, v) = pair
            .split_once('=')
            .ok_or_else(|| anyhow!("--env {pair}: expected KEY=VALUE"))?;
        if k.is_empty() {
            anyhow::bail!("--env {pair}: empty key");
        }
        out.insert(k.to_string(), v.to_string());
    }
    Ok(out)
}

pub fn parse_headers(pairs: &[String]) -> Result<std::collections::BTreeMap<String, String>> {
    let mut out = std::collections::BTreeMap::new();
    for pair in pairs {
        let (k, v) = pair
            .split_once(':')
            .ok_or_else(|| anyhow!("--header {pair}: expected 'Name: Value'"))?;
        out.insert(k.trim().to_string(), v.trim().to_string());
    }
    Ok(out)
}

pub fn transport_of(name: &str) -> Result<Transport> {
    match name {
        "http" => Ok(Transport::Http),
        "sse" => Ok(Transport::Sse),
        "stdio" => Ok(Transport::Stdio),
        "cli" => Ok(Transport::Cli),
        other => anyhow::bail!("unknown transport {other}: http, sse, stdio, or cli"),
    }
}

pub fn parse_catalog_mode(value: &str) -> Result<CatalogMode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "full" => Ok(CatalogMode::Full),
        "progressive" => Ok(CatalogMode::Progressive),
        other => anyhow::bail!("unknown --catalog-mode {other}: expected full or progressive"),
    }
}

pub fn parse_shim_mode(value: &str) -> Result<ShimMode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "server" => Ok(ShimMode::Server),
        "all" => Ok(ShimMode::All),
        "off" => Ok(ShimMode::Off),
        other => anyhow::bail!("unknown shim mode {other}: expected server, all, or off"),
    }
}

pub fn parse_glob_csv(csv: &str) -> Vec<String> {
    csv.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

pub fn parse_json_object_map(raw: &str, flag: &str) -> Result<BTreeMap<String, Value>> {
    let val: Value =
        serde_json::from_str(raw).with_context(|| format!("{flag}: invalid JSON object"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| anyhow!("{flag}: expected a JSON object"))?;
    Ok(obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
}

/// The address a running daemon bound, or the one `loom.json` names when
/// no daemon has written one.
pub fn daemon_addr(cfg: &Config) -> String {
    config::bound_addr().unwrap_or_else(|| cfg.listen_addr())
}

/// The URL an agent uses.
pub fn mcp_url(cfg: &Config) -> String {
    format!("http://{}/mcp", daemon_addr(cfg))
}

pub fn mcp_entry(cfg: &Config, token: Option<&str>) -> String {
    let mut entry = serde_json::json!({"type": "http", "url": mcp_url(cfg)});
    if let Some(token) = token {
        entry["headers"] = serde_json::json!({"Authorization": format!("Bearer {token}")});
    }
    serde_json::to_string_pretty(&serde_json::json!({"mcpServers": {"loom": entry}}))
        .unwrap_or_default()
}

/// `127.0.0.1`, `localhost` or `::1`. Anything else, `0.0.0.0` included,
/// is reachable from other machines and runs the daemon in LAN mode.
pub fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

/// `loom call`'s words: loom's options, then server and optional tool, then
/// the tool's own flags, which go to the daemon untouched.
#[derive(Debug, Default, PartialEq)]
pub struct CallWords {
    pub json: Option<String>,
    pub output: Option<String>,
    pub yes: bool,
    pub dry_run: bool,
    pub async_call: bool,
    pub max_chars: Option<usize>,
    pub no_truncate: bool,
    pub help: bool,
    pub server: String,
    pub tool: String,
    pub argv: Vec<String>,
}

pub fn split_call(words: &[String]) -> Result<CallWords> {
    let usage = "usage: loom call [--dry-run] [--async] [--json OBJ|@FILE|-] [--output text|json|raw] [--max-chars N] [--no-truncate] [--yes] <server> [<tool> [flags]]";
    let mut out = CallWords::default();
    let mut rest = words.iter();
    let server = match parse_leading_call_opts(&mut rest, &mut out, usage)? {
        Some(word) => word,
        None => {
            if out.help {
                return Ok(out);
            }
            anyhow::bail!("{usage}");
        }
    };
    out.server = server;
    // Continue parsing loom's own options between `<server>` and `<tool>` so
    // server shims (`<server> --yes <tool> ...`, `<server> --dry-run <tool>`)
    // work identically to `loom call --yes <server> <tool>`.
    if let Some(tool) = parse_leading_call_opts(&mut rest, &mut out, usage)? {
        out.tool = tool;
        out.argv = rest.cloned().collect();
    }
    Ok(out)
}

fn parse_leading_call_opts(
    rest: &mut std::slice::Iter<'_, String>,
    out: &mut CallWords,
    usage: &str,
) -> Result<Option<String>> {
    loop {
        let Some(word) = rest.next() else {
            return Ok(None);
        };
        let (name, inline) = match word.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (word.as_str(), None),
        };
        match name {
            "--help" | "-h" => out.help = true,
            "--yes" | "-y" => out.yes = true,
            "--dry-run" => out.dry_run = true,
            "--async" => out.async_call = true,
            "--no-truncate" => out.no_truncate = true,
            "--max-chars" => {
                let value = match inline {
                    Some(v) => v,
                    None => rest
                        .next()
                        .cloned()
                        .ok_or_else(|| anyhow!("--max-chars needs an integer value"))?,
                };
                let parsed: usize = value.parse().map_err(|_| {
                    anyhow!("--max-chars takes a non-negative integer, not {value}")
                })?;
                out.max_chars = Some(parsed);
            }
            "--json" | "--output" => {
                let value = match inline {
                    Some(v) => v,
                    None => rest
                        .next()
                        .cloned()
                        .ok_or_else(|| anyhow!("{name} needs a value"))?,
                };
                if name == "--json" {
                    out.json = Some(value);
                } else if OutputMode::parse(&value).is_some() {
                    out.output = Some(value);
                } else {
                    anyhow::bail!("--output is text, json, or raw, not {value}");
                }
            }
            _ if word.starts_with('-') => anyhow::bail!("unknown option {word}; {usage}"),
            _ => return Ok(Some(word.clone())),
        }
    }
}

/// Extract Loom-owned trailing options (`--dry-run`, `--async`, `--max-chars`,
/// `--no-truncate`) from `argv` after `<tool>`. Stops if `--` is encountered,
/// forwarding any subsequent flags verbatim to the backend tool.
pub fn extract_trailing_call_opts(words: &mut CallWords) -> Result<()> {
    let mut kept = Vec::with_capacity(words.argv.len());
    let mut i = 0usize;
    while i < words.argv.len() {
        let arg = &words.argv[i];
        if arg == "--" {
            kept.extend(words.argv[i + 1..].iter().cloned());
            break;
        }
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (arg.as_str(), None),
        };
        match name {
            "--dry-run" if inline.is_none() => {
                words.dry_run = true;
                i += 1;
            }
            "--async" if inline.is_none() => {
                words.async_call = true;
                i += 1;
            }
            "--no-truncate" if inline.is_none() => {
                words.no_truncate = true;
                i += 1;
            }
            "--max-chars" => {
                let raw = match inline {
                    Some(v) => {
                        i += 1;
                        v
                    }
                    None => {
                        let next = words
                            .argv
                            .get(i + 1)
                            .ok_or_else(|| anyhow!("--max-chars needs an integer value"))?;
                        i += 2;
                        next.as_str()
                    }
                };
                let parsed: usize = raw
                    .parse()
                    .map_err(|_| anyhow!("--max-chars takes a non-negative integer, not {raw}"))?;
                words.max_chars = Some(parsed);
            }
            _ => {
                kept.push(arg.clone());
                i += 1;
            }
        }
    }
    words.argv = kept;
    Ok(())
}

/// Peek `--output <mode>` / `--output=<mode>` in `argv` without mutating it,
/// so error formatting honors `--output json` even when flag binding fails
/// before the daemon reaches `--output`.
pub fn peek_output_mode(explicit: Option<&str>, argv: &[String]) -> OutputMode {
    if let Some(m) = explicit.and_then(OutputMode::parse) {
        return m;
    }
    let mut i = 0usize;
    while i < argv.len() {
        if argv[i] == "--" {
            break;
        }
        if let Some(val) = argv[i].strip_prefix("--output=") {
            if let Some(m) = OutputMode::parse(val) {
                return m;
            }
        } else if argv[i] == "--output" {
            if let Some(m) = argv.get(i + 1).and_then(|v| OutputMode::parse(v)) {
                return m;
            }
            i += 1;
        }
        i += 1;
    }
    OutputMode::Text
}

pub fn touch_config() -> Result<()> {
    let path = config::config_path();
    if !path.exists() {
        config::save(&path, &Config::default())?;
        return Ok(());
    }
    let cfg = config::load(&path)?;
    config::save(&path, &cfg)
}
