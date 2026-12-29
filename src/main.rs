//! loom — a local MCP proxy and live-schema CLI.
//!
//! One daemon, one Streamable HTTP endpoint (`/mcp`), composable protocol
//! enhancements, and a dynamic CLI bound to each server's live tool schema.

mod cli;
mod cli_output;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use loom::commands;
use loom::commands::Match;
use loom::commands::OutputMode;
use loom::config;
use loom::config::ServerConfig;
use loom::config::ToolAnnotationsOverride;
use loom::config::ToolPolicy;
use loom::pool;
use loom::server;
use loom::shims;
use loom::store::Store;
use serde_json::json;
use serde_json::Value;

use crate::cli::AuthCmd;
use crate::cli::Cli;
use crate::cli::Command;
use crate::cli::ImportSourceCmd;
use crate::cli::PromptCmd;
use crate::cli::ResourceCmd;
use crate::cli::ServerCmd;
use crate::cli::ServerEnhanceArgs;
use crate::cli::ShimsCmd;
use crate::cli::TaskCmd;
use crate::cli::ToolCmd;
use crate::cli::ToolPolicyArgs;

const DAEMON_MANAGED_MSG: &str = "loom: the daemon is managed by Loom.app and cannot be started directly from the terminal. Open /Applications/loom.app instead.";
const APP_NOT_RUNNING_REASON: &str =
    "Loom.app is not running. Open /Applications/loom.app to start the daemon.";

#[derive(Debug)]
struct DaemonOfflineError;

impl std::fmt::Display for DaemonOfflineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(APP_NOT_RUNNING_REASON)
    }
}

impl std::error::Error for DaemonOfflineError {}

const BUILTIN_COMMANDS: &[&str] = &[
    "serve",
    "server",
    "auth",
    "tool",
    "mcp",
    "search",
    "call",
    "tools",
    "skill",
    "resource",
    "prompt",
    "task",
    "describe",
    "inspect",
    "logs",
    "shims",
    "completions",
    "status",
    "reload",
];

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        if err.downcast_ref::<DaemonOfflineError>().is_some() {
            eprintln!("loom: {err}");
            std::process::exit(3);
        }
        eprintln!("Error: {err:?}");
        std::process::exit(1);
    }
}

async fn run() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "loom=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    cli::apply_home(&cli.home);
    let _ = cli.no_auto_start;

    match cli.cmd {
        Command::Serve {
            addr,
            lan,
            stdio,
            allow_standalone,
        } => serve(addr, lan, stdio, allow_standalone).await,
        Command::Server { cmd } => servers(cmd),
        Command::Auth { cmd } => auth_cmd(cmd),
        Command::Tool { cmd } => tool_cmd(cmd),
        Command::Mcp { format, lan } => {
            let cfg = cli::read_config()?;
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
        Command::Search {
            query,
            server,
            limit,
            json,
        } => search_cmd(&query.join(" "), server, limit, json),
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
        Command::Tools {
            server,
            all,
            compact,
            json,
        } => tools_cmd(server, all, compact, json),
        Command::Skill { server, json } => skill_cmd(server, json),
        Command::Resource { cmd } => resource_cmd(cmd),
        Command::Prompt { cmd } => prompt_cmd(cmd),
        Command::Task { cmd } => {
            let code = task_cmd(cmd)?;
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Command::Describe { server, tool, json } => describe_cmd(&server, &tool, json),
        Command::Inspect { server, json } => inspect_cmd(&server, json),
        Command::Logs {
            server,
            limit,
            json,
        } => logs_cmd(server, limit, json),
        Command::Shims { cmd } => shims_cmd(cmd),
        Command::Completions { shell } => {
            print!("{}", cli_output::completion_script(&shell)?);
            Ok(())
        }
        Command::Complete { words } => {
            complete_cmd(&words);
            Ok(())
        }
        Command::Status => status(),
        Command::Reload => {
            cli::touch_config()?;
            println!("reloaded {}", config::config_path().display());
            Ok(())
        }
        Command::External(words) => std::process::exit(external_cmd(&words)),
    }
}

async fn serve(addr: Option<String>, lan: bool, stdio: bool, allow_standalone: bool) -> Result<()> {
    let managed = cli::managed_by_app();
    if !stdio && !managed && !allow_standalone {
        eprintln!("{DAEMON_MANAGED_MSG}");
        std::process::exit(2);
    }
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
    let pool_for_shutdown = pool.clone();
    let front = if cli::is_loopback(&cfg.host) {
        server::Front::local(pool, token)
    } else {
        eprintln!(
            "listening beyond loopback: /mcp requires the token in {}",
            config::token_path().display()
        );
        server::Front::lan(pool, token)
    };
    if managed {
        tokio::select! {
            res = front.serve(&listen) => {
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    pool_for_shutdown.shutdown(),
                )
                .await;
                return res;
            }
            () = wait_stdin_eof() => {}
        }
        tracing::info!("Loom.app closed stdin; shutting down daemon");
        let _ = tokio::time::timeout(Duration::from_secs(2), pool_for_shutdown.shutdown()).await;
        std::process::exit(0);
    } else {
        front.serve(&listen).await
    }
}

async fn wait_stdin_eof() {
    use tokio::io::AsyncReadExt;
    let mut stdin = tokio::io::stdin();
    let mut buf = [0u8; 64];
    loop {
        match stdin.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => continue,
        }
    }
}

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
                    config::Transport::Stdio | config::Transport::Cli => {
                        s.command.clone().unwrap_or_default()
                    }
                    _ => s.url.clone().unwrap_or_default(),
                };
                let merge_note = match s.merge_into.as_deref().filter(|m| !m.is_empty()) {
                    Some(target) if s.merge_override => format!("  -> {target} (override)"),
                    Some(target) => format!("  -> {target}"),
                    None => String::new(),
                };
                println!("{:<16} {:<5} {how}{merge_note}", s.name, state);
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
                about,
                ..ServerConfig::blank()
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
                url: Some(url),
                headers: cli::parse_headers(&headers)?,
                about,
                ..ServerConfig::blank()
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
        ServerCmd::AddCli {
            name,
            manifest_args,
            call_args,
            merge_into,
            merge_override,
            about,
            env,
            cwd,
            command,
        } => {
            if command.is_empty() {
                anyhow::bail!(
                    "usage: loom server add-cli <name> [--merge-into TARGET] [--manifest-arg ARG]... [--call-arg ARG]... -- <command> [args…]"
                );
            }
            let (program, args) = command.split_first().unwrap();
            let merge_into = merge_into
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let target_note = merge_into.clone();
            let server = ServerConfig {
                name: name.clone(),
                enabled: true,
                transport: config::Transport::Cli,
                command: Some(program.clone()),
                args: args.to_vec(),
                manifest_args,
                call_args,
                env: cli::parse_env(&env)?,
                cwd,
                about,
                merge_into,
                merge_override,
                ..ServerConfig::blank()
            };
            cli::upsert(&mut cfg, server)?;
            cfg.validate_merges()?;
            cli::write_config(&cfg)?;
            let _ = try_daemon_request(
                &cfg,
                "POST",
                "/api/reload",
                Some(&json!({})),
                Duration::from_secs(2),
            );
            match target_note {
                Some(t) => println!(
                    "added cli provider {name} (merged into {t}{}).",
                    if merge_override { ", override" } else { "" }
                ),
                None => println!("added cli provider {name}."),
            }
            Ok(())
        }
        ServerCmd::Merge {
            provider,
            target,
            merge_override,
        } => server_merge(&mut cfg, &provider, Some((&target, merge_override))),
        ServerCmd::Unmerge { provider } => server_merge(&mut cfg, &provider, None),
        ServerCmd::Login { name, no_open } => server_login(&cfg, &name, no_open),
        ServerCmd::Logout { name } => server_logout(&mut cfg, &name),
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
        ServerCmd::Enhance(args) => server_enhance(&mut cfg, args),
        ServerCmd::Import { cmd } => import_servers(&mut cfg, cmd),
    }
}

