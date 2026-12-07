//! loom — a local MCP proxy.
//!
//! One daemon, one Streamable HTTP endpoint (`/mcp`). Behind it, the MCP
//! servers in `loom.json`: a command speaking stdio, or an HTTP/SSE URL.
//! Each tool is named `<server>__<tool>`. When a backend changes a tool's
//! schema it says so with `notifications/tools/list_changed`, or the next
//! list simply differs; loom drops its cache and forwards that notice to
//! every connected client, which is the behaviour magpie's hub keeps and
//! most proxies drop.

mod cli;

use loom::config;
use loom::pool;
use loom::server;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;

use crate::cli::{Cli, Command, ServerCmd};
use loom::config::ServerConfig;
use loom::store::Store;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "loom=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    cli::apply_home(&cli.home);

    match cli.cmd {
        Command::Serve { addr, lan, stdio } => serve(addr, lan, stdio).await,
        Command::Server { cmd } => servers(cmd),
        Command::Mcp { format, lan } => {
            let cfg = cli::read_config()?;
            // A daemon beyond loopback refuses `/mcp` without the token,
            // so the entry has to carry it.
            let token = if lan || !cli::is_loopback(&cfg.host) {
                Some(config::load_or_create_token()?)
            } else {
                None
            };
            match format.as_str() {
                "url" => println!("{}", cli::mcp_url(&cfg)),
                _ => println!("{}", cli::mcp_entry(&cfg, token.as_deref())),
            }
            Ok(())
        }
        Command::Status => status(),
        Command::Reload => {
            cli::touch_config()?;
            println!("reloaded {}", config::config_path().display());
            Ok(())
        }
    }
}

async fn serve(addr: Option<String>, lan: bool, stdio: bool) -> Result<()> {
    let mut cfg = cli::read_config()?;
    if lan {
        cfg.host = "0.0.0.0".into();
    }
    if let Some(addr) = &addr {
        let (host, port) = addr
            .rsplit_once(':')
            .ok_or_else(|| anyhow::anyhow!("--addr {addr}: expected host:port"))?;
        cfg.host = host.to_string();
        cfg.port = port.parse()?;
    }
    let pool = pool::Pool::start(&cfg).await;
    let path = config::config_path();
    if !stdio {
        watch_config(pool.clone(), path);
    }
    if stdio {
        return server::serve_stdio(pool).await;
    }
    let listen = cfg.listen_addr();
    eprintln!("loom serving {} server(s) at http://{listen}/mcp", cfg.enabled().count());
    let token = config::load_or_create_token()?;
    let front = if cli::is_loopback(&cfg.host) {
        server::Front::local(pool, token)
    } else {
        eprintln!("listening beyond loopback: /mcp requires the token in {}", config::token_path().display());
        server::Front::lan(pool, token)
    };
    front.serve(&listen).await
}

/// Reload when `loom.json` changes. The CLI writes the file atomically, so
/// a new mtime means the daemon should re-read it. This is what
/// `loom server add` and `loom reload` rely on: they never talk to the
/// daemon directly.
fn watch_config(pool: Arc<pool::Pool>, path: PathBuf) {
    tokio::spawn(async move {
        let mut last = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        let mut tick = tokio::time::interval(Duration::from_millis(400));
        loop {
            tick.tick().await;
            let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
            if modified.is_some() && modified != last {
                last = modified;
                match config::load(&path) {
                    Ok(cfg) => {
                        tracing::info!("loom.json changed; reloading");
                        pool.apply_config(&cfg).await;
                    }
                    Err(e) => tracing::warn!("loom.json changed but could not be read: {e}"),
                }
            }
        }
    });
}

