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
    },
    /// Ask a running daemon for its status, or read loom.json.
    Status,
    /// Tell a running daemon to reload loom.json.
    Reload,
    /// Run a tool by the schema the daemon has now.
    ///
    /// `loom call github create-issue --title bug` asks the daemon for the
    /// tool's current input schema, refuses a flag that schema no longer
    /// has, and only then calls. A schema change needs no new binary.
    /// Everything after `call` is the tool and its flags, so a flag is
    /// never read as a loom option.
    Call {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        words: Vec<String>,
    },
    /// Write one shim per tool the daemon is serving.
    ///
    /// A shim does not carry a schema. It execs `loom call`, which reads
    /// the schema at the call. Run again after adding a server; a schema
    /// change does not need it.
    Install {
        /// Directory to write the shims into. Default: `~/.config/loom/bin`.
        #[arg(long)]
        bin: Option<PathBuf>,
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
    // A running daemon watches the file. Touching it is the signal; the
    // daemon also accepts `loom reload` over its control path.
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

/// The URL an agent uses. Local unless the saved host says otherwise.
pub fn mcp_url(cfg: &Config) -> String {
    let host = if cfg.host == "0.0.0.0" {
        "127.0.0.1"
    } else {
        &cfg.host
    };
    format!("http://{host}:{}/mcp", cfg.port)
}

pub fn mcp_entry(cfg: &Config) -> String {
    serde_json::to_string_pretty(&serde_json::json!({
        "mcpServers": {
            "loom": {
                "type": "http",
                "url": mcp_url(cfg)
            }
        }
    }))
    .unwrap_or_default()
}

/// Where a running daemon answers. The saved file says the port; a daemon
/// started with `--addr` may differ, and `LOOM_URL` is that case.
pub fn daemon_url(cfg: &Config) -> String {
    if let Ok(url) = std::env::var("LOOM_URL") {
        return url.trim_end_matches('/').to_string();
    }
    let host = if cfg.host == "0.0.0.0" {
        "127.0.0.1"
    } else {
        cfg.host.as_str()
    };
    format!("http://{host}:{}", cfg.port)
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