fn import_servers(cfg: &mut config::Config, cmd: ImportSourceCmd) -> Result<()> {
    match cmd {
        ImportSourceCmd::Claude {
            path,
            names,
            all,
            include_projects,
            replace,
            dry_run,
        } => import_claude(cfg, path, &names, all || include_projects, replace, dry_run),
    }
}

fn import_claude(
    cfg: &mut config::Config,
    path: Option<PathBuf>,
    names: &[String],
    include_projects: bool,
    replace: bool,
    dry_run: bool,
) -> Result<()> {
    let source_path = match path {
        Some(p) => p,
        None => cli::default_claude_config_path()?,
    };
    let text = std::fs::read_to_string(&source_path)
        .map_err(|e| anyhow::anyhow!("reading {}: {e}", source_path.display()))?;
    let raw: Value = serde_json::from_str(&text)
        .map_err(|e| anyhow::anyhow!("parsing {}: {e}", source_path.display()))?;
    let imported = cli::parse_claude_mcp_servers(&raw, names, include_projects)?;
    if imported.is_empty() {
        println!(
            "no matching MCP servers found in {}.",
            source_path.display()
        );
        return Ok(());
    }

    let mut added = 0usize;
    let mut updated = 0usize;
    let mut skipped = 0usize;
    let mut needs_sign_in = 0usize;

    for item in imported {
        let server = item.config;
        let exists = cfg.server(&server.name).is_some();
        let action = if exists && !replace {
            skipped += 1;
            "skip"
        } else if exists {
            updated += 1;
            "update"
        } else {
            added += 1;
            "add"
        };

        let transport = match server.resolved_transport() {
            config::Transport::Http => "http",
            config::Transport::Sse => "sse",
            config::Transport::Stdio => "stdio",
            config::Transport::Cli => "cli",
        };
        let target = match server.resolved_transport() {
            config::Transport::Stdio | config::Transport::Cli => {
                server.command.clone().unwrap_or_default()
            }
            _ => sanitize_url_for_display(server.url.as_deref().unwrap_or("")),
        };
        let mut meta = Vec::new();
        if !server.headers.is_empty() {
            let keys: Vec<&str> = server.headers.keys().map(String::as_str).collect();
            meta.push(format!("headers: [{}]", keys.join(", ")));
        }
        if !server.env.is_empty() {
            let keys: Vec<&str> = server.env.keys().map(String::as_str).collect();
            meta.push(format!("env: [{}]", keys.join(", ")));
        }
        if item.scope == "project" {
            meta.push("project-scoped".into());
        }
        let suffix = if meta.is_empty() {
            String::new()
        } else {
            format!("  ({})", meta.join("; "))
        };
        let note = if action == "skip" {
            "  [exists; pass --replace to overwrite]"
        } else {
            ""
        };
        println!(
            "{:<7} {:<24} {:<6} {target}{suffix}{note}",
            if dry_run {
                format!("dry:{action}")
            } else {
                action.to_string()
            },
            server.name,
            transport
        );

        if dry_run || action == "skip" {
            continue;
        }
        let url_to_register = server.url.clone();
        let has_headers = !server.headers.is_empty();
        let name = server.name.clone();
        cli::upsert(cfg, server)?;
        if let Some(url) = url_to_register {
            if !has_headers {
                needs_sign_in += 1;
            }
            if let Ok(store) = Store::open_default() {
                let _ = store.added(&name, &url);
            }
        }
    }

    if dry_run {
        println!(
            "dry-run complete: {added} to add, {updated} to update, {skipped} skipped (no files written)."
        );
        return Ok(());
    }
    if added + updated > 0 {
        cli::write_config(cfg)?;
        let reloaded = matches!(
            try_daemon_request(
                cfg,
                "POST",
                "/api/reload",
                Some(&json!({})),
                Duration::from_secs(2)
            ),
            Some(Ok((200, _)))
        );
        if reloaded {
            println!(
                "imported {added} added, {updated} updated, {skipped} skipped; daemon reloaded."
            );
        } else {
            println!(
                "imported {added} added, {updated} updated, {skipped} skipped into {}.",
                config::config_path().display()
            );
        }
        if needs_sign_in > 0 {
            if let Ok(url) = sign_in_url(cfg) {
                println!("if any imported HTTP server requires OAuth, sign in at {url}");
            }
        }
    } else {
        println!("no changes ({skipped} existing server(s) skipped).");
    }
    Ok(())
}

/// Strip query parameters and userinfo before printing an imported URL so
/// credentials embedded in a URL are never printed to stdout.
fn sanitize_url_for_display(raw: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(raw) else {
        return raw.split('?').next().unwrap_or(raw).to_string();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

fn server_merge(
    cfg: &mut config::Config,
    provider: &str,
    target: Option<(&str, bool)>,
) -> Result<()> {
    let patch = match target {
        Some((t, ov)) => json!({ "mergeInto": t, "mergeOverride": ov }),
        None => json!({ "mergeInto": Value::Null, "mergeOverride": false }),
    };
    let path = format!("/api/servers/{}", percent_encode(provider));
    match try_daemon_request(cfg, "PATCH", &path, Some(&patch), Duration::from_secs(5)) {
        Some(Ok((200, _))) => {
            match target {
                Some((t, true)) => println!("merged {provider} into {t} (override)."),
                Some((t, false)) => println!("merged {provider} into {t}."),
                None => println!("unmerged {provider}."),
            }
            return Ok(());
        }
        Some(Ok((status, reply))) => anyhow::bail!("{}", api_error(&reply, status)),
        Some(Err(_)) | None => {}
    }

    let srv = cfg
        .servers
        .iter_mut()
        .find(|s| s.name == provider)
        .ok_or_else(|| anyhow::anyhow!("no server {provider}"))?;
    match target {
        Some((t, ov)) => {
            srv.merge_into = Some(t.to_string());
            srv.merge_override = ov;
        }
        None => {
            srv.merge_into = None;
            srv.merge_override = false;
        }
    }
    cfg.validate_merges()?;
    cli::write_config(cfg)?;
    match target {
        Some((t, true)) => println!("merged {provider} into {t} (override) in loom.json."),
        Some((t, false)) => println!("merged {provider} into {t} in loom.json."),
        None => println!("unmerged {provider} in loom.json."),
    }
    Ok(())
}

fn server_login(cfg: &config::Config, name: &str, no_open: bool) -> Result<()> {
    if let Some(srv) = cfg.server(name) {
        if srv.url.is_none() {
            anyhow::bail!("{name}: login needs an http or sse server");
        }
    }
    let path = format!("/api/servers/{}/login", percent_encode(name));
    let reply = daemon_ok(
        cfg,
        "POST",
        &path,
        Some(&json!({})),
        Duration::from_secs(20),
    )?;
    let auth_url = reply
        .get("url")
        .or_else(|| reply.get("loginUrl"))
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("daemon did not return a login URL"))?;
    println!("login url: {auth_url}");
    if !no_open {
        let _ = open_in_browser(auth_url);
    }
    println!(
        "sign in once in your browser — loom shares the authenticated session across all MCP clients and CLI."
    );
    Ok(())
}

fn open_in_browser(url: &str) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", url])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        return Ok(());
    }
    #[allow(unreachable_code)]
    Ok(())
}

