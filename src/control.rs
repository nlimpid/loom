//! `POST /api/call`: one CLI call, one request, one server.
//!
//! `/mcp`'s `tools/call` takes JSON arguments. Turning `--title bug` into
//! arguments needs the tool's schema, and a CLI holding only `/mcp` would
//! have to list every server first. This route takes the words as typed
//! and binds them in the daemon, against the named server's schema, so
//! the CLI makes one request and only that server is started or listed.
//!
//! ```text
//! POST /api/call  {"server": "github", "tool": "create-issue",
//!                  "argv": ["--title", "bug"], "json": {...}?}
//! 200 {"result": <tools/call result>, "output": "json"?}
//! 200 {"help": "…"}
//! 401 {"error": "…"}                    no or wrong token (server.rs checks it)
//! 404 {"error": "…", "serving": [...]}  unknown server or tool
//! 422 {"error": "…", "kind": "unknown_flag" | "missing" | "bad_value" | "ambiguous",
//!      "flag": "limt", "suggest": "limit", "removed": false}
//! 502 {"error": "…"}                    the backend could not be reached
//! ```
//!
//! Accept on cache, refuse on fresh: a call binds against the cached list,
//! and a refusal is made only after listing that server again. A list
//! that fails is a 502, never a call made without a schema. A tool call
//! is never resent, including after a 401 whose token was refreshed: the
//! refresh stands, and the caller sees the refusal.

use serde::Deserialize;
use serde_json::json;
use serde_json::Value;

use crate::commands::Bound;
use crate::commands::FlagError;
use crate::commands::Match;
use crate::commands::{self};
use crate::config::Config;
use crate::config::ServerConfig;
use crate::config::{self};
use crate::pool::ExposedTool;
use crate::pool::Pool;
use crate::pool::{self};
use crate::store::Store;

#[derive(Debug, Deserialize)]
struct CallBody {
    server: String,
    tool: String,
    #[serde(default)]
    argv: Vec<String>,
    #[serde(default)]
    json: Option<Value>,
}

/// Run one call. Returns the HTTP status and the JSON body.
pub async fn call(pool: &Pool, body: &[u8]) -> (u16, Value) {
    let body: CallBody = match serde_json::from_slice(body) {
        Ok(b) => b,
        Err(e) => return (400, json!({"error": format!("invalid call: {e}")})),
    };
    let servers: Vec<String> = pool
        .server_abouts()
        .await
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    let server = match commands::match_name(&body.server, servers.iter().map(String::as_str)) {
        Match::Found(s) => s.to_string(),
        Match::Ambiguous(both) => {
            return (
                422,
                json!({"error": format!("{} could be {}", body.server, both.join(" or ")), "kind": "ambiguous"}),
            )
        }
        Match::None => {
            return (
                404,
                json!({"error": format!("no server {}", body.server), "serving": servers}),
            )
        }
    };
    let mut relisted = false;
    loop {
        let tools = match pool.server_tools(&server, relisted).await {
            Ok(t) => t,
            Err(e) => {
                return (
                    502,
                    json!({"error": format!("{server}: tools/list failed: {e}")}),
                )
            }
        };
        // Read after the list, so a re-list that found the change has
        // already kept the list before it.
        let previous = pool.previous(&server).await;
        let refusal = match find(&server, &tools, &body.tool) {
            Ok(tool) => {
                let before = previous.as_ref().and_then(|(old, at)| {
                    Some((old.tools.iter().find(|t| t.name == tool.tool)?, *at))
                });
                match commands::bind(tool, &body.argv, body.json.as_ref(), before) {
                    Ok(Bound::Help(text)) => return (200, json!({"help": text})),
                    Ok(Bound::Call { arguments, output }) => {
                        return match pool.call_on(&server, &tool.tool, arguments).await {
                            Ok(result) => {
                                let mut out = json!({"result": result});
                                if let Some(o) = output {
                                    out["output"] = json!(o);
                                }
                                (200, out)
                            }
                            Err(e) => (502, json!({"error": e.to_string()})),
                        };
                    }
                    Err(e) => flag_refusal(&e),
                }
            }
            Err(refusal) => refusal,
        };
        if relisted {
            return refusal;
        }
        relisted = true;
    }
}

