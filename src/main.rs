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

use anyhow::Result;
use clap::Parser;
use loom::config;
use loom::config::ServerConfig;
use loom::pool;
use loom::server;
use loom::store::Store;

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
        Command::Call { words } => {
            let words = match cli::split_call(&words) {
                Ok(w) => w,
                Err(e) => {
                    eprintln!("loom: {e}");
                    std::process::exit(2);
                }
            };
            if words.help && words.server.is_empty() {
                println!("{CALL_HELP}");
                return Ok(());
            }
            std::process::exit(call(words))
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
    let pool = pool::Pool::start(&cfg, &config::state_dir()).await;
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
    let token = config::load_or_create_token()?;
    let front = if cli::is_loopback(&cfg.host) {
        server::Front::local(pool, token)
    } else {
        eprintln!(
            "listening beyond loopback: /mcp requires the token in {}",
            config::token_path().display()
        );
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
    // A file that will not parse is not an empty config. Treating it as
    // one is how `loom server add` replaced a broken file, and the tokens
    // in it, with the one server it was adding.
    let mut cfg = cli::read_config()?;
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

/// One POST to the daemon, print, and the exit code: 0 done, 1 the tool
/// reported an error, 2 refused, 3 the daemon or the backend unreachable.
const CALL_HELP: &str = "\
usage: loom call [--json OBJ|@FILE|-] [--output text|json] <server> <tool> [flags]

  --json      base arguments under the flags: a JSON object, @file, or - for stdin
  --output    text (default) prints the result's text; json prints the raw result

`loom call <server> <tool> --help` prints that tool's flags, from its schema now.
exit codes: 0 done, 1 the tool reported an error, 2 refused, 3 daemon or backend unreachable";

fn call(words: cli::CallWords) -> i32 {
    let cli::CallWords {
        json,
        output,
        help,
        server,
        tool,
        mut argv,
    } = words;
    if help {
        // `--help` before the server name is loom's; send it as the tool's.
        argv.push("--help".into());
    }
    let base = match json.as_deref().map(read_json_arg).transpose() {
        Ok(base) => base,
        Err(e) => {
            eprintln!("loom: --json: {e}");
            return 2;
        }
    };
    // Read only, so a file that will not parse falls back to the defaults
    // instead of failing the call. The warning is the difference: without
    // it the call looks like one made against a config with no servers.
    let cfg = cli::read_config().unwrap_or_else(|e| {
        eprintln!("loom: {e}");
        Default::default()
    });
    let token = match std::fs::read_to_string(config::token_path()) {
        Ok(t) => t.trim().to_string(),
        Err(_) => {
            eprintln!(
                "loom: no token at {}; is the daemon running? start it with `loom serve`",
                config::token_path().display()
            );
            return 3;
        }
    };
    let mut body = serde_json::json!({"server": server, "tool": tool, "argv": argv});
    if let Some(base) = base {
        body["json"] = base;
    }
    // The daemon waits up to callSecs for the backend, then answers. The
    // margin covers starting and listing the server first.
    let timeout = Duration::from_secs(cfg.call_secs.max(1) + 15);
    let (status, reply) = match post_json(&listen_of(&cfg), "/api/call", &token, &body, timeout) {
        Ok(r) => r,
        Err(e) => {
            eprintln!(
                "loom: the daemon at {} did not answer: {e}",
                listen_of(&cfg)
            );
            return 3;
        }
    };
    let error = reply
        .get("error")
        .and_then(|e| e.as_str())
        .unwrap_or("the daemon refused the call");
    match status {
        200 => {}
        401 => {
            eprintln!("loom: {error}");
            return 3;
        }
        502 => {
            eprintln!("loom: {error}");
            return 3;
        }
        _ => {
            eprintln!("loom: {error}");
            if let Some(serving) = reply
                .get("serving")
                .and_then(|s| s.as_array())
                .filter(|s| !s.is_empty())
            {
                let names: Vec<&str> = serving.iter().filter_map(|s| s.as_str()).collect();
                eprintln!("serving: {}", names.join(", "));
            }
            return 2;
        }
    }
    if let Some(help) = reply.get("help").and_then(|h| h.as_str()) {
        println!("{help}");
        return 0;
    }
    let result = reply
        .get("result")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let failed = result
        .get("isError")
        .and_then(|e| e.as_bool())
        .unwrap_or(false);
    let output = reply
        .get("output")
        .and_then(|o| o.as_str())
        .map(str::to_string)
        .or(output);
    if output.as_deref() == Some("json") {
        println!(
            "{}",
            serde_json::to_string_pretty(&result).unwrap_or_default()
        );
    } else {
        let text = result_text(&result);
        if failed {
            eprintln!("{text}");
        } else {
            println!("{text}");
        }
    }
    i32::from(failed)
}

/// `--json`: an object inline, `@file`, or `-` for stdin.
fn read_json_arg(arg: &str) -> Result<serde_json::Value> {
    let text = match arg {
        "-" => std::io::read_to_string(std::io::stdin())?,
        _ if arg.starts_with('@') => std::fs::read_to_string(&arg[1..])?,
        _ => arg.to_string(),
    };
    let value: serde_json::Value = serde_json::from_str(&text)?;
    anyhow::ensure!(value.is_object(), "expected a JSON object");
    Ok(value)
}

/// Every text item, in order. A non-text item is one line saying what it
/// was. `structuredContent` is printed when there is no text.
fn result_text(result: &serde_json::Value) -> String {
    let mut lines = Vec::new();
    let mut any_text = false;
    for item in result
        .get("content")
        .and_then(|c| c.as_array())
        .into_iter()
        .flatten()
    {
        match item.get("type").and_then(|t| t.as_str()) {
            Some("text") => {
                any_text = true;
                lines.push(
                    item.get("text")
                        .and_then(|t| t.as_str())
                        .unwrap_or("")
                        .to_string(),
                );
            }
            kind => {
                let kind = kind.unwrap_or("unknown");
                let detail = item
                    .get("mimeType")
                    .or_else(|| item.get("uri"))
                    .or_else(|| item.get("resource").and_then(|r| r.get("uri")))
                    .and_then(|m| m.as_str())
                    .map(|m| format!(" {m}"))
                    .unwrap_or_default();
                lines.push(format!("[{kind}{detail}; --output json shows it]"));
            }
        }
    }
    if !any_text {
        if let Some(structured) = result.get("structuredContent") {
            lines.push(serde_json::to_string_pretty(structured).unwrap_or_default());
        }
    }
    lines.join("\n")
}

/// A plain HTTP/1.1 POST to the daemon. Returns the status and the JSON
/// body. An `Err` means the daemon could not be reached or did not answer.
fn post_json(
    addr: &str,
    path: &str,
    token: &str,
    body: &serde_json::Value,
    timeout: Duration,
) -> Result<(u16, serde_json::Value)> {
    use std::io::Read;
    use std::io::Write;
    let mut stream = std::net::TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(timeout))?;
    let bytes = serde_json::to_vec(body)?;
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(&bytes)?;
    // Read until Content-Length bytes have arrived: the daemon keeps the
    // connection open.
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let mut total = None;
    loop {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if total.is_none() {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]);
                let len = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                total = Some(pos + 4 + len);
            }
        }
        if total.is_some_and(|t| buf.len() >= t) {
            break;
        }
    }
    let pos = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow::anyhow!("truncated response"))?;
    let head = String::from_utf8_lossy(&buf[..pos]);
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let value = serde_json::from_slice(&buf[pos + 4..]).unwrap_or(serde_json::Value::Null);
    Ok((status, value))
}