fn server_logout(cfg: &mut config::Config, name: &str) -> Result<()> {
    let path = format!("/api/servers/{}/auth", percent_encode(name));
    match try_daemon_request(cfg, "DELETE", &path, None, Duration::from_secs(5)) {
        Some(Ok((200, _))) => {
            println!("signed out {name} (cleared stored credentials).");
            return Ok(());
        }
        Some(Ok((status, reply))) => anyhow::bail!("{}", api_error(&reply, status)),
        Some(Err(_)) | None => {}
    }

    let srv = cfg
        .servers
        .iter_mut()
        .find(|s| s.name == name)
        .ok_or_else(|| anyhow::anyhow!("no server {name}"))?;
    srv.headers
        .retain(|k, _| !k.eq_ignore_ascii_case("authorization"));
    let url = srv.url.clone();
    cli::write_config(cfg)?;
    if let Ok(store) = Store::open_default() {
        let _ = store.remove(name);
        if let Some(u) = url.as_deref() {
            let _ = store.added(name, u);
        }
    }
    println!("signed out {name} (cleared stored credentials in loom.json).");
    Ok(())
}

fn auth_cmd(cmd: AuthCmd) -> Result<()> {
    let cfg = cli::read_config()?;
    match cmd {
        AuthCmd::Status { json: as_json } => {
            let reply = match try_daemon_request(
                &cfg,
                "GET",
                "/api/auth/status",
                None,
                Duration::from_secs(5),
            ) {
                Some(Ok((200, val))) => val,
                _ => offline_auth_status(&cfg),
            };
            if as_json {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                println!("{}", cli_output::format_auth_status(&reply));
            }
            Ok(())
        }
    }
}

fn offline_auth_status(cfg: &config::Config) -> Value {
    let auths = Store::open_default()
        .and_then(|s| s.statuses())
        .unwrap_or_default();
    let servers: Vec<Value> = cfg
        .servers
        .iter()
        .map(|s| {
            let transport = match s.resolved_transport() {
                config::Transport::Stdio => "stdio",
                config::Transport::Http => "http",
                config::Transport::Sse => "sse",
                config::Transport::Cli => "cli",
            };
            let has_auth_hdr = s
                .headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("authorization"));
            let (state, expires_at, error) = match auths.iter().find(|a| a.name == s.name) {
                Some(rec) if rec.auth == "needed" && has_auth_hdr => {
                    ("signed-in".to_string(), rec.expires_at, rec.error.clone())
                }
                Some(rec) => (rec.auth.clone(), rec.expires_at, rec.error.clone()),
                None if s.url.is_some() => (
                    if has_auth_hdr { "signed-in" } else { "needed" }.to_string(),
                    None,
                    None,
                ),
                None => ("none".to_string(), None, None),
            };
            let mut row = json!({
                "name": s.name,
                "transport": transport,
                "state": state,
            });
            if let Some(url) = &s.url {
                row["url"] = Value::String(url.clone());
            }
            if let Some(exp) = expires_at {
                row["expiresAt"] = json!(exp);
            }
            if let Some(err) = error {
                row["error"] = Value::String(err);
            }
            row
        })
        .collect();
    json!({ "servers": servers })
}

fn server_enhance(cfg: &mut config::Config, args: ServerEnhanceArgs) -> Result<()> {
    if cfg.server(&args.name).is_none() {
        anyhow::bail!("no server {}", args.name);
    }
    let mut enh = cfg.enhance_for(&args.name);
    if let Some(v) = args.normalize_output {
        enh.normalize_structured_output = v;
    }
    if let Some(v) = args.guard_destructive {
        enh.guard_destructive = v;
    }
    if let Some(v) = args.poll_secs {
        enh.poll_secs = (v > 0).then_some(v);
    }
    if let Some(v) = args.cache_ttl {
        enh.cache_ttl_secs = (v > 0).then_some(v);
    }
    if let Some(v) = args.max_retries {
        enh.max_retries = v;
    }
    if let Some(v) = args.max_concurrency {
        enh.max_concurrency = (v > 0).then_some(v);
    }
    if let Some(v) = args.rate_limit {
        enh.rate_limit_rpm = (v > 0).then_some(v);
    }
    if let Some(v) = args.call_secs {
        enh.call_secs = (v > 0).then_some(v);
    }
    if let Some(ref mode_str) = args.catalog_mode {
        enh.catalog_mode = cli::parse_catalog_mode(mode_str)?;
    }
    if let Some(ref csv) = args.include_tools {
        enh.include_tools = cli::parse_glob_csv(csv);
    }
    if let Some(ref csv) = args.exclude_tools {
        enh.exclude_tools = cli::parse_glob_csv(csv);
    }

    let path = format!("/api/servers/{}", percent_encode(&args.name));
    let mut patch = json!({ "enhance": enh });
    // Explicitly send shaping fields when passed on the CLI so clearing
    // (`--catalog-mode full`, `--include-tools ""`, `--exclude-tools ""`)
    // overrides existing values in `PATCH /api/servers/:name`.
    if args.catalog_mode.is_some() {
        patch["enhance"]["catalogMode"] = json!(enh.catalog_mode);
    }
    if args.include_tools.is_some() {
        patch["enhance"]["includeTools"] = json!(enh.include_tools);
    }
    if args.exclude_tools.is_some() {
        patch["enhance"]["excludeTools"] = json!(enh.exclude_tools);
    }
    if args.call_secs.is_some() {
        patch["callSecs"] = json!(enh.call_secs);
    }
    if args.poll_secs.is_some() {
        patch["pollSecs"] = json!(enh.poll_secs);
    }

    match try_daemon_request(cfg, "PATCH", &path, Some(&patch), Duration::from_secs(5)) {
        Some(Ok((200, _))) => {
            println!("updated enhancements for {}", args.name);
            return Ok(());
        }
        Some(Ok((status, reply))) => {
            let err = api_error(&reply, status);
            anyhow::bail!("{err}");
        }
        Some(Err(_)) | None => {}
    }

    if enh.is_empty() {
        cfg.remove_enhancements(&args.name);
    } else {
        cfg.enhancements.insert(args.name.clone(), enh);
    }
    cli::write_config(cfg)?;
    println!("updated enhancements for {} in loom.json", args.name);
    Ok(())
}