fn find<'a>(
    server: &str,
    tools: &'a [ExposedTool],
    typed: &str,
) -> Result<&'a ExposedTool, (u16, Value)> {
    match commands::match_name(typed, tools.iter().map(|t| t.tool.as_str())) {
        Match::Found(name) => Ok(tools.iter().find(|t| t.tool == name).unwrap()),
        Match::Ambiguous(both) => Err((
            422,
            json!({"error": format!("{typed} could be {}", both.join(" or ")), "kind": "ambiguous"}),
        )),
        Match::None => {
            let serving: Vec<String> = tools
                .iter()
                .map(|t| format!("{} {}", t.server, t.tool))
                .collect();
            Err((
                404,
                json!({"error": format!("{server} has no tool {typed}"), "serving": serving}),
            ))
        }
    }
}

/// The window's routes. The token was already checked. A path this does
/// not know is a 404.
///
/// ```text
/// GET    /api/status                    the daemon, where it listens, the servers
/// GET    /api/servers                   the configured servers, secrets removed
/// POST   /api/servers                   add or replace one server
/// POST   /api/servers/<name>/enabled    {"enabled": true|false}
/// DELETE /api/servers/<name>
/// GET    /api/tools                     the tools the proxy is serving now
/// ```
pub async fn window(pool: &Pool, method: &str, path: &str, body: &[u8]) -> (u16, Value) {
    let path = path.trim_end_matches('/');
    match (method, path) {
        ("GET", "/api/status") => status(pool).await,
        ("GET", "/api/servers") => servers(pool),
        ("POST", "/api/servers") => add_server(pool, body).await,
        ("GET", "/api/tools") => tools(pool).await,
        ("DELETE", path) => match path.strip_prefix("/api/servers/") {
            Some(name) if !name.is_empty() && !name.contains('/') => {
                remove_server(pool, name).await
            }
            _ => (404, json!({"error": "not found"})),
        },
        ("POST", path) => match path
            .strip_prefix("/api/servers/")
            .and_then(|rest| rest.rsplit_once('/'))
        {
            Some((name, "enabled")) if !name.is_empty() && !name.contains('/') => {
                set_enabled(pool, name, body).await
            }
            _ => (404, json!({"error": "not found"})),
        },
        _ => (404, json!({"error": "not found"})),
    }
}

async fn status(pool: &Pool) -> (u16, Value) {
    let cfg = match read(pool) {
        Ok(cfg) => cfg,
        Err(e) => return (500, json!({"error": e.to_string()})),
    };
    let abouts = pool.server_abouts().await;
    (
        200,
        json!({
            "running": true,
            "listen": cfg.listen_addr(),
            "mcp": mcp_url(&cfg),
            "config": pool.config_path().display().to_string(),
            "servers": cfg.servers.len(),
            "enabled": abouts.len(),
        }),
    )
}

fn servers(pool: &Pool) -> (u16, Value) {
    let cfg = match read(pool) {
        Ok(cfg) => cfg,
        Err(e) => return (500, json!({"error": e.to_string()})),
    };
    let listed: Vec<Value> = cfg.servers.iter().map(public_server).collect();
    (200, json!({"servers": listed}))
}

async fn add_server(pool: &Pool, body: &[u8]) -> (u16, Value) {
    let server: ServerConfig = match serde_json::from_slice(body) {
        Ok(s) => s,
        Err(e) => return (400, json!({"error": format!("invalid server: {e}")})),
    };
    if server.name.is_empty() {
        return (400, json!({"error": "a server needs a name"}));
    }
    if let Err(e) = server.validate() {
        return (400, json!({"error": e.to_string()}));
    }
    // A file that will not parse is not an empty config. Writing over it
    // would drop every server it held, tokens included, and say nothing.
    let mut cfg = match read(pool) {
        Ok(cfg) => cfg,
        Err(e) => return (500, json!({"error": e.to_string()})),
    };
    record_added(pool, &server);
    if let Some(existing) = cfg.servers.iter_mut().find(|s| s.name == server.name) {
        *existing = server;
    } else {
        cfg.servers.push(server);
    }
    write_and_apply(pool, &cfg).await
}

