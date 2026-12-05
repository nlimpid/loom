//! The app's control API.
//!
//! The Mac app is a client of the daemon, the same way an MCP client is.
//! It does not speak MCP. It reads and writes `loom.json` through these
//! routes, and the daemon's file watcher reloads the pool, so a server
//! added in the window is a server the next `tools/list` sees.
//!
//!   GET  /api/status     whether the daemon is up, where it listens, the servers
//!   GET  /api/servers    the configured servers, secrets removed
//!   POST /api/servers    add or replace one server
//!   POST /api/servers/<name>/enabled   {"enabled": true|false}
//!   DELETE /api/servers/<name>
//!   GET  /api/tools      the tools the proxy is serving right now
//!   POST /api/call       run one tool: {"name","arguments"} against the live schema
//!
//! CORS is open for loopback only. The window runs in the same process's
//! machine; a page from anywhere else is refused by the bind address.

use serde::Deserialize;
use serde::Serialize;
use serde_json::json;
use serde_json::Value;

use crate::commands::CommandSpec;
use crate::config::Config;
use crate::config::ServerConfig;
use crate::config::{self};
use crate::pool::tool_to_json;
use crate::pool::Pool;

#[derive(Debug, Clone, Serialize)]
pub struct StatusBody {
    pub running: bool,
    pub listen: String,
    pub mcp: String,
    pub config: String,
    pub servers: usize,
    pub enabled: usize,
}

#[derive(Debug, Deserialize)]
struct EnabledBody {
    enabled: bool,
}

#[derive(Debug, Deserialize)]
struct CallBody {
    name: String,
    #[serde(default)]
    arguments: Value,
}

/// One request the HTTP server already parsed. `path` has no query.
pub struct ControlRequest<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub body: &'a [u8],
}

pub struct ControlResponse {
    pub status: u16,
    pub body: Vec<u8>,
    pub content_type: &'static str,
}

impl ControlResponse {
    fn json(status: u16, value: &impl Serialize) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            status,
            body,
            content_type: "application/json",
        }
    }

    fn error(status: u16, message: impl Into<String>) -> Self {
        Self::json(status, &json!({"error": message.into()}))
    }
}

pub async fn handle(pool: &Pool, req: ControlRequest<'_>) -> ControlResponse {
    let path = req.path.trim_end_matches('/');
    match (req.method, path) {
        ("GET", "/api/status") => status(pool).await,
        ("GET", "/api/servers") => servers(),
        ("POST", "/api/servers") => add_server(pool, req.body).await,
        ("DELETE", p) if let Some(name) = p.strip_prefix("/api/servers/") => {
            if name.contains('/') {
                return ControlResponse::error(404, "not found");
            }
            remove_server(pool, name).await
        }
        ("POST", p) if let Some(rest) = p.strip_prefix("/api/servers/") => {
            match rest.rsplit_once('/') {
                Some((name, "enabled")) if !name.is_empty() && !name.contains('/') => {
                    set_enabled(pool, name, req.body).await
                }
                _ => ControlResponse::error(404, "not found"),
            }
        }
        ("GET", "/api/tools") => tools(pool).await,
        ("POST", "/api/call") => call_tool(pool, req.body).await,
        ("OPTIONS", p) if p.starts_with("/api/") => ControlResponse {
            status: 204,
            body: Vec::new(),
            content_type: "text/plain",
        },
        _ => ControlResponse::error(404, "not found"),
    }
}

async fn status(pool: &Pool) -> ControlResponse {
    let cfg = read_or_default();
    let abouts = pool.server_abouts().await;
    ControlResponse::json(
        200,
        &StatusBody {
            running: true,
            listen: cfg.listen_addr(),
            mcp: mcp_url(&cfg),
            config: config::config_path().display().to_string(),
            servers: cfg.servers.len(),
            enabled: abouts.len(),
        },
    )
}

fn servers() -> ControlResponse {
    let cfg = read_or_default();
    let listed: Vec<Value> = cfg.servers.iter().map(public_server).collect();
    ControlResponse::json(200, &json!({"servers": listed}))
}