fn tool_cmd(cmd: ToolCmd) -> Result<()> {
    let mut cfg = cli::read_config()?;
    let (server, tool, policy) = match cmd {
        ToolCmd::Enable { server, tool } => {
            if cfg.server(&server).is_none() {
                anyhow::bail!("no server {server}");
            }
            let mut p = cfg
                .enhance_for(&server)
                .tools
                .get(&tool)
                .cloned()
                .unwrap_or_default();
            p.enabled = Some(true);
            (server, tool, p)
        }
        ToolCmd::Disable { server, tool } => {
            if cfg.server(&server).is_none() {
                anyhow::bail!("no server {server}");
            }
            let mut p = cfg
                .enhance_for(&server)
                .tools
                .get(&tool)
                .cloned()
                .unwrap_or_default();
            p.enabled = Some(false);
            (server, tool, p)
        }
        ToolCmd::Policy(args) => apply_tool_policy_args(&cfg, args)?,
    };

    let path = format!(
        "/api/servers/{}/tools/{}/policy",
        percent_encode(&server),
        percent_encode(&tool)
    );
    let body = serde_json::to_value(&policy)?;
    match try_daemon_request(&cfg, "POST", &path, Some(&body), Duration::from_secs(5)) {
        Some(Ok((200, _))) => {
            println!("updated policy for {server} {tool}");
            return Ok(());
        }
        Some(Ok((status, reply))) => {
            anyhow::bail!("{}", api_error(&reply, status));
        }
        Some(Err(_)) | None => {}
    }

    let enh = cfg.enhance_for_mut(&server);
    if policy.is_empty() {
        enh.tools.remove(&tool);
    } else {
        enh.tools.insert(tool.clone(), policy);
    }
    if enh.is_empty() {
        cfg.remove_enhancements(&server);
    }
    cli::write_config(&cfg)?;
    println!("updated policy for {server} {tool} in loom.json");
    Ok(())
}

fn apply_tool_policy_args(
    cfg: &config::Config,
    args: ToolPolicyArgs,
) -> Result<(String, String, ToolPolicy)> {
    if cfg.server(&args.server).is_none() {
        anyhow::bail!("no server {}", args.server);
    }
    let mut p = cfg
        .enhance_for(&args.server)
        .tools
        .get(&args.tool)
        .cloned()
        .unwrap_or_default();
    if let Some(v) = args.enabled {
        p.enabled = Some(v);
    }
    if let Some(v) = args.alias {
        p.alias = (!v.trim().is_empty()).then_some(v);
    }
    if let Some(v) = args.title {
        p.title = (!v.trim().is_empty()).then_some(v);
    }
    if let Some(v) = args.description {
        p.description = (!v.trim().is_empty()).then_some(v);
    }
    if let Some(v) = args.require_confirm {
        p.require_confirm = v;
    }
    if let Some(v) = args.cache_ttl {
        p.cache_ttl_secs = (v > 0).then_some(v);
    }
    if let Some(ref raw) = args.default_args {
        p.default_args = cli::parse_json_object_map(raw, "--default-args")?;
    }
    if let Some(ref raw) = args.fixed_args {
        p.fixed_args = cli::parse_json_object_map(raw, "--fixed-args")?;
    }
    if args.read_only.is_some()
        || args.destructive.is_some()
        || args.idempotent.is_some()
        || args.open_world.is_some()
    {
        let mut ann = p
            .annotations
            .take()
            .unwrap_or_else(ToolAnnotationsOverride::default);
        if let Some(v) = args.read_only {
            ann.read_only_hint = Some(v);
        }
        if let Some(v) = args.destructive {
            ann.destructive_hint = Some(v);
        }
        if let Some(v) = args.idempotent {
            ann.idempotent_hint = Some(v);
        }
        if let Some(v) = args.open_world {
            ann.open_world_hint = Some(v);
        }
        p.annotations = (!ann.is_empty()).then_some(ann);
    }
    Ok((args.server, args.tool, p))
}

const CALL_HELP: &str = "\
usage: loom call [--dry-run] [--async] [--json OBJ|@FILE|-] [--output text|json|raw] [--max-chars N] [--no-truncate] [--yes] <server> [<tool> [flags]]

  --dry-run      validate flags and guard policy against live schema without calling backend
  --async        run as a proxy-managed async task and print taskId
  --json         base arguments under the flags: a JSON object, @file, or - for stdin
  --output       text (default), json (raw MCP result / structured JSON errors), or raw (piping)
  --max-chars    spill output larger than N chars to a private file (0 = unlimited; default 24000 for text)
  --no-truncate  never truncate output
  --yes          confirm execution for destructive or confirm-guarded tools

Direct shorthand: `loom <server> [<tool> [flags]]` routes directly when `<server>` is configured.
`loom call <server>` prints the live tools of that server.
`loom call <server> <tool> --help` prints that tool's live flags from its current schema.
exit codes: 0 done, 1 the tool reported an error, 2 refused, 3 daemon or backend unreachable";

fn external_cmd(words: &[String]) -> i32 {
    let Some(first) = words.first() else {
        eprintln!("loom: missing command. Run `loom --help`.");
        return 2;
    };
    let cfg = cli::read_config().unwrap_or_default();
    let names: Vec<&str> = cfg.servers.iter().map(|s| s.name.as_str()).collect();
    match commands::match_name(first, names) {
        Match::Found(matched) => {
            if let Some(srv) = cfg.server(matched) {
                if !srv.enabled {
                    eprintln!(
                        "loom: server '{matched}' is disabled; enable it with `loom server enable {matched}`."
                    );
                    return 2;
                }
            }
            return route_call_words(words);
        }
        Match::Ambiguous(both) => {
            eprintln!("loom: '{first}' could be {}.", both.join(" or "));
            return 2;
        }
        Match::None => {}
    }

    // Also check a running daemon in case a server exists outside local config.
    if let Some(Ok((200, reply))) = try_daemon_request(
        &cfg,
        "GET",
        "/api/servers",
        None,
        Duration::from_millis(500),
    ) {
        let daemon_names: Vec<&str> = reply
            .get("servers")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|s| s.get("enabled").and_then(Value::as_bool) != Some(false))
            .filter_map(|s| s.get("name").and_then(Value::as_str))
            .collect();
        if matches!(commands::match_name(first, daemon_names), Match::Found(_)) {
            return route_call_words(words);
        }
    }

    eprintln!(
        "loom: unknown command '{first}'. Run `loom --help` for built-in commands or `loom server list` for configured servers."
    );
    let mut candidates: Vec<&str> = BUILTIN_COMMANDS.to_vec();
    for s in &cfg.servers {
        candidates.push(s.name.as_str());
    }
    if let Some(sug) = commands::suggest(first, candidates) {
        eprintln!("did you mean `{sug}`?");
    }
    2
}

fn route_call_words(words: &[String]) -> i32 {
    let split = match cli::split_call(words) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("loom: {e}");
            return 2;
        }
    };
    call(split)
}