/// The login page reads its rows from the database, so a server the window
/// added has to have one. A stdio server has nothing to sign in to.
fn record_added(pool: &Pool, server: &ServerConfig) {
    let Some(url) = server.url.as_deref() else {
        return;
    };
    if let Ok(store) = Store::open(&pool.config_path().with_file_name("loom.db")) {
        let _ = store.added(&server.name, url);
    }
}

async fn remove_server(pool: &Pool, name: &str) -> (u16, Value) {
    let name = match decode_name(name) {
        Some(n) => n,
        None => return (400, json!({"error": "bad server name"})),
    };
    let mut cfg = match read(pool) {
        Ok(cfg) => cfg,
        Err(e) => return (500, json!({"error": e.to_string()})),
    };
    let before = cfg.servers.len();
    cfg.servers.retain(|s| s.name != name);
    if cfg.servers.len() == before {
        return (404, json!({"error": format!("no server {name}")}));
    }
    // The login page must not keep showing a server the window removed,
    // or the refresh token its row still holds.
    if let Ok(store) = Store::open(&pool.config_path().with_file_name("loom.db")) {
        let _ = store.remove(&name);
    }
    write_and_apply(pool, &cfg).await
}

#[derive(Deserialize)]
struct EnabledBody {
    enabled: bool,
}

async fn set_enabled(pool: &Pool, name: &str, body: &[u8]) -> (u16, Value) {
    let name = match decode_name(name) {
        Some(n) => n,
        None => return (400, json!({"error": "bad server name"})),
    };
    let body: EnabledBody = match serde_json::from_slice(body) {
        Ok(b) => b,
        Err(e) => return (400, json!({"error": format!("invalid body: {e}")})),
    };
    let mut cfg = match read(pool) {
        Ok(cfg) => cfg,
        Err(e) => return (500, json!({"error": e.to_string()})),
    };
    let Some(server) = cfg.servers.iter_mut().find(|s| s.name == name) else {
        return (404, json!({"error": format!("no server {name}")}));
    };
    server.enabled = body.enabled;
    write_and_apply(pool, &cfg).await
}

async fn tools(pool: &Pool) -> (u16, Value) {
    let listed = pool.list_all().await;
    let tools: Vec<Value> = listed.iter().map(pool::tool_to_json).collect();
    (200, json!({"tools": tools}))
}

async fn write_and_apply(pool: &Pool, cfg: &Config) -> (u16, Value) {
    if let Err(e) = config::save(pool.config_path(), cfg) {
        return (500, json!({"error": e.to_string()}));
    }
    pool.apply_config(cfg).await;
    servers(pool)
}

/// The config as it is on disk. An error is a file that exists and will
/// not parse or validate, which a caller must not replace.
fn read(pool: &Pool) -> anyhow::Result<Config> {
    config::load(pool.config_path())
}

fn mcp_url(cfg: &Config) -> String {
    let host = if cfg.host == "0.0.0.0" {
        "127.0.0.1"
    } else {
        cfg.host.as_str()
    };
    format!("http://{host}:{}/mcp", cfg.port)
}

/// What the window may show. Header values can be tokens, so they stay off
/// the wire; the app sends them back only when the user types a new one.
fn public_server(server: &ServerConfig) -> Value {
    json!({
        "name": server.name,
        "enabled": server.enabled,
        "transport": transport_name(server),
        "command": server.command,
        "args": server.args,
        "cwd": server.cwd,
        "url": server.url,
        "about": server.about,
        "hasHeaders": !server.headers.is_empty(),
        "envKeys": server.env.keys().collect::<Vec<_>>(),
    })
}

fn transport_name(server: &ServerConfig) -> &'static str {
    match server.resolved_transport() {
        config::Transport::Stdio => "stdio",
        config::Transport::Http => "http",
        config::Transport::Sse => "sse",
    }
}

fn decode_name(name: &str) -> Option<String> {
    let decoded = percent_decode(name);
    if decoded.is_empty() || decoded.contains('/') || decoded.contains('\\') {
        None
    } else {
        Some(decoded)
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn flag_refusal(e: &FlagError) -> (u16, Value) {
    (
        422,
        json!({
            "error": e.message,
            "kind": e.kind.as_str(),
            "flag": e.flag,
            "suggest": e.suggest,
            "removed": e.removed,
        }),
    )
}
