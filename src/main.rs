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

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use clap::Parser;
use loom::config;
use loom::config::ServerConfig;
use loom::pool;
use loom::server;
use serde_json::json;
use serde_json::Value;

use crate::cli::Cli;
use crate::cli::Command;
use crate::cli::ServerCmd;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "loom=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    cli::apply_home(&cli.home);

    match cli.cmd {
        Command::Serve { addr, lan, stdio } => serve(addr, lan, stdio).await,
        Command::Server { cmd } => servers(cmd),
        Command::Mcp { format } => {
            let cfg = cli::read_config()?;
            match format.as_str() {
                "url" => println!("{}", cli::mcp_url(&cfg)),
                _ => println!("{}", cli::mcp_entry(&cfg)),
            }
            Ok(())
        }
        Command::Status => status(),
        Command::Reload => {
            cli::touch_config()?;
            println!("reloaded {}", config::config_path().display());
            Ok(())
        }
        Command::Call { words } => call(words),
        Command::Install { bin } => install(bin),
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
    eprintln!(
        "loom serving {} server(s) at http://{listen}/mcp",
        cfg.enabled().count()
    );
    let front = server::Front::new(pool);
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
        ServerCmd::Add {
            name,
            about,
            env,
            cwd,
            command,
        } => {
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
        ServerCmd::AddUrl {
            name,
            url,
            transport,
            about,
            headers,
        } => {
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
            cli::upsert(&mut cfg, server)?;
            cli::write_config(&cfg)?;
            println!("added. a running daemon reloads on its own.");
            Ok(())
        }
        ServerCmd::Remove { name } => {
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

/// Ask the daemon what the schema is now, check the flags against it, and
/// only then call. The words are `server tool --flag value`, or one router
/// name. Help prints the schema and does not call.
fn call(words: Vec<String>) -> Result<()> {
    let cfg = cli::read_config().unwrap_or_default();
    let base = cli::daemon_url(&cfg);
    let tools = http_get(&format!("{base}/api/tools"))
        .context("the daemon is not running; open the app, or run `loom serve`")?;
    let listed = tools
        .get("tools")
        .and_then(|t| t.as_array())
        .ok_or_else(|| anyhow::anyhow!("the daemon returned no tool list"))?;
    let specs: Vec<loom::commands::CommandSpec> = listed
        .iter()
        .filter_map(loom::control::spec_from_tool)
        .collect();
    if specs.is_empty() {
        anyhow::bail!(
            "the daemon is serving no tools. add a server, and check that it answers tools/list"
        );
    }
    let (name, rest) = split_tool(&words, &specs)?;
    let invocation = loom::commands::parse_flags(&rest)?;
    let spec =
        loom::commands::resolve(&specs, &name.iter().map(|s| s.as_str()).collect::<Vec<_>>())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no tool {}; `loom call` lists what the daemon is serving",
                    name.join(" ")
                )
            })?;
    if invocation.help {
        println!("{}", loom::commands::help_text(spec));
        return Ok(());
    }
    let checked = loom::commands::check(spec, &invocation).map_err(|e| anyhow::anyhow!("{e}"))?;
    let result = http_post(
        &format!("{base}/api/call"),
        &json!({"name": checked.router_name, "arguments": checked.arguments}),
    )?;
    print_call_result(&result);
    Ok(())
}

/// The tool name is every word before the first flag. One word may be the
/// router name; two words are `server tool`.
fn split_tool(
    words: &[String],
    specs: &[loom::commands::CommandSpec],
) -> Result<(Vec<String>, Vec<String>)> {
    if words.is_empty() {
        anyhow::bail!("usage: loom call <server> <tool> [--flag value]…");
    }
    let flag_at = words.iter().position(|w| w == "--" || w.starts_with('-'));
    let name_end = flag_at.unwrap_or(words.len());
    if name_end == 0 {
        anyhow::bail!("usage: loom call <server> <tool> [--flag value]…");
    }
    let name = words[..name_end].to_vec();
    let refs: Vec<&str> = name.iter().map(|s| s.as_str()).collect();
    if loom::commands::resolve(specs, &refs).is_none() && name.len() == 1 && !specs.is_empty() {
        let known: Vec<_> = specs
            .iter()
            .map(|s| s.router_name.replace("__", " "))
            .collect();
        anyhow::bail!("no tool {}. serving: {}", name[0], known.join(", "));
    }
    Ok((name, words[name_end..].to_vec()))
}