fn call(mut words: cli::CallWords) -> i32 {
    if let Err(e) = cli::extract_trailing_call_opts(&mut words) {
        eprintln!("loom: {e}");
        return 2;
    }
    let error_mode = cli::peek_output_mode(words.output.as_deref(), &words.argv);
    let cli::CallWords {
        json: json_arg,
        output,
        yes,
        dry_run,
        async_call,
        max_chars,
        no_truncate,
        help,
        server,
        tool,
        mut argv,
    } = words;
    if help && !tool.is_empty() {
        argv.push("--help".into());
    }
    let base = match json_arg.as_deref().map(read_json_arg).transpose() {
        Ok(base) => base,
        Err(e) => {
            let reply = json!({"kind": "bad_value", "error": format!("--json: {e}")});
            emit_call_error(&reply, 400, 2, error_mode, &server, &tool);
            return 2;
        }
    };
    let cfg = cli::read_config().unwrap_or_else(|e| {
        eprintln!("loom: {e}");
        Default::default()
    });
    let timeout = Duration::from_secs(cfg.call_secs_for(&server) + 15);

    let send_call = |call_argv: &[String], confirmed: bool| {
        let mut body = json!({
            "server": server,
            "tool": tool,
            "argv": call_argv,
            "confirmed": confirmed,
            "dryRun": dry_run,
            "async": async_call,
            "source": "cli",
        });
        if let Some(base) = &base {
            body["json"] = base.clone();
        }
        daemon_request(&cfg, "POST", "/api/call", Some(&body), timeout)
    };

    let (mut status, mut reply) = match send_call(&argv, yes) {
        Ok(r) => r,
        Err(e) => {
            let reply = json!({"kind": "daemon_unreachable", "error": e.to_string()});
            emit_call_error(&reply, 0, 3, error_mode, &server, &tool);
            return 3;
        }
    };

    // Support thin tool shim invocations like `docs-delete-doc --id 1 --yes`,
    // `docs-delete-doc --id 1 -y`, and open-schema destructive tools
    // (`docs-purge-open --yes`): if the call was refused before executing
    // anything (422 unknown_flag `yes`, 422 bad_value on `-y`, or 403
    // `confirm_required`), strip `--yes`/`-y` and retry with `confirmed: true`.
    let has_trailing_yes = argv.iter().any(|a| a == "--yes" || a == "-y");
    let retry_confirmed = !yes
        && has_trailing_yes
        && match (status, reply.get("kind").and_then(Value::as_str)) {
            (403, Some("confirm_required")) => true,
            (422, Some("unknown_flag")) => reply.get("flag").and_then(Value::as_str) == Some("yes"),
            (422, Some("bad_value")) => argv.iter().any(|a| a == "-y"),
            _ => false,
        };
    if retry_confirmed {
        let stripped: Vec<String> = argv
            .iter()
            .filter(|a| *a != "--yes" && *a != "-y")
            .cloned()
            .collect();
        match send_call(&stripped, true) {
            Ok(r) => {
                status = r.0;
                reply = r.1;
            }
            Err(e) => {
                let reply = json!({"kind": "daemon_unreachable", "error": e.to_string()});
                emit_call_error(&reply, 0, 3, error_mode, &server, &tool);
                return 3;
            }
        }
    }

    match status {
        200 => {}
        401 | 502 => {
            emit_call_error(&reply, status, 3, error_mode, &server, &tool);
            return 3;
        }
        _ => {
            emit_call_error(&reply, status, 2, error_mode, &server, &tool);
            return 2;
        }
    }
    if let Some(help) = reply.get("help").and_then(Value::as_str) {
        println!("{help}");
        return 0;
    }
    let out_name = reply
        .get("output")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(output);
    let mode = out_name
        .as_deref()
        .and_then(OutputMode::parse)
        .unwrap_or(OutputMode::Text);

    if reply.get("dryRun").and_then(Value::as_bool) == Some(true) {
        println!("{}", cli_output::format_dry_run(&reply, mode));
        return 0;
    }
    if reply.get("async").and_then(Value::as_bool) == Some(true) {
        println!("{}", cli_output::format_async_started(&reply, mode));
        return 0;
    }

    let result = reply.get("result").cloned().unwrap_or(Value::Null);
    let failed = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let rendered = commands::format_call_result(&result, mode);
    let limited = apply_cli_output_limit(rendered, mode, max_chars, no_truncate, &server, &tool);
    if failed && mode == OutputMode::Text {
        eprintln!("{limited}");
    } else {
        println!("{limited}");
    }
    i32::from(failed)
}

fn emit_call_error(
    reply: &Value,
    status: u16,
    exit_code: i32,
    mode: OutputMode,
    server: &str,
    tool: &str,
) {
    if mode == OutputMode::Json {
        eprintln!(
            "{}",
            cli_output::format_call_error_json(reply, status, exit_code, server, tool)
        );
    } else {
        eprintln!("{}", cli_output::format_call_error_text(reply, status));
    }
}

fn apply_cli_output_limit(
    rendered: String,
    mode: OutputMode,
    max_chars: Option<usize>,
    no_truncate: bool,
    server: &str,
    tool: &str,
) -> String {
    let env_val = std::env::var(cli::MAX_OUTPUT_CHARS_ENV).ok();
    let limit = cli_output::resolve_max_chars(mode, max_chars, no_truncate, env_val.as_deref());
    cli_output::apply_output_limit(
        rendered,
        mode,
        limit,
        &config::state_dir(),
        server,
        if tool.is_empty() { "output" } else { tool },
    )
}

fn search_cmd(query: &str, server: Option<String>, limit: usize, as_json: bool) -> Result<()> {
    let cfg = cli::read_config()?;
    let mut qs = vec![
        format!("q={}", percent_encode(query)),
        format!("limit={}", limit.clamp(1, 100)),
    ];
    if let Some(s) = server.filter(|s| !s.is_empty()) {
        qs.push(format!("server={}", percent_encode(&s)));
    }
    let path = format!("/api/search?{}", qs.join("&"));
    let reply = daemon_ok(&cfg, "GET", &path, None, Duration::from_secs(30))?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    } else {
        println!("{}", cli_output::format_search_results(&reply));
    }
    Ok(())
}

fn tools_cmd(server: Option<String>, all: bool, compact: bool, as_json: bool) -> Result<()> {
    let cfg = cli::read_config()?;
    let mut qs = Vec::new();
    if let Some(s) = server {
        qs.push(format!("server={}", percent_encode(&s)));
    }
    if all {
        qs.push("includeDisabled=true".into());
    }
    let path = if qs.is_empty() {
        "/api/tools".to_string()
    } else {
        format!("/api/tools?{}", qs.join("&"))
    };
    let reply = daemon_ok(&cfg, "GET", &path, None, Duration::from_secs(30))?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    } else {
        let tools = reply
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if compact {
            println!("{}", cli_output::format_tools_compact(&tools));
        } else {
            println!("{}", cli_output::format_tools_table(&tools));
        }
    }
    Ok(())
}

fn skill_cmd(server: Option<String>, as_json: bool) -> Result<()> {
    let cfg = cli::read_config()?;
    let path = match server.as_deref().filter(|s| !s.is_empty()) {
        Some(s) => format!("/api/skill?server={}", percent_encode(s)),
        None => "/api/skill".to_string(),
    };
    let reply = match try_daemon_request(&cfg, "GET", &path, None, Duration::from_secs(5)) {
        Some(Ok((200, val))) => val,
        _ => cli_output::format_offline_skill(&cfg, &config::state_dir(), server.as_deref()),
    };
    if as_json {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    } else {
        let md = reply.get("markdown").and_then(Value::as_str).unwrap_or("");
        println!("{md}");
    }
    Ok(())
}