async fn add_server(pool: &Pool, body: &[u8]) -> ControlResponse {
    let server: ServerConfig = match serde_json::from_slice(body) {
        Ok(s) => s,
        Err(e) => return ControlResponse::error(400, format!("invalid server: {e}")),
    };
    if server.name.is_empty() {
        return ControlResponse::error(400, "a server needs a name");
    }
    if let Err(e) = server.validate() {
        return ControlResponse::error(400, e.to_string());
    }
    let mut cfg = read_or_default();
    if let Some(existing) = cfg.servers.iter_mut().find(|s| s.name == server.name) {
        *existing = server;
    } else {
        cfg.servers.push(server);
    }
    write_and_apply(pool, &cfg).await
}

async fn remove_server(pool: &Pool, name: &str) -> ControlResponse {
    let name = match decode_name(name) {
        Some(n) => n,
        None => return ControlResponse::error(400, "bad server name"),
    };
    let mut cfg = read_or_default();
    let before = cfg.servers.len();
    cfg.servers.retain(|s| s.name != name);
    if cfg.servers.len() == before {
        return ControlResponse::error(404, format!("no server {name}"));
    }
    write_and_apply(pool, &cfg).await
}

async fn set_enabled(pool: &Pool, name: &str, body: &[u8]) -> ControlResponse {
    let name = match decode_name(name) {
        Some(n) => n,
        None => return ControlResponse::error(400, "bad server name"),
    };
    let body: EnabledBody = match serde_json::from_slice(body) {
        Ok(b) => b,
        Err(e) => return ControlResponse::error(400, format!("invalid body: {e}")),
    };
    let mut cfg = read_or_default();
    let Some(server) = cfg.servers.iter_mut().find(|s| s.name == name) else {
        return ControlResponse::error(404, format!("no server {name}"));
    };
    server.enabled = body.enabled;
    write_and_apply(pool, &cfg).await
}

async fn tools(pool: &Pool) -> ControlResponse {
    let listed = pool.list_all().await;
    let tools: Vec<Value> = listed.iter().map(tool_to_json).collect();
    ControlResponse::json(200, &json!({"tools": tools}))
}

/// Run one tool. The CLI has already checked the flags against the schema
/// this same list would return. The call still goes under the name the
/// client sent, so a schema that changed between the check and the call
/// reaches the backend, and the result says which name is listed now.
async fn call_tool(pool: &Pool, body: &[u8]) -> ControlResponse {
    let body: CallBody = match serde_json::from_slice(body) {
        Ok(b) => b,
        Err(e) => return ControlResponse::error(400, format!("invalid call: {e}")),
    };
    if body.name.is_empty() {
        return ControlResponse::error(400, "a call needs a tool name");
    }
    match pool.call(&body.name, body.arguments).await {
        Ok(result) => ControlResponse::json(200, &result),
        Err(e) => ControlResponse::error(502, e.to_string()),
    }
}

/// The command surface, from the tools the daemon is serving right now.
/// A server that cannot be listed contributes nothing, the same rule as
/// `tools/list`.
pub async fn command_specs(pool: &Pool) -> Vec<CommandSpec> {
    pool.list_all()
        .await
        .into_iter()
        .map(|tool| CommandSpec {
            server: tool.server,
            tool: tool.tool,
            router_name: tool.router_name,
            description: tool.spec.description.unwrap_or_default(),
            schema: tool
                .spec
                .input_schema
                .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
        })
        .collect()
}

/// One listed tool, as `GET /api/tools` returns it, as a command spec.
/// The router name is `<server>__<tool>`; the server is the part before
/// the first separator, which is how the daemon named it.
pub fn spec_from_tool(value: &Value) -> Option<CommandSpec> {
    let router_name = value.get("name")?.as_str()?.to_string();
    let (server, tool) = router_name.split_once(crate::names::SEP)?;
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    let description = value
        .get("description")
        .and_then(|d| d.as_str())
        .unwrap_or("")
        .to_string();
    let schema = value
        .get("inputSchema")
        .cloned()
        .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
    Some(CommandSpec {
        server: server.to_string(),
        tool: tool.to_string(),
        router_name,
        description,
        schema,
    })
}

async fn write_and_apply(pool: &Pool, cfg: &Config) -> ControlResponse {
    if let Err(e) = config::save(&config::config_path(), cfg) {
        return ControlResponse::error(500, e.to_string());
    }
    pool.apply_config(cfg).await;
    servers()
}

fn read_or_default() -> Config {
    config::load(&config::config_path()).unwrap_or_default()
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

/// Shared so the HTTP server and tests use one router.
pub fn is_control(path: &str) -> bool {
    path.starts_with("/api/")
}