fn print_call_result(result: &Value) {
    if let Some(text) = result
        .get("content")
        .and_then(|c| c.as_array())
        .and_then(|items| items.first())
        .and_then(|item| item.get("text"))
        .and_then(|t| t.as_str())
    {
        println!("{text}");
        return;
    }
    println!(
        "{}",
        serde_json::to_string_pretty(result).unwrap_or_default()
    );
}

/// Write a shim per tool. The shim execs this binary's `call`, so the
/// schema check stays in one place.
fn install(bin: Option<PathBuf>) -> Result<()> {
    let cfg = cli::read_config().unwrap_or_default();
    let base = cli::daemon_url(&cfg);
    let tools = http_get(&format!("{base}/api/tools"))
        .context("the daemon is not running; open the app, or run `loom serve`")?;
    let listed = tools
        .get("tools")
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default();
    let dir = bin.unwrap_or_else(|| config::state_dir().join("bin"));
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let loom = std::env::current_exe().context("finding the loom binary")?;
    let mut wrote = 0;
    for value in &listed {
        let Some(spec) = loom::control::spec_from_tool(value) else {
            continue;
        };
        let path = dir.join(loom::commands::shim_name(&spec));
        let body = loom::commands::shim(&loom.display().to_string(), &spec);
        std::fs::write(&path, body).with_context(|| format!("writing {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path)?.permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms)?;
        }
        wrote += 1;
    }
    println!("{wrote} command(s) in {}", dir.display());
    println!("add that directory to PATH. a schema change needs no reinstall.");
    Ok(())
}

fn http_get(url: &str) -> Result<Value> {
    http_exchange("GET", url, None)
}

fn http_post(url: &str, body: &Value) -> Result<Value> {
    http_exchange("POST", url, Some(body))
}

fn http_exchange(method: &str, url: &str, body: Option<&Value>) -> Result<Value> {
    let (host, port, path) = split_http(url)?;
    let addr = format!("{host}:{port}");
    let mut stream = std::net::TcpStream::connect(&addr)
        .with_context(|| format!("connecting to the daemon at {addr}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    let bytes = body
        .map(|b| serde_json::to_vec(b).unwrap_or_default())
        .unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    use std::io::Read;
    use std::io::Write;
    stream.write_all(req.as_bytes())?;
    stream.write_all(&bytes)?;
    // Read until Content-Length bytes have arrived. The daemon may keep the
    // socket open, and a command cannot wait for it to close.
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut need = None;
    loop {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if need.is_none() {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]);
                let len = head
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                    .and_then(|l| l.split(':').nth(1))
                    .and_then(|n| n.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                need = Some(pos + 4 + len);
            }
        }
        if let Some(total) = need {
            if buf.len() >= total {
                buf.truncate(total);
                break;
            }
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("");
    let status: u16 = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let value: Value = serde_json::from_str(body.trim()).unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        let message = value
            .get("error")
            .and_then(|e| e.as_str())
            .unwrap_or("the daemon refused the call");
        anyhow::bail!("{message}");
    }
    Ok(value)
}

fn split_http(url: &str) -> Result<(String, u16, String)> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| anyhow::anyhow!("loom talks to its daemon over http, not {url}"))?;
    let (addr, path) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = addr
        .rsplit_once(':')
        .ok_or_else(|| anyhow::anyhow!("{url}: expected host:port"))?;
    Ok((host.to_string(), port.parse()?, format!("/{path}")))
}

fn status() -> Result<()> {
    let cfg = cli::read_config()?;
    println!("config  {}", config::config_path().display());
    println!("listen  {}", cfg.listen_addr());
    println!("mcp     {}", cli::mcp_url(&cfg));
    println!("servers {}", cfg.servers.len());
    for s in &cfg.servers {
        let state = if s.enabled { "on" } else { "off" };
        println!("  {state}  {}", s.name);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use loom::config::Config;

    use super::*;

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