fn resource_cmd(cmd: ResourceCmd) -> Result<()> {
    let cfg = cli::read_config()?;
    match cmd {
        ResourceCmd::List {
            server,
            server_opt,
            json: as_json,
        } => {
            let server = server.or(server_opt);
            let path = match server.as_deref().filter(|s| !s.is_empty()) {
                Some(s) => format!("/api/resources?server={}", percent_encode(s)),
                None => "/api/resources".to_string(),
            };
            let reply = daemon_ok(&cfg, "GET", &path, None, Duration::from_secs(30))?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                let items = reply
                    .get("resources")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                println!("{}", cli_output::format_resources_list(&items));
            }
            Ok(())
        }
        ResourceCmd::Templates {
            server,
            server_opt,
            json: as_json,
        } => {
            let server = server.or(server_opt);
            let path = match server.as_deref().filter(|s| !s.is_empty()) {
                Some(s) => format!("/api/resource-templates?server={}", percent_encode(s)),
                None => "/api/resource-templates".to_string(),
            };
            let reply = daemon_ok(&cfg, "GET", &path, None, Duration::from_secs(30))?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                let items = reply
                    .get("resourceTemplates")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                println!("{}", cli_output::format_resource_templates_list(&items));
            }
            Ok(())
        }
        ResourceCmd::Read {
            uri,
            server,
            output,
            max_chars,
            no_truncate,
        } => {
            let mode = OutputMode::parse(&output)
                .ok_or_else(|| anyhow::anyhow!("--output is text, json, or raw, not {output}"))?;
            let mut body = json!({ "uri": uri, "source": "cli" });
            if let Some(s) = server.as_deref().filter(|s| !s.is_empty()) {
                body["server"] = json!(s);
            }
            let reply = daemon_ok(
                &cfg,
                "POST",
                "/api/resources/read",
                Some(&body),
                Duration::from_secs(cfg.call_secs + 15),
            )?;
            let result = reply.get("result").unwrap_or(&reply);
            let rendered = cli_output::format_resource_read(result, mode);
            let srv_label = server.as_deref().unwrap_or("resource");
            let limited =
                apply_cli_output_limit(rendered, mode, max_chars, no_truncate, srv_label, "read");
            println!("{limited}");
            Ok(())
        }
    }
}

fn prompt_cmd(cmd: PromptCmd) -> Result<()> {
    let cfg = cli::read_config()?;
    match cmd {
        PromptCmd::List {
            server,
            server_opt,
            json: as_json,
        } => {
            let server = server.or(server_opt);
            let path = match server.as_deref().filter(|s| !s.is_empty()) {
                Some(s) => format!("/api/prompts?server={}", percent_encode(s)),
                None => "/api/prompts".to_string(),
            };
            let reply = daemon_ok(&cfg, "GET", &path, None, Duration::from_secs(30))?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                let items = reply
                    .get("prompts")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                println!("{}", cli_output::format_prompts_list(&items));
            }
            Ok(())
        }
        PromptCmd::Get {
            server,
            name,
            args,
            json_args,
            output,
            max_chars,
            no_truncate,
        } => {
            let mode = OutputMode::parse(&output)
                .ok_or_else(|| anyhow::anyhow!("--output is text, json, or raw, not {output}"))?;
            let mut merged = match json_args.as_deref() {
                Some(raw) => read_json_arg(raw)?.as_object().cloned().unwrap_or_default(),
                None => serde_json::Map::new(),
            };
            for pair in &args {
                let (k, v) = pair
                    .split_once('=')
                    .ok_or_else(|| anyhow::anyhow!("--arg {pair}: expected KEY=VALUE"))?;
                if k.is_empty() {
                    anyhow::bail!("--arg {pair}: empty key");
                }
                merged.insert(k.to_string(), Value::String(v.to_string()));
            }
            let mut body = json!({
                "server": server,
                "name": name,
                "source": "cli",
            });
            if !merged.is_empty() {
                body["arguments"] = Value::Object(merged);
            }
            let reply = daemon_ok(
                &cfg,
                "POST",
                "/api/prompts/get",
                Some(&body),
                Duration::from_secs(cfg.call_secs_for(&server) + 15),
            )?;
            let result = reply.get("result").unwrap_or(&reply);
            let rendered = cli_output::format_prompt_get(result, mode);
            let limited =
                apply_cli_output_limit(rendered, mode, max_chars, no_truncate, &server, &name);
            println!("{limited}");
            Ok(())
        }
    }
}

fn task_cmd(cmd: TaskCmd) -> Result<i32> {
    let cfg = cli::read_config()?;
    match cmd {
        TaskCmd::List { json: as_json } => {
            let reply = daemon_ok(&cfg, "GET", "/api/tasks", None, Duration::from_secs(10))?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                let tasks = reply
                    .get("tasks")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                println!("{}", cli_output::format_tasks_list(&tasks));
            }
            Ok(0)
        }
        TaskCmd::Get { id, json: as_json } => {
            let path = format!("/api/tasks/{}", percent_encode(&id));
            let reply = daemon_ok(&cfg, "GET", &path, None, Duration::from_secs(10))?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                println!("{}", cli_output::format_task_detail(&reply));
            }
            Ok(0)
        }
        TaskCmd::Wait {
            id,
            timeout,
            output,
            max_chars,
            no_truncate,
        } => {
            let mode = OutputMode::parse(&output)
                .ok_or_else(|| anyhow::anyhow!("--output is text, json, or raw, not {output}"))?;
            let clamped = timeout.clamp(1, 300);
            let path = format!("/api/tasks/{}/wait", percent_encode(&id));
            let reply = daemon_ok(
                &cfg,
                "POST",
                &path,
                Some(&json!({ "timeoutSecs": clamped })),
                Duration::from_secs(clamped + 15),
            )?;
            let timed_out = reply
                .get("timedOut")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let status = reply
                .pointer("/task/status")
                .and_then(Value::as_str)
                .unwrap_or("working");
            let server = reply
                .pointer("/task/server")
                .and_then(Value::as_str)
                .unwrap_or("task");
            let tool = reply
                .pointer("/task/tool")
                .and_then(Value::as_str)
                .unwrap_or(&id);

            if mode == OutputMode::Json {
                let rendered = serde_json::to_string_pretty(&reply)?;
                let limited =
                    apply_cli_output_limit(rendered, mode, max_chars, no_truncate, server, tool);
                println!("{limited}");
                let is_err = reply
                    .pointer("/result/isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                return Ok(i32::from(timed_out || status != "completed" || is_err));
            }
            if timed_out {
                eprintln!(
                    "loom: task {id} is still working after {clamped}s; run `loom task wait {id}` again."
                );
                return Ok(1);
            }
            if let Some(result) = reply.get("result").filter(|v| !v.is_null()) {
                let failed = result
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let rendered = commands::format_call_result(result, mode);
                let limited =
                    apply_cli_output_limit(rendered, mode, max_chars, no_truncate, server, tool);
                if failed && mode == OutputMode::Text {
                    eprintln!("{limited}");
                } else {
                    println!("{limited}");
                }
                return Ok(i32::from(failed || status != "completed"));
            }
            let err = reply
                .get("error")
                .and_then(Value::as_str)
                .or_else(|| reply.pointer("/task/statusMessage").and_then(Value::as_str))
                .unwrap_or("task did not complete");
            eprintln!("loom: task {id} ({status}): {err}");
            Ok(1)
        }
        TaskCmd::Cancel { id, json: as_json } => {
            let path = format!("/api/tasks/{}/cancel", percent_encode(&id));
            let reply = daemon_ok(
                &cfg,
                "POST",
                &path,
                Some(&json!({})),
                Duration::from_secs(10),
            )?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                let status = reply
                    .pointer("/task/status")
                    .and_then(Value::as_str)
                    .unwrap_or("cancelled");
                println!("cancelled {id} ({status})");
            }
            Ok(0)
        }
    }
}

fn describe_cmd(server: &str, tool: &str, as_json: bool) -> Result<()> {
    let cfg = cli::read_config()?;
    let path = format!(
        "/api/tools/{}/{}",
        percent_encode(server),
        percent_encode(tool)
    );
    let reply = daemon_ok(&cfg, "GET", &path, None, Duration::from_secs(30))?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    } else {
        println!("{}", cli_output::format_describe(&reply));
    }
    Ok(())
}

