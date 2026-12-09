//! The `loom` command.
//!
//! The daemon is the engine. The CLI edits `loom.json` and, when a daemon
//! is already listening, tells it to reload. `loom serve` is that daemon.
//! `loom mcp` prints the Streamable HTTP entry an agent pastes into its
//! own config.

use std::path::PathBuf;

use anyhow::anyhow;
use anyhow::Context;
use anyhow::Result;
use clap::Parser;
use clap::Subcommand;

use crate::config::Config;
use crate::config::ServerConfig;
use crate::config::Transport;
use crate::config::{self};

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

    #[command(subcommand)]
    pub cmd: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// Run the proxy daemon.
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
    },
    /// Add, remove, list or enable the servers behind the proxy.
    Server {
        #[command(subcommand)]
        cmd: ServerCmd,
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
    /// Call one tool: `loom call [--json OBJ|@FILE|-] [--output text|json] <server> <tool>
    /// [flags]`.
    ///
    /// The daemon reads the flags against the tool's schema as it is now;
    /// `loom call <server> <tool> --help` prints that schema. loom's own
    /// options go before the server name. Exit codes: 0 done, 1 the tool
    /// reported an error, 2 refused (unknown tool or flag, a missing or bad
    /// value), 3 the daemon or the backend was unreachable.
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
    /// Ask a running daemon for its status, or read loom.json.
    Status,
    /// Tell a running daemon to reload loom.json.
    Reload,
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
    /// Remove a server.
    Remove {
        name: String,
    },
    /// Enable or disable a server without removing it.
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
}

pub fn apply_home(home: &Option<PathBuf>) {
    if let Some(home) = home {
        std::env::set_var(config::STATE_DIR_ENV, home);
    }
}

pub fn read_config() -> Result<Config> {
    config::load(&config::config_path())
}

pub fn write_config(cfg: &Config) -> Result<()> {
    config::save(&config::config_path(), cfg)?;
    // A running daemon watches the file. Touching it is the signal, and
    // `loom reload` touches it too. The window's routes are the other way in.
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
        other => anyhow::bail!("unknown transport {other}: http, sse, or stdio"),
    }
}

/// The address a running daemon bound, or the one `loom.json` names when
/// no daemon has written one. `serve --addr` and `--lan` override the file,
/// and a caller that reads only the file connects to a port nothing has open.
pub fn daemon_addr(cfg: &Config) -> String {
    config::bound_addr().unwrap_or_else(|| cfg.listen_addr())
}

/// The URL an agent uses. The running daemon's address when one has
/// written it, otherwise the one `loom.json` names.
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

/// `loom call`'s words: loom's options, then server and tool, then the
/// tool's own flags, which go to the daemon untouched.
#[derive(Debug, Default, PartialEq)]
pub struct CallWords {
    pub json: Option<String>,
    pub output: Option<String>,
    pub help: bool,
    pub server: String,
    pub tool: String,
    pub argv: Vec<String>,
}

pub fn split_call(words: &[String]) -> Result<CallWords> {
    let usage =
        "usage: loom call [--json OBJ|@FILE|-] [--output text|json] <server> <tool> [flags]";
    let mut out = CallWords::default();
    let mut rest = words.iter();
    let server = loop {
        let Some(word) = rest.next() else {
            if out.help {
                return Ok(out);
            }
            anyhow::bail!("{usage}");
        };
        let (name, inline) = match word.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (word.as_str(), None),
        };
        match name {
            "--help" | "-h" => out.help = true,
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
                } else if value == "text" || value == "json" {
                    out.output = Some(value);
                } else {
                    anyhow::bail!("--output is text or json, not {value}");
                }
            }
            _ if word.starts_with('-') => anyhow::bail!("unknown option {word}; {usage}"),
            _ => break word.clone(),
        }
    };
    out.server = server;
    out.tool = rest.next().cloned().ok_or_else(|| anyhow!("{usage}"))?;
    out.argv = rest.cloned().collect();
    Ok(out)
}

pub fn touch_config() -> Result<()> {
    let path = config::config_path();
    if !path.exists() {
        config::save(&path, &Config::default())?;
        return Ok(());
    }
    let text = std::fs::read_to_string(&path)?;
    let cfg: Config = serde_json::from_str(&text).context("loom.json")?;
    config::save(&path, &cfg)
}