fn status() -> Result<()> {
    let cfg = cli::read_config()?;
    let auths = Store::open_default()
        .and_then(|s| s.statuses())
        .unwrap_or_default();
    println!("config  {}", config::config_path().display());
    println!("listen  {}", cli::daemon_addr(&cfg));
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
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        sod / 3_600,
        (sod % 3_600) / 60
    )
}

/// The sign-in page. Through `PUBLIC_URL` the page refuses a request
/// without the token, so the URL carries it. On this machine the page
/// checks the peer instead, and the token stays out of the terminal,
/// where a scrollback or a shared session would keep it.
fn sign_in_url(cfg: &config::Config) -> Result<String> {
    let origin = server::public_origin();
    let host = origin
        .clone()
        .unwrap_or_else(|| format!("http://{}", listen_of(cfg)));
    match origin {
        Some(_) => Ok(format!("{host}/?token={}", config::load_or_create_token()?)),
        None => Ok(format!("{host}/")),
    }
}

/// The address `loom call` connects to: the one the running daemon bound,
/// which `--addr` and `--lan` move off the port in `loom.json`.
fn listen_of(cfg: &config::Config) -> String {
    cli::daemon_addr(cfg)
}

#[cfg(test)]
mod tests {
    use loom::config::Config;

    use super::*;

    #[test]
    fn loom_options_after_the_tool_name_belong_to_the_tool() {
        let words: Vec<String> = [
            "--output",
            "json",
            "--json=@a.json",
            "gh",
            "issue",
            "--json",
            "{}",
            "--help",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let split = cli::split_call(&words).unwrap();
        assert_eq!(split.output.as_deref(), Some("json"));
        assert_eq!(split.json.as_deref(), Some("@a.json"));
        assert!(!split.help);
        assert_eq!(
            (split.server.as_str(), split.tool.as_str()),
            ("gh", "issue")
        );
        assert_eq!(split.argv, ["--json", "{}", "--help"]);
    }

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