fn servers(cmd: ServerCmd) -> Result<()> {
    let mut cfg = cli::read_config().unwrap_or_default();
    match cmd {
        ServerCmd::List => {
            if cfg.servers.is_empty() {
                println!("no servers. add one with `loom server add <name> -- <command>…`");
                return Ok(());
            }
            for s in &cfg.servers {
                let state = if s.enabled { "on" } else { "off" };
                let how = match s.resolved_transport() {
                    config::Transport::Stdio => s.command.clone().unwrap_or_default(),
                    _ => s.url.clone().unwrap_or_default(),
                };
                println!("{:<16} {:<5} {}", s.name, state, how);
            }
            Ok(())
        }
        ServerCmd::Add { name, about, env, cwd, command } => {
            if command.is_empty() {
                anyhow::bail!("usage: loom server add <name> -- <command> [args…]");
            }
            let (program, args) = command.split_first().unwrap();
            let server = ServerConfig {
                name,
                enabled: true,
                transport: config::Transport::Stdio,
                command: Some(program.clone()),
                args: args.to_vec(),
                env: cli::parse_env(&env)?,
                cwd,
                url: None,
                headers: Default::default(),
                about,
            };
            cli::upsert(&mut cfg, server)?;
            cli::write_config(&cfg)?;
            println!("added. a running daemon reloads on its own.");
            Ok(())
        }
        ServerCmd::AddUrl { name, url, transport, about, headers } => {
            let server = ServerConfig {
                name,
                enabled: true,
                transport: cli::transport_of(&transport)?,
                command: None,
                args: vec![],
                env: Default::default(),
                cwd: None,
                url: Some(url),
                headers: cli::parse_headers(&headers)?,
                about,
            };
            let added = server.name.clone();
            let added_url = server.url.clone();
            cli::upsert(&mut cfg, server)?;
            cli::write_config(&cfg)?;
            if let (Some(url), Ok(store)) = (added_url, Store::open_default()) {
                let _ = store.added(&added, &url);
            }
            println!("added. a running daemon reloads on its own.");
            println!("sign in at {}", sign_in_url(&cfg)?);
            Ok(())
        }
        ServerCmd::Remove { name } => {
            if let Ok(store) = Store::open_default() {
                let _ = store.remove(&name);
            }
            cli::remove(&mut cfg, &name)?;
            cli::write_config(&cfg)?;
            println!("removed {name}");
            Ok(())
        }
        ServerCmd::Enable { name } => {
            cli::set_enabled(&mut cfg, &name, true)?;
            cli::write_config(&cfg)?;
            println!("{name} on");
            Ok(())
        }
        ServerCmd::Disable { name } => {
            cli::set_enabled(&mut cfg, &name, false)?;
            cli::write_config(&cfg)?;
            println!("{name} off");
            Ok(())
        }
    }
}

fn status() -> Result<()> {
    let cfg = cli::read_config()?;
    let auths = Store::open_default().and_then(|s| s.statuses()).unwrap_or_default();
    println!("config  {}", config::config_path().display());
    println!("listen  {}", cfg.listen_addr());
    println!("mcp     {}", cli::mcp_url(&cfg));
    println!("sign in {}", sign_in_url(&cfg)?);
    println!("servers {}", cfg.servers.len());
    for s in &cfg.servers {
        let state = if s.enabled { "on" } else { "off" };
        let record = auths.iter().find(|a| a.name == s.name);
        let auth = record.map(|a| a.auth.as_str()).unwrap_or("no login");
        let expiry = record
            .filter(|a| a.auth == "signed-in")
            .map(|a| match a.expires_at {
                Some(at) => format!("  expires {}", format_expiry(at)),
                None => "  expiry not reported".into(),
            })
            .unwrap_or_default();
        println!("  {state:<3}  {:<16} {auth}{expiry}", s.name);
    }
    Ok(())
}

fn format_expiry(at: i64) -> String {
    let days = at.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    let sod = at.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", sod / 3_600, (sod % 3_600) / 60)
}

/// The sign-in page, with the token. Through `PUBLIC_URL` the page refuses
/// a request without it; on this machine it is not needed but does no harm.
fn sign_in_url(cfg: &config::Config) -> Result<String> {
    let origin = server::public_origin().unwrap_or_else(|| format!("http://{}", listen_of(cfg)));
    Ok(format!("{origin}/?token={}", config::load_or_create_token()?))
}

fn listen_of(cfg: &config::Config) -> String {
    let host = if cfg.host == "0.0.0.0" { "127.0.0.1" } else { &cfg.host };
    format!("{host}:{}", cfg.port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom::config::Config;

    #[test]
    fn config_round_trips_a_server() {
        let dir = std::env::temp_dir().join(format!("loom-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var(config::STATE_DIR_ENV, &dir);
        let mut cfg = Config::default();
        cli::upsert(
            &mut cfg,
            ServerConfig {
                name: "echo".into(),
                enabled: true,
                transport: config::Transport::Stdio,
                command: Some("cat".into()),
                args: vec![],
                env: Default::default(),
                cwd: None,
                url: None,
                headers: Default::default(),
                about: Some("repeats".into()),
            },
        )
        .unwrap();
        cli::write_config(&cfg).unwrap();
        let loaded = cli::read_config().unwrap();
        assert_eq!(loaded.servers.len(), 1);
        assert_eq!(loaded.servers[0].command.as_deref(), Some("cat"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