fn inspect_cmd(server: &str, as_json: bool) -> Result<()> {
    let cfg = cli::read_config()?;
    let path = format!("/api/servers/{}", percent_encode(server));
    let reply = daemon_ok(&cfg, "GET", &path, None, Duration::from_secs(30))?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    } else {
        println!("{}", cli_output::format_inspect(&reply));
    }
    Ok(())
}

fn logs_cmd(server: Option<String>, limit: usize, as_json: bool) -> Result<()> {
    let cfg = cli::read_config()?;
    let mut qs = vec![format!("limit={limit}")];
    if let Some(s) = server {
        qs.push(format!("server={}", percent_encode(&s)));
    }
    let path = format!("/api/traces?{}", qs.join("&"));
    let reply = daemon_ok(&cfg, "GET", &path, None, Duration::from_secs(10))?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    } else {
        let traces = reply
            .get("traces")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        println!("{}", cli_output::format_logs(&traces));
    }
    Ok(())
}

fn shims_cmd(cmd: ShimsCmd) -> Result<()> {
    let cfg = cli::read_config()?;
    let dir = cfg.resolved_shims_dir(&config::state_dir());
    match cmd {
        ShimsCmd::Path => {
            println!("{}", shims::path_export(&dir));
            Ok(())
        }
        ShimsCmd::Clean => {
            let removed = shims::clean(&dir)?;
            println!(
                "removed {removed} loom-managed shim(s) from {}",
                dir.display()
            );
            Ok(())
        }
        ShimsCmd::Sync { json: as_json } => {
            let reply = daemon_ok(
                &cfg,
                "POST",
                "/api/shims/sync",
                Some(&json!({})),
                Duration::from_secs(30),
            )?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                println!("{}", cli_output::format_shims_list(&reply));
            }
            Ok(())
        }
        ShimsCmd::Mode {
            mode,
            json: as_json,
        } => {
            let parsed = cli::parse_shim_mode(&mode)?;
            match try_daemon_request(
                &cfg,
                "POST",
                "/api/shims/sync",
                Some(&json!({ "mode": parsed })),
                Duration::from_secs(30),
            ) {
                Some(Ok((200, reply))) => {
                    if as_json {
                        println!("{}", serde_json::to_string_pretty(&reply)?);
                    } else {
                        println!("{}", cli_output::format_shims_list(&reply));
                    }
                    return Ok(());
                }
                Some(Ok((status, reply))) => anyhow::bail!("{}", api_error(&reply, status)),
                Some(Err(_)) | None => {}
            }

            let mut cfg = cfg;
            cfg.shim_mode = Some(parsed);
            cfg.auto_shims = parsed != config::ShimMode::Off;
            cli::write_config(&cfg)?;
            if parsed == config::ShimMode::Off {
                let _ = shims::clean(&dir);
            }
            let report = offline_shims_report(&dir, cfg.effective_shim_mode());
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "set shim mode to {} in {}.",
                    parsed.as_str(),
                    config::config_path().display()
                );
            }
            Ok(())
        }
        ShimsCmd::List { json: as_json } => {
            let reply =
                match try_daemon_request(&cfg, "GET", "/api/shims", None, Duration::from_secs(5)) {
                    Some(Ok((200, val))) => val,
                    _ => offline_shims_report(&dir, cfg.effective_shim_mode()),
                };
            if as_json {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                println!("{}", cli_output::format_shims_list(&reply));
            }
            Ok(())
        }
    }
}

fn offline_shims_report(dir: &std::path::Path, mode: config::ShimMode) -> Value {
    let mut entries = Vec::new();
    if let Ok(read_dir) = std::fs::read_dir(dir) {
        let mut names: Vec<String> = read_dir
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if !p.is_file() {
                    return None;
                }
                let text = std::fs::read_to_string(&p).ok()?;
                if !text
                    .lines()
                    .take(3)
                    .any(|l| l.trim() == shims::MANAGED_MARKER)
                {
                    return None;
                }
                p.file_name()?.to_str().map(str::to_string)
            })
            .collect();
        names.sort();
        for name in names {
            entries.push(json!({
                "name": name,
                "kind": "shim",
                "server": "",
                "command": format!("(disk) {name}"),
            }));
        }
    }
    json!({
        "dir": dir.display().to_string(),
        "autoShims": mode != config::ShimMode::Off,
        "shimMode": mode,
        "pathExport": shims::path_export(dir),
        "shims": entries,
    })
}

fn complete_cmd(words: &[String]) {
    let Ok(cfg) = cli::read_config() else {
        return;
    };
    let body = json!({ "words": words });
    let Some(Ok((200, reply))) = try_daemon_request(
        &cfg,
        "POST",
        "/api/complete",
        Some(&body),
        Duration::from_millis(800),
    ) else {
        return;
    };
    if let Some(cands) = reply.get("candidates").and_then(Value::as_array) {
        let out = cli_output::format_completion_candidates(cands);
        if !out.is_empty() {
            println!("{out}");
        }
    }
}

fn read_json_arg(arg: &str) -> Result<Value> {
    let text = match arg {
        "-" => std::io::read_to_string(std::io::stdin())?,
        _ if arg.starts_with('@') => std::fs::read_to_string(&arg[1..])?,
        _ => arg.to_string(),
    };
    let value: Value = serde_json::from_str(&text)?;
    anyhow::ensure!(value.is_object(), "expected a JSON object");
    Ok(value)
}

fn read_token() -> Option<String> {
    std::fs::read_to_string(config::token_path())
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

fn try_daemon_request(
    cfg: &config::Config,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> Option<Result<(u16, Value)>> {
    let token = read_token()?;
    Some(http_json(
        method,
        &listen_of(cfg),
        path,
        &token,
        body,
        timeout,
    ))
}

fn daemon_ok(
    cfg: &config::Config,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<Value> {
    let (status, reply) = daemon_request(cfg, method, path, body, timeout)?;
    if !(200..300).contains(&status) {
        anyhow::bail!("{}", api_error(&reply, status));
    }
    Ok(reply)
}

/// Perform a request against the running Loom.app-managed daemon.
/// Never auto-starts a standalone daemon when offline.
fn daemon_request(
    cfg: &config::Config,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<(u16, Value)> {
    let token = read_token().ok_or(DaemonOfflineError)?;
    let addr = listen_of(cfg);
    if addr.ends_with(":0") {
        return Err(DaemonOfflineError.into());
    }
    http_json(method, &addr, path, &token, body, timeout).map_err(|e| {
        if e.downcast_ref::<DaemonOfflineError>().is_some() {
            e
        } else {
            anyhow::anyhow!("the daemon at {addr} did not answer: {e}")
        }
    })
}

fn api_error(reply: &Value, status: u16) -> String {
    reply
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("daemon answered HTTP {status}"))
}

/// Plain HTTP/1.1 JSON request to the local daemon.
fn http_json(
    method: &str,
    addr: &str,
    path: &str,
    token: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<(u16, Value)> {
    use std::io::Read;
    use std::io::Write;
    let mut stream = std::net::TcpStream::connect(addr).map_err(|_| DaemonOfflineError)?;
    stream.set_read_timeout(Some(timeout))?;
    let bytes = match body {
        Some(v) => serde_json::to_vec(v)?,
        None => Vec::new(),
    };
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    stream.write_all(head.as_bytes())?;
    if !bytes.is_empty() {
        stream.write_all(&bytes)?;
    }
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
    let value = serde_json::from_slice(&buf[pos + 4..]).unwrap_or(Value::Null);
    Ok((status, value))
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn status() -> Result<()> {
    let cfg = cli::read_config()?;
    let auths = Store::open_default()
        .and_then(|s| s.statuses())
        .unwrap_or_default();
    println!("config  {}", config::config_path().display());
    println!("listen  {}", cli::daemon_addr(&cfg));
    println!("mcp     {}", cli::mcp_url(&cfg));
    println!(
        "shims   {} ({})",
        cfg.resolved_shims_dir(&config::state_dir()).display(),
        cfg.effective_shim_mode()
    );
    println!("sign in {}", sign_in_url(&cfg)?);
    println!("servers {}", cfg.servers.len());
    for s in &cfg.servers {
        let state = if s.enabled { "on" } else { "off" };
        let record = auths.iter().find(|a| a.name == s.name);
        let auth = record.map(|a| a.auth.as_str()).unwrap_or("no login");
        let expiry = record
            .filter(|a| a.auth == "signed-in")
            .map(|a| match a.expires_at {
                Some(at) => format!("  expires {}", cli_output::format_utc_timestamp(at)),
                None => "  expiry not reported".into(),
            })
            .unwrap_or_default();
        println!("  {state:<3}  {:<16} {auth}{expiry}", s.name);
    }
    Ok(())
}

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
            "raw",
            "--yes",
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
        assert_eq!(split.output.as_deref(), Some("raw"));
        assert!(split.yes);
        assert_eq!(split.json.as_deref(), Some("@a.json"));
        assert!(!split.help);
        assert_eq!(
            (split.server.as_str(), split.tool.as_str()),
            ("gh", "issue")
        );
        assert_eq!(split.argv, ["--json", "{}", "--help"]);
    }

    #[test]
    fn call_allows_omitting_tool_for_server_level_help() {
        let words: Vec<String> = ["gh"].iter().map(|s| s.to_string()).collect();
        let split = cli::split_call(&words).unwrap();
        assert_eq!(split.server, "gh");
        assert!(split.tool.is_empty());

        let words_help: Vec<String> = ["gh", "--help"].iter().map(|s| s.to_string()).collect();
        let split2 = cli::split_call(&words_help).unwrap();
        assert_eq!(split2.server, "gh");
        assert!(split2.tool.is_empty());
        assert!(split2.help);
    }

    #[test]
    fn server_shim_options_between_server_and_tool_are_parsed() {
        let words: Vec<String> = [
            "docs",
            "--yes",
            "--output",
            "raw",
            "--json=@base.json",
            "delete-item",
            "--id",
            "7",
            "--output",
            "tool-val",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let split = cli::split_call(&words).unwrap();
        assert_eq!(split.server, "docs");
        assert_eq!(split.tool, "delete-item");
        assert!(split.yes);
        assert_eq!(split.output.as_deref(), Some("raw"));
        assert_eq!(split.json.as_deref(), Some("@base.json"));
        assert_eq!(split.argv, ["--id", "7", "--output", "tool-val"]);

        let short: Vec<String> = ["docs", "-y", "delete-item", "--id", "9"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let split2 = cli::split_call(&short).unwrap();
        assert_eq!(split2.server, "docs");
        assert_eq!(split2.tool, "delete-item");
        assert!(split2.yes);
        assert_eq!(split2.argv, ["--id", "9"]);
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
                about: Some("repeats".into()),
                ..ServerConfig::blank()
            },
        )
        .unwrap();
        cli::write_config(&cfg).unwrap();
        let loaded = cli::read_config().unwrap();
        assert_eq!(loaded.servers.len(), 1);
        assert_eq!(loaded.servers[0].command.as_deref(), Some("cat"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn split_call_and_trailing_extract_support_agent_flags_and_escape_hatch() {
        let leading: Vec<String> = [
            "--dry-run",
            "--async",
            "--max-chars",
            "1024",
            "--no-truncate",
            "docs",
            "search",
            "--q",
            "rust",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let split = cli::split_call(&leading).unwrap();
        assert!(split.dry_run);
        assert!(split.async_call);
        assert_eq!(split.max_chars, Some(1024));
        assert!(split.no_truncate);
        assert_eq!(split.argv, ["--q", "rust"]);

        let trailing: Vec<String> = [
            "docs",
            "search",
            "--q",
            "rust",
            "--dry-run",
            "--max-chars=500",
            "--output",
            "json",
            "--",
            "--async",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let mut split2 = cli::split_call(&trailing).unwrap();
        cli::extract_trailing_call_opts(&mut split2).unwrap();
        assert!(split2.dry_run);
        assert!(
            !split2.async_call,
            "-- escape hatch must pass --async to tool"
        );
        assert_eq!(split2.max_chars, Some(500));
        assert_eq!(
            cli::peek_output_mode(split2.output.as_deref(), &split2.argv),
            OutputMode::Json
        );
        assert_eq!(split2.argv, ["--q", "rust", "--output", "json", "--async"]);
    }

    #[test]
    fn parse_claude_mcp_servers_filters_prefixes_and_deduplicates_projects() {
        let raw = json!({
            "mcpServers": {
                "deployhub": {"type": "http", "url": "https://deployhub.example.com/mcp"},
                "dbhub": {"type": "http", "url": "https://dbhub.example.com/mcp"},
                "dbhub-eu-prod": {"type": "http", "url": "https://dbhub-eu.example.com/mcp"},
                "analytics": {"type": "http", "url": "https://analytics.example.com/mcp", "headers": {"x-authorization": "secret-val"}}
            },
            "projects": {
                "/tmp/repo": {
                    "mcpServers": {
                        "dbhub_eu_prod": {"type": "http", "url": "https://dbhub-eu.example.com/mcp"},
                        "apidocs": {"type": "http", "url": "https://apidocs.example.com/mcp"}
                    }
                }
            }
        });
        let filtered =
            cli::parse_claude_mcp_servers(&raw, &["deployhub".into(), "dbhub".into()], false)
                .unwrap();
        let names: Vec<&str> = filtered.iter().map(|i| i.config.name.as_str()).collect();
        assert_eq!(names, vec!["dbhub", "dbhub-eu-prod", "deployhub"]);

        let all = cli::parse_claude_mcp_servers(&raw, &[], true).unwrap();
        let all_names: Vec<&str> = all.iter().map(|i| i.config.name.as_str()).collect();
        assert!(all_names.contains(&"apidocs"), "{all_names:?}");
        assert!(
            !all_names.contains(&"dbhub_eu_prod"),
            "duplicate not pruned: {all_names:?}"
        );
    }

    #[test]
    fn prompt_get_accepts_completed_arg_equals_flag_syntax() {
        let parsed = Cli::try_parse_from([
            "loom",
            "prompt",
            "get",
            "github",
            "summarize",
            "--arg=topic=rust",
            "--output",
            "json",
            "--max-chars",
            "500",
            "--no-truncate",
        ])
        .expect("clap must accept completed prompt get flags");
        match parsed.cmd {
            Command::Prompt {
                cmd:
                    PromptCmd::Get {
                        server,
                        name,
                        args,
                        output,
                        max_chars,
                        no_truncate,
                        ..
                    },
            } => {
                assert_eq!(server, "github");
                assert_eq!(name, "summarize");
                assert_eq!(args, vec!["topic=rust"]);
                assert_eq!(output, "json");
                assert_eq!(max_chars, Some(500));
                assert!(no_truncate);
            }
            _ => panic!("expected PromptCmd::Get"),
        }
    }
}
