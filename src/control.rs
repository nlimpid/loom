//! Control API (`/api/*`): live CLI calls, server/tool management,
//! enhancements, traces, async tasks, shims, and shell completion.
//!
//! Every `/api` route requires the daemon bearer token (checked in
//! `server.rs`). The macOS window and CLI talk exclusively to these routes.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;
use serde_json::Value;

use crate::commands::Bound;
use crate::commands::FlagError;
use crate::commands::FlagErrorKind;
use crate::commands::Match;
use crate::commands::{self};
use crate::config::Config;
use crate::config::ServerConfig;
use crate::config::ServerEnhanceConfig;
use crate::config::ShimMode;
use crate::config::ToolPolicy;
use crate::config::Transport;
use crate::config::{self};
use crate::enhance::EffectiveAnnotations;
use crate::enhance::GuardError;
use crate::enhance::{self};
use crate::pool::CallOptions;
use crate::pool::DetailedTool;
use crate::pool::ExposedTool;
use crate::pool::Pool;
use crate::protocol;
use crate::shims;
use crate::store::Store;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CallBody {
    server: String,
    #[serde(default)]
    tool: String,
    #[serde(default)]
    argv: Vec<String>,
    #[serde(default)]
    json: Option<Value>,
    #[serde(default)]
    confirmed: bool,
    #[serde(default)]
    dry_run: bool,
    #[serde(default, rename = "async")]
    async_call: bool,
    #[serde(default)]
    source: Option<String>,
}

/// Run one CLI or UI tool call (`POST /api/call`). Returns the HTTP status
/// and the JSON body.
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
                json!({
                    "kind": "ambiguous",
                    "error": format!("{} could be {}", body.server, both.join(" or ")),
                    "server": body.server,
                    "tool": body.tool,
                    "nextCommand": format!("loom call {}", both[0]),
                }),
            )
        }
        Match::None => {
            let suggest = commands::suggest(&body.server, servers.iter().map(String::as_str))
                .map(str::to_string);
            let next_cmd = match &suggest {
                Some(s) => format!("loom call {s}"),
                None => "loom search".to_string(),
            };
            let mut payload = json!({
                "kind": "unknown_server",
                "error": format!("no server {}", body.server),
                "server": body.server,
                "tool": body.tool,
                "serving": servers,
                "nextCommand": next_cmd,
            });
            if let Some(s) = suggest {
                payload["suggest"] = Value::String(s);
            }
            return (404, payload);
        }
    };

    // Server-level help when no tool was named or `--help` was passed directly.
    if body.tool.is_empty() || body.tool == "--help" || body.tool == "-h" {
        let tools = match pool.server_tools(&server, false).await {
            Ok(t) => t,
            Err(e) => {
                return (
                    502,
                    json!({"error": format!("{server}: tools/list failed: {e}")}),
                )
            }
        };
        return (200, json!({"help": server_help_text(&server, &tools)}));
    }

    let source: &'static str = match body.source.as_deref() {
        Some("ui") => "ui",
        Some("mcp") => "mcp",
        Some("agent") => "agent",
        _ => "cli",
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
        let refusal = match find(&server, &tools, &body.tool) {
            Ok(tool) => {
                let before_owned = pool.previous_tool(&server, &tool.tool).await;
                let before = before_owned.as_ref().map(|(t, at)| (t, *at));
                let policy = pool.tool_policy_for(&server, &tool.tool).await;
                let effective_base = merge_policy_base(body.json.as_ref(), policy.as_ref());
                match commands::bind(tool, &body.argv, effective_base.as_ref(), before) {
                    Ok(Bound::Help(text)) => return (200, json!({"help": text})),
                    Ok(Bound::Call { arguments, output }) => {
                        let arguments = enhance::apply_tool_args(arguments, policy.as_ref());
                        if body.dry_run {
                            let display = tool_display_name(tool);
                            let cli_command = shims::cli_command_for(&server, &display);
                            return match pool.evaluate_tool_policy(&server, &tool.tool, false).await
                            {
                                Ok((effective, guard)) => {
                                    let mut out = json!({
                                        "dryRun": true,
                                        "server": server,
                                        "tool": display,
                                        "backendTool": tool.tool,
                                        "originSource": tool.origin_source,
                                        "arguments": arguments,
                                        "requiresConfirm": guard.is_some(),
                                        "cliCommand": cli_command,
                                    });
                                    if let Some(ann) = effective_annotations_json(&effective) {
                                        out["annotations"] = ann;
                                    }
                                    if let Some(o) = output {
                                        out["output"] = json!(o);
                                    }
                                    (200, out)
                                }
                                Err(e) => (
                                    403,
                                    json!({"error": e.to_string(), "kind": "disabled", "server": server, "tool": tool.tool}),
                                ),
                            };
                        }
                        if body.async_call {
                            return match pool
                                .call_tool_async_from_api(
                                    &server,
                                    &tool.tool,
                                    arguments,
                                    body.confirmed,
                                    source,
                                )
                                .await
                            {
                                Ok(task) => {
                                    let mut out = json!({
                                        "async": true,
                                        "task": task,
                                    });
                                    if let Some(o) = output {
                                        out["output"] = json!(o);
                                    }
                                    (200, out)
                                }
                                Err(e) => {
                                    if let Some(guard) = e.downcast_ref::<GuardError>() {
                                        return confirm_refusal(
                                            guard,
                                            tool,
                                            &body.argv,
                                            body.json.as_ref(),
                                            true,
                                        );
                                    }
                                    (502, json!({"error": e.to_string()}))
                                }
                            };
                        }
                        let opts = CallOptions {
                            confirmed: body.confirmed,
                            source,
                            protocol_version: protocol::PROTOCOL_VERSION.to_string(),
                        };
                        return match pool
                            .call_on_with_options(&server, &tool.tool, arguments, opts, None)
                            .await
                        {
                            Ok(outcome) => {
                                let mut out = json!({
                                    "result": outcome.result,
                                    "cached": outcome.cached,
                                    "durationMs": outcome.duration_ms,
                                });
                                if let Some(o) = output {
                                    out["output"] = json!(o);
                                }
                                (200, out)
                            }
                            Err(e) => {
                                if let Some(guard) = e.downcast_ref::<GuardError>() {
                                    return confirm_refusal(
                                        guard,
                                        tool,
                                        &body.argv,
                                        body.json.as_ref(),
                                        false,
                                    );
                                }
                                (502, json!({"error": e.to_string()}))
                            }
                        };
                    }
                    Err(e) => flag_refusal(tool, &body.argv, &e),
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

fn server_help_text(server: &str, tools: &[ExposedTool]) -> String {
    let mut lines = vec![format!("loom call {server} <tool> [flags]")];
    lines.push(String::new());
    if tools.is_empty() {
        lines.push("no tools listed".into());
        return lines.join("\n");
    }
    for tool in tools {
        let display = tool_display_name(tool);
        let desc = tool
            .spec
            .description
            .as_deref()
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("");
        let eff = enhance::effective_annotations(Some(&tool.spec), None);
        let mut tags = Vec::new();
        if eff.read_only_hint == Some(true) {
            tags.push("read-only");
        }
        if eff.destructive_hint == Some(true) {
            tags.push("destructive");
        }
        if eff.idempotent_hint == Some(true) {
            tags.push("idempotent");
        }
        let tag_str = if tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", tags.join(", "))
        };
        if desc.is_empty() {
            lines.push(format!("  {:<24}{tag_str}", commands::kebab(&display)));
        } else {
            lines.push(format!(
                "  {:<24} {desc}{tag_str}",
                commands::kebab(&display)
            ));
        }
    }
    lines.push(String::new());
    lines.push(format!(
        "run `loom call {server} <tool> --help` for live flags"
    ));
    lines.join("\n")
}

fn find<'a>(
    server: &str,
    tools: &'a [ExposedTool],
    typed: &str,
) -> Result<&'a ExposedTool, (u16, Value)> {
    // Match against backend tool names first, then exposed aliases.
    match commands::match_name(typed, tools.iter().map(|t| t.tool.as_str())) {
        Match::Found(name) => return Ok(tools.iter().find(|t| t.tool == name).unwrap()),
        Match::Ambiguous(both) => {
            return Err((
                422,
                json!({
                    "kind": "ambiguous",
                    "error": format!("{typed} could be {}", both.join(" or ")),
                    "server": server,
                    "tool": typed,
                    "nextCommand": format!("loom describe {server} {}", commands::kebab(both[0])),
                }),
            ))
        }
        Match::None => {}
    }
    let aliases: Vec<String> = tools.iter().map(tool_display_name).collect();
    match commands::match_name(typed, aliases.iter().map(String::as_str)) {
        Match::Found(matched) => {
            let idx = aliases.iter().position(|a| a == matched).unwrap();
            Ok(&tools[idx])
        }
        Match::Ambiguous(both) => Err((
            422,
            json!({
                "kind": "ambiguous",
                "error": format!("{typed} could be {}", both.join(" or ")),
                "server": server,
                "tool": typed,
                "nextCommand": format!("loom describe {server} {}", commands::kebab(both[0])),
            }),
        )),
        Match::None => {
            let serving: Vec<String> = tools
                .iter()
                .map(|t| format!("{} {}", t.server, t.tool))
                .collect();
            let suggest = commands::suggest(typed, aliases.iter().map(String::as_str))
                .or_else(|| commands::suggest(typed, tools.iter().map(|t| t.tool.as_str())))
                .map(str::to_string);
            let next_cmd = match &suggest {
                Some(s) => format!("loom describe {server} {}", commands::kebab(s)),
                None => format!("loom search --server {server}"),
            };
            let mut payload = json!({
                "kind": "unknown_tool",
                "error": format!("{server} has no tool {typed}"),
                "server": server,
                "tool": typed,
                "serving": serving,
                "nextCommand": next_cmd,
            });
            if let Some(s) = suggest {
                payload["suggest"] = Value::String(s);
            }
            Err((404, payload))
        }
    }
}

/// Dispatch all `/api/*` control routes (except `/api/call`, handled above).
/// `request_target` may include a `?query` suffix.
pub async fn window(pool: &Pool, method: &str, request_target: &str, body: &[u8]) -> (u16, Value) {
    let (raw_path, query) = split_target(request_target);
    let path = raw_path.trim_end_matches('/');
    match (method, path) {
        ("GET", "/api/status") => status(pool).await,
        ("GET", "/api/auth/status") => auth_status(pool).await,
        ("GET", "/api/servers") => servers(pool).await,
        ("POST", "/api/servers") => add_server(pool, body).await,
        ("GET", "/api/tools") => tools(pool, &query).await,
        ("GET", "/api/search") => search(pool, &query).await,
        ("GET", "/api/skill") => skill(pool, &query).await,
        ("GET", "/api/resources") => list_resources(pool, &query).await,
        ("GET", "/api/resource-templates") => list_resource_templates(pool, &query).await,
        ("POST", "/api/resources/read") => read_resource(pool, body).await,
        ("GET", "/api/prompts") => list_prompts(pool, &query).await,
        ("POST", "/api/prompts/get") => get_prompt(pool, body).await,
        ("GET", "/api/traces") => traces(pool, &query),
        ("DELETE", "/api/traces") => {
            pool.audit().clear();
            (200, json!({"ok": true}))
        }
        ("GET", "/api/tasks") => {
            let tasks = pool.tasks().list().await;
            (200, json!({"tasks": tasks}))
        }
        ("GET", p) if p.starts_with("/api/tasks/") => {
            let rest = &p["/api/tasks/".len()..];
            if !rest.is_empty() && !rest.contains('/') {
                task_detail(pool, rest).await
            } else {
                (404, json!({"error": "not found"}))
            }
        }
        ("POST", p) if p.starts_with("/api/tasks/") => {
            let rest = &p["/api/tasks/".len()..];
            let segs: Vec<&str> = rest.split('/').collect();
            match segs.as_slice() {
                [id, "wait"] if !id.is_empty() => task_wait(pool, id, body).await,
                [id, "cancel"] if !id.is_empty() => task_cancel(pool, id).await,
                _ => (404, json!({"error": "not found"})),
            }
        }
        ("GET", "/api/shims") => {
            let report = pool.shims_report().await;
            (
                200,
                serde_json::to_value(report).unwrap_or_else(|_| json!({})),
            )
        }
        ("POST", "/api/shims/sync") => sync_shims(pool, body).await,
        ("POST", "/api/complete") => complete(pool, body).await,
        ("GET", "/api/events") => events(pool, &query),
        ("POST", "/api/reload") => reload(pool).await,
        ("GET", "/api/mcp-config") => mcp_config(pool),
        ("GET", p) if p.starts_with("/api/servers/") => {
            let rest = &p["/api/servers/".len()..];
            if !rest.is_empty() && !rest.contains('/') {
                server_detail(pool, rest).await
            } else {
                (404, json!({"error": "not found"}))
            }
        }
        ("PATCH", p) if p.starts_with("/api/servers/") => {
            let rest = &p["/api/servers/".len()..];
            if !rest.is_empty() && !rest.contains('/') {
                patch_server(pool, rest, body).await
            } else {
                (404, json!({"error": "not found"}))
            }
        }
        ("DELETE", p) if p.starts_with("/api/servers/") => {
            let rest = &p["/api/servers/".len()..];
            let segs: Vec<&str> = rest.split('/').collect();
            match segs.as_slice() {
                [name] if !name.is_empty() => remove_server(pool, name).await,
                [name, "auth"] if !name.is_empty() => clear_server_auth(pool, name).await,
                _ => (404, json!({"error": "not found"})),
            }
        }
        ("POST", p) if p.starts_with("/api/servers/") => {
            let rest = &p["/api/servers/".len()..];
            let segs: Vec<&str> = rest.split('/').collect();
            match segs.as_slice() {
                [name, "enabled"] if !name.is_empty() => set_enabled(pool, name, body).await,
                [name, "refresh"] if !name.is_empty() => refresh_server(pool, name).await,
                [name, "reconnect"] if !name.is_empty() => reconnect_server(pool, name).await,
                [name, "login"] if !name.is_empty() => login_server_hint(pool, name).await,
                [name, "tools", tool, "policy"] if !name.is_empty() && !tool.is_empty() => {
                    set_tool_policy(pool, name, tool, body).await
                }
                _ => (404, json!({"error": "not found"})),
            }
        }
        ("GET", p) if p.starts_with("/api/tools/") => {
            let rest = &p["/api/tools/".len()..];
            let segs: Vec<&str> = rest.split('/').collect();
            match segs.as_slice() {
                [server, tool] if !server.is_empty() && !tool.is_empty() => {
                    tool_detail(pool, server, tool).await
                }
                _ => (404, json!({"error": "not found"})),
            }
        }
        _ => (404, json!({"error": "not found"})),
    }
}

async fn status(pool: &Pool) -> (u16, Value) {
    let cfg = match read(pool) {
        Ok(cfg) => cfg,
        Err(e) => return (500, json!({"error": e.to_string()})),
    };
    let snapshots = pool.server_snapshots(&cfg).await;
    let enabled = snapshots.iter().filter(|s| s.enabled).count();
    let enabled_names: HashSet<&str> = snapshots
        .iter()
        .filter(|s| s.enabled)
        .map(|s| s.name.as_str())
        .collect();
    let total_tools: usize = snapshots
        .iter()
        .filter(|s| {
            !s.merge_into
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty() && *t != s.name.as_str())
                .is_some_and(|t| enabled_names.contains(t))
        })
        .map(|s| s.tool_count)
        .sum();
    let listen = config::bound_addr().unwrap_or_else(|| cfg.listen_addr());
    let mcp = format!("http://{listen}/mcp");
    (
        200,
        json!({
            "running": true,
            "version": env!("CARGO_PKG_VERSION"),
            "listen": listen,
            "mcp": mcp,
            "config": pool.config_path().display().to_string(),
            "shimsDir": pool.shims_dir().await.display().to_string(),
            "autoShims": pool.auto_shims().await,
            "shimMode": pool.shim_mode().await,
            "servers": cfg.servers.len(),
            "enabled": enabled,
            "totalTools": total_tools,
            "totalCalls": pool.audit().total_calls(),
            "activeTasks": pool.tasks().active_count().await,
            "protocolVersions": protocol::SUPPORTED_VERSIONS,
            "eventSeq": pool.audit().event_seq(),
        }),
    )
}

async fn servers(pool: &Pool) -> (u16, Value) {
    let cfg = match read(pool) {
        Ok(cfg) => cfg,
        Err(e) => return (500, json!({"error": e.to_string()})),
    };
    let snapshots = pool.server_snapshots(&cfg).await;
    (200, json!({"servers": snapshots}))
}

async fn server_detail(pool: &Pool, raw_name: &str) -> (u16, Value) {
    let Some(name) = decode_name(raw_name) else {
        return (400, json!({"error": "bad server name"}));
    };
    let cfg = match read(pool) {
        Ok(cfg) => cfg,
        Err(e) => return (500, json!({"error": e.to_string()})),
    };
    let snapshots = pool.server_snapshots(&cfg).await;
    let Some(server) = snapshots.into_iter().find(|s| s.name == name) else {
        return (404, json!({"error": format!("no server {name}")}));
    };
    let detailed = pool.list_all_detailed(Some(&name), true).await;
    let tools: Vec<Value> = detailed.iter().map(detailed_tool_json).collect();
    let recent_traces = pool.audit().list(Some(&name), 50, 0);
    (
        200,
        json!({
            "server": server,
            "tools": tools,
            "recentTraces": recent_traces,
        }),
    )
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AddServerBody {
    name: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    transport: Transport,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    manifest_args: Vec<String>,
    #[serde(default)]
    call_args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    about: Option<String>,
    #[serde(default)]
    merge_into: Option<String>,
    #[serde(default)]
    merge_override: bool,
    #[serde(default)]
    call_secs: Option<u64>,
    #[serde(default)]
    poll_secs: Option<u64>,
    #[serde(default)]
    enhance: Option<ServerEnhanceConfig>,
}

fn default_true() -> bool {
    true
}

async fn add_server(pool: &Pool, body: &[u8]) -> (u16, Value) {
    let req: AddServerBody = match serde_json::from_slice(body) {
        Ok(s) => s,
        Err(e) => return (400, json!({"error": format!("invalid server: {e}")})),
    };
    if req.name.is_empty() {
        return (400, json!({"error": "a server needs a name"}));
    }
    let merge_into = req
        .merge_into
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let server = ServerConfig {
        name: req.name.clone(),
        enabled: req.enabled,
        transport: req.transport,
        command: req.command,
        args: req.args,
        manifest_args: req.manifest_args,
        call_args: req.call_args,
        env: req.env,
        cwd: req.cwd,
        url: req.url,
        headers: req.headers,
        about: req.about,
        merge_into,
        merge_override: req.merge_override,
    };
    if let Err(e) = server.validate() {
        return (400, json!({"error": e.to_string()}));
    }
    let mut cfg = match read(pool) {
        Ok(cfg) => cfg,
        Err(e) => return (500, json!({"error": e.to_string()})),
    };
    if let Some(existing) = cfg.servers.iter_mut().find(|s| s.name == server.name) {
        *existing = server.clone();
    } else {
        cfg.servers.push(server.clone());
    }
    if let Err(e) = cfg.validate_merges() {
        return (400, json!({"error": e.to_string()}));
    }
    record_added(pool, &server);
    if req.enhance.is_some() || req.call_secs.is_some() || req.poll_secs.is_some() {
        let mut enh = req.enhance.unwrap_or_else(|| cfg.enhance_for(&req.name));
        if req.call_secs.is_some() {
            enh.call_secs = req.call_secs;
        }
        if req.poll_secs.is_some() {
            enh.poll_secs = req.poll_secs;
        }
        if enh.is_empty() {
            cfg.remove_enhancements(&req.name);
        } else {
            cfg.enhancements.insert(req.name, enh);
        }
    }
    write_and_apply(pool, &cfg).await
}

async fn patch_server(pool: &Pool, raw_name: &str, body: &[u8]) -> (u16, Value) {
    let Some(name) = decode_name(raw_name) else {
        return (400, json!({"error": "bad server name"}));
    };
    let patch: Value = match serde_json::from_slice::<Value>(body) {
        Ok(v) if v.is_object() => v,
        Ok(_) => return (400, json!({"error": "patch body must be a JSON object"})),
        Err(e) => return (400, json!({"error": format!("invalid patch: {e}")})),
    };
    let mut cfg = match read(pool) {
        Ok(cfg) => cfg,
        Err(e) => return (500, json!({"error": e.to_string()})),
    };
    let Some(idx) = cfg.servers.iter().position(|s| s.name == name) else {
        return (404, json!({"error": format!("no server {name}")}));
    };
    let obj = patch.as_object().unwrap();
    {
        let server = &mut cfg.servers[idx];
        if let Some(enabled) = obj.get("enabled").and_then(Value::as_bool) {
            server.enabled = enabled;
        }
        if let Some(tr) = obj.get("transport").and_then(Value::as_str) {
            match tr {
                "stdio" => server.transport = Transport::Stdio,
                "http" => server.transport = Transport::Http,
                "sse" => server.transport = Transport::Sse,
                "cli" => server.transport = Transport::Cli,
                other => return (400, json!({"error": format!("unknown transport {other}")})),
            }
        }
        if let Some(cmd) = obj.get("command") {
            server.command = cmd.as_str().filter(|s| !s.is_empty()).map(str::to_string);
        }
        if let Some(args) = obj.get("args").and_then(Value::as_array) {
            server.args = args
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
        }
        if let Some(margs) = obj.get("manifestArgs").and_then(Value::as_array) {
            server.manifest_args = margs
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
        }
        if let Some(cargs) = obj.get("callArgs").and_then(Value::as_array) {
            server.call_args = cargs
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
        }
        if let Some(cwd) = obj.get("cwd") {
            server.cwd = cwd.as_str().filter(|s| !s.is_empty()).map(PathBuf::from);
        }
        if let Some(url) = obj.get("url") {
            server.url = url.as_str().filter(|s| !s.is_empty()).map(str::to_string);
        }
        if let Some(about) = obj.get("about") {
            server.about = about.as_str().filter(|s| !s.is_empty()).map(str::to_string);
        }
        if let Some(merge_into) = obj.get("mergeInto") {
            server.merge_into = merge_into
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
        if let Some(merge_override) = obj.get("mergeOverride").and_then(Value::as_bool) {
            server.merge_override = merge_override;
        }
        // Only modify secret maps when explicitly provided by caller.
        if let Some(env_obj) = obj.get("env").and_then(Value::as_object) {
            for (k, v) in env_obj {
                match v.as_str() {
                    Some(val) if !val.is_empty() => {
                        server.env.insert(k.clone(), val.to_string());
                    }
                    _ => {
                        server.env.remove(k);
                    }
                }
            }
        }
        if let Some(hdrs) = obj.get("headers").and_then(Value::as_object) {
            for (k, v) in hdrs {
                match v.as_str() {
                    Some(val) if !val.is_empty() => {
                        server.headers.insert(k.clone(), val.to_string());
                    }
                    _ => {
                        server.headers.remove(k);
                    }
                }
            }
        }
        if let Err(e) = server.validate() {
            return (400, json!({"error": e.to_string()}));
        }
    }
    if let Err(e) = cfg.validate_merges() {
        return (400, json!({"error": e.to_string()}));
    }

    let mut enh = cfg.enhance_for(&name);
    let mut touched_enh = false;
    if let Some(enh_val) = obj.get("enhance") {
        let parsed: ServerEnhanceConfig = match serde_json::from_value(enh_val.clone()) {
            Ok(p) => p,
            Err(e) => {
                return (
                    400,
                    json!({"error": format!("invalid enhance config: {e}")}),
                )
            }
        };
        // Preserve any omitted enhancement fields so partial PATCH updates
        // never silently reset existing toggles, limits, or tool policies.
        let prev = enh;
        enh = parsed;
        if enh_val.get("callSecs").is_none() {
            enh.call_secs = prev.call_secs;
        }
        if enh_val.get("pollSecs").is_none() {
            enh.poll_secs = prev.poll_secs;
        }
        if enh_val.get("normalizeStructuredOutput").is_none() {
            enh.normalize_structured_output = prev.normalize_structured_output;
        }
        if enh_val.get("cacheTtlSecs").is_none() {
            enh.cache_ttl_secs = prev.cache_ttl_secs;
        }
        if enh_val.get("maxRetries").is_none() {
            enh.max_retries = prev.max_retries;
        }
        if enh_val.get("maxConcurrency").is_none() {
            enh.max_concurrency = prev.max_concurrency;
        }
        if enh_val.get("rateLimitRpm").is_none() {
            enh.rate_limit_rpm = prev.rate_limit_rpm;
        }
        if enh_val.get("guardDestructive").is_none() {
            enh.guard_destructive = prev.guard_destructive;
        }
        if enh_val.get("catalogMode").is_none() {
            enh.catalog_mode = prev.catalog_mode;
        }
        if enh_val.get("includeTools").is_none() {
            enh.include_tools = prev.include_tools;
        }
        if enh_val.get("excludeTools").is_none() {
            enh.exclude_tools = prev.exclude_tools;
        }
        if enh_val.get("tools").is_none() {
            enh.tools = prev.tools;
        }
        touched_enh = true;
    }
    if let Some(v) = obj.get("callSecs") {
        enh.call_secs = v.as_u64().filter(|n| *n > 0);
        touched_enh = true;
    }
    if let Some(v) = obj.get("pollSecs") {
        enh.poll_secs = v.as_u64().filter(|n| *n > 0);
        touched_enh = true;
    }
    if touched_enh {
        normalize_enhance(&mut enh);
        if enh.is_empty() {
            cfg.remove_enhancements(&name);
        } else {
            cfg.enhancements.insert(name.clone(), enh);
        }
    }

    if let Err(e) = config::save(pool.config_path(), &cfg) {
        return (500, json!({"error": e.to_string()}));
    }
    pool.apply_config(&cfg).await;
    let snapshots = pool.server_snapshots(&cfg).await;
    let updated = snapshots.iter().find(|s| s.name == name).cloned();
    (200, json!({"server": updated, "servers": snapshots}))
}

fn record_added(pool: &Pool, server: &ServerConfig) {
    let Some(url) = server.url.as_deref() else {
        return;
    };
    if let Ok(store) = Store::open(pool.store_path()) {
        let _ = store.added(&server.name, url);
    }
}

async fn remove_server(pool: &Pool, raw_name: &str) -> (u16, Value) {
    let Some(name) = decode_name(raw_name) else {
        return (400, json!({"error": "bad server name"}));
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
    cfg.remove_enhancements(&name);
    if let Ok(store) = Store::open(pool.store_path()) {
        let _ = store.remove(&name);
    }
    write_and_apply(pool, &cfg).await
}

#[derive(Deserialize)]
struct EnabledBody {
    enabled: bool,
}

async fn set_enabled(pool: &Pool, raw_name: &str, body: &[u8]) -> (u16, Value) {
    let Some(name) = decode_name(raw_name) else {
        return (400, json!({"error": "bad server name"}));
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

async fn refresh_server(pool: &Pool, raw_name: &str) -> (u16, Value) {
    let Some(name) = decode_name(raw_name) else {
        return (400, json!({"error": "bad server name"}));
    };
    let changed = match pool.refresh_server(&name).await {
        Ok((_, changed)) => changed,
        Err(e) => return (502, json!({"error": e.to_string()})),
    };
    let cfg = match read(pool) {
        Ok(cfg) => cfg,
        Err(e) => return (500, json!({"error": e.to_string()})),
    };
    let server = pool
        .server_snapshots(&cfg)
        .await
        .into_iter()
        .find(|s| s.name == name);
    let detailed = pool.list_all_detailed(Some(&name), true).await;
    let tools: Vec<Value> = detailed.iter().map(detailed_tool_json).collect();
    (
        200,
        json!({
            "server": server,
            "tools": tools,
            "changed": changed,
        }),
    )
}

async fn reconnect_server(pool: &Pool, raw_name: &str) -> (u16, Value) {
    let Some(name) = decode_name(raw_name) else {
        return (400, json!({"error": "bad server name"}));
    };
    match pool.reconnect_server(&name).await {
        Ok(()) => (200, json!({"ok": true})),
        Err(e) => (502, json!({"error": e.to_string()})),
    }
}

async fn auth_status(pool: &Pool) -> (u16, Value) {
    let cfg = match read(pool) {
        Ok(cfg) => cfg,
        Err(e) => return (500, json!({"error": e.to_string()})),
    };
    let snapshots = pool.server_snapshots(&cfg).await;
    let servers: Vec<Value> = snapshots
        .into_iter()
        .map(|s| {
            let mut row = json!({
                "name": s.name,
                "transport": s.transport,
                "state": s.auth.state,
            });
            if let Some(url) = s.url {
                row["url"] = Value::String(url);
            }
            if let Some(exp) = s.auth.expires_at {
                row["expiresAt"] = json!(exp);
            }
            if let Some(err) = s.auth.error {
                row["error"] = Value::String(err);
            }
            row
        })
        .collect();
    (200, json!({"servers": servers}))
}

async fn login_server_hint(pool: &Pool, raw_name: &str) -> (u16, Value) {
    let Some(name) = decode_name(raw_name) else {
        return (400, json!({"error": "bad server name"}));
    };
    let cfg = match read(pool) {
        Ok(cfg) => cfg,
        Err(e) => return (500, json!({"error": e.to_string()})),
    };
    let Some(server) = cfg.server(&name) else {
        return (404, json!({"error": format!("no server {name}")}));
    };
    if server.url.is_none() {
        return (
            400,
            json!({"error": format!("{name}: login needs an http or sse server")}),
        );
    }
    let listen = config::bound_addr().unwrap_or_else(|| cfg.listen_addr());
    let login_url = format!("http://{listen}/login/{raw_name}");
    (
        200,
        json!({
            "ok": true,
            "server": name,
            "loginUrl": login_url,
        }),
    )
}

async fn clear_server_auth(pool: &Pool, raw_name: &str) -> (u16, Value) {
    let Some(name) = decode_name(raw_name) else {
        return (400, json!({"error": "bad server name"}));
    };
    let mut cfg = match read(pool) {
        Ok(cfg) => cfg,
        Err(e) => return (500, json!({"error": e.to_string()})),
    };
    let Some(server) = cfg.servers.iter_mut().find(|s| s.name == name) else {
        return (404, json!({"error": format!("no server {name}")}));
    };
    server
        .headers
        .retain(|k, _| !k.eq_ignore_ascii_case("authorization"));
    let server_url = server.url.clone();
    if let Err(e) = config::save(pool.config_path(), &cfg) {
        return (500, json!({"error": e.to_string()}));
    }
    if let Ok(store) = Store::open(pool.store_path()) {
        let _ = store.remove(&name);
        if let Some(url) = server_url.as_deref() {
            let _ = store.added(&name, url);
        }
    }
    pool.apply_config(&cfg).await;
    pool.reset_server_auth(&name).await;
    (200, json!({"ok": true}))
}

async fn set_tool_policy(
    pool: &Pool,
    raw_server: &str,
    raw_tool: &str,
    body: &[u8],
) -> (u16, Value) {
    let Some(server) = decode_name(raw_server) else {
        return (400, json!({"error": "bad server name"}));
    };
    let Some(tool) = decode_name(raw_tool) else {
        return (400, json!({"error": "bad tool name"}));
    };
    let policy: ToolPolicy = match serde_json::from_slice(body) {
        Ok(p) => p,
        Err(e) => return (400, json!({"error": format!("invalid tool policy: {e}")})),
    };
    let mut cfg = match read(pool) {
        Ok(cfg) => cfg,
        Err(e) => return (500, json!({"error": e.to_string()})),
    };
    if cfg.server(&server).is_none() {
        return (404, json!({"error": format!("no server {server}")}));
    }
    let enh = cfg.enhance_for_mut(&server);
    if policy.is_empty() {
        enh.tools.remove(&tool);
    } else {
        enh.tools.insert(tool, policy);
    }
    if enh.is_empty() {
        cfg.remove_enhancements(&server);
    }
    if let Err(e) = config::save(pool.config_path(), &cfg) {
        return (500, json!({"error": e.to_string()}));
    }
    pool.apply_config(&cfg).await;
    let detailed = pool.list_all_detailed(Some(&server), true).await;
    let tools: Vec<Value> = detailed.iter().map(detailed_tool_json).collect();
    (200, json!({"tools": tools}))
}

async fn tools(pool: &Pool, query: &HashMap<String, String>) -> (u16, Value) {
    let server = query
        .get("server")
        .map(String::as_str)
        .filter(|s| !s.is_empty());
    let include_disabled = query
        .get("includeDisabled")
        .is_some_and(|v| v == "true" || v == "1");
    let cached_only = query
        .get("cachedOnly")
        .is_some_and(|v| v == "true" || v == "1");
    let listed = if cached_only {
        pool.cached_all_detailed(server, include_disabled).await
    } else {
        pool.list_all_detailed(server, include_disabled).await
    };
    let tools: Vec<Value> = listed.iter().map(detailed_tool_json).collect();
    (200, json!({"tools": tools}))
}

async fn tool_detail(pool: &Pool, raw_server: &str, raw_tool: &str) -> (u16, Value) {
    let Some(server) = decode_name(raw_server) else {
        return (400, json!({"error": "bad server name"}));
    };
    let Some(tool_query) = decode_name(raw_tool) else {
        return (400, json!({"error": "bad tool name"}));
    };
    let listed = pool.list_all_detailed(Some(&server), true).await;
    let found = listed.iter().find(|d| {
        d.exposed.tool == tool_query
            || commands::kebab(&d.exposed.tool) == commands::kebab(&tool_query)
            || d.policy
                .as_ref()
                .and_then(|p| p.alias.as_deref())
                .is_some_and(|a| commands::kebab(a) == commands::kebab(&tool_query))
    });
    let Some(item) = found else {
        return (
            404,
            json!({"error": format!("{server} has no tool {tool_query}")}),
        );
    };
    let before_owned = pool.previous_tool(&server, &item.exposed.tool).await;
    let before = before_owned.as_ref().map(|(t, at)| (t, *at));
    let cli_help = commands::help_text(&item.exposed, before);
    (
        200,
        json!({
            "tool": detailed_tool_json(item),
            "cliHelp": cli_help,
            "compactSchema": commands::compact_schema(&item.exposed),
            "policy": item.policy,
            "effectiveAnnotations": item.effective_annotations,
            "previousDiff": item.previous_diff,
            "changedAt": item.changed_at,
        }),
    )
}

async fn search(pool: &Pool, query: &HashMap<String, String>) -> (u16, Value) {
    let q = query.get("q").map(|s| s.trim()).unwrap_or("");
    let server = query
        .get("server")
        .map(String::as_str)
        .filter(|s| !s.is_empty());
    let limit = query
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(15)
        .clamp(1, 100);
    let listed = pool.list_all_detailed(server, false).await;

    let mut scored: Vec<(u32, &DetailedTool)> = if q.is_empty() {
        listed.iter().map(|d| (0u32, d)).collect()
    } else {
        listed
            .iter()
            .filter_map(|d| score_tool(d, q).map(|s| (s, d)))
            .collect()
    };

    if q.is_empty() {
        scored.sort_by(|(_, a), (_, b)| {
            a.exposed
                .server
                .cmp(&b.exposed.server)
                .then_with(|| tool_display_name(&a.exposed).cmp(&tool_display_name(&b.exposed)))
        });
    } else {
        scored.sort_by(|(sa, a), (sb, b)| {
            sb.cmp(sa)
                .then_with(|| a.exposed.server.cmp(&b.exposed.server))
                .then_with(|| tool_display_name(&a.exposed).cmp(&tool_display_name(&b.exposed)))
        });
    }

    let total_matched = scored.len();
    let results: Vec<Value> = scored
        .into_iter()
        .take(limit)
        .map(|(score, item)| {
            let display = tool_display_name(&item.exposed);
            let mut obj = json!({
                "server": item.exposed.server,
                "tool": display,
                "backendName": item.exposed.tool,
                "originSource": item.origin_source,
                "routerName": item.exposed.router_name,
                "description": item.exposed.spec.description.clone().unwrap_or_default(),
                "requireConfirm": item.require_confirm,
                "requiredFlags": commands::required_flags(&item.exposed),
                "cliCommand": shims::cli_command_for(&item.exposed.server, &display),
                "shimCommand": shims::tool_shim_name(&item.exposed.server, &display),
                "score": score,
            });
            if let Some(alias) = item
                .policy
                .as_ref()
                .and_then(|p| p.alias.as_deref())
                .filter(|s| !s.is_empty())
            {
                obj["alias"] = Value::String(alias.to_string());
            }
            if let Some(title) = item.exposed.spec.title.as_deref().filter(|s| !s.is_empty()) {
                obj["title"] = Value::String(title.to_string());
            }
            if let Some(ann) = effective_annotations_json(&item.effective_annotations) {
                obj["annotations"] = ann;
            }
            obj
        })
        .collect();

    (
        200,
        json!({
            "query": q,
            "totalMatched": total_matched,
            "results": results,
        }),
    )
}

pub(crate) fn score_tool(item: &DetailedTool, query: &str) -> Option<u32> {
    let q_lower = query.trim().to_lowercase();
    let tokens: Vec<&str> = q_lower.split_whitespace().collect();
    if tokens.is_empty() {
        return Some(0);
    }
    let q_kebab = commands::kebab(&q_lower.replace(' ', "-"));

    let server_l = item.exposed.server.to_lowercase();
    let server_k = commands::kebab(&item.exposed.server);
    let backend_l = item.exposed.tool.to_lowercase();
    let backend_k = commands::kebab(&item.exposed.tool);
    let alias_l = item
        .policy
        .as_ref()
        .and_then(|p| p.alias.as_deref())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    let alias_k = alias_l.as_deref().map(commands::kebab);
    let display_k = commands::kebab(&tool_display_name(&item.exposed));
    let router_l = item.exposed.router_name.to_lowercase();
    let title_l = item
        .exposed
        .spec
        .title
        .as_deref()
        .unwrap_or("")
        .to_lowercase();
    let desc_l = item
        .exposed
        .spec
        .description
        .as_deref()
        .unwrap_or("")
        .to_lowercase();

    let mut param_names: Vec<(String, String)> = Vec::new();
    let mut param_descs: Vec<String> = Vec::new();
    if let Some(props) = item
        .exposed
        .spec
        .input_schema
        .as_ref()
        .and_then(|s| s.get("properties"))
        .and_then(Value::as_object)
    {
        for (name, spec) in props {
            param_names.push((name.to_lowercase(), commands::kebab(name)));
            if let Some(d) = spec.get("description").and_then(Value::as_str) {
                if !d.is_empty() {
                    param_descs.push(d.to_lowercase());
                }
            }
        }
    }

    let mut total: u32 = 0;
    for tok in &tokens {
        let tok_k = commands::kebab(tok);
        let mut best: u32 = 0;

        // Exact match on backend name, alias, or router name.
        if backend_l == *tok
            || backend_k == tok_k
            || alias_l.as_deref() == Some(*tok)
            || alias_k.as_deref() == Some(tok_k.as_str())
            || router_l == *tok
        {
            best = best.max(100);
        } else if backend_l.starts_with(tok)
            || backend_k.starts_with(&tok_k)
            || alias_l.as_deref().is_some_and(|a| a.starts_with(tok))
            || alias_k.as_deref().is_some_and(|a| a.starts_with(&tok_k))
            || router_l.starts_with(tok)
        {
            best = best.max(70);
        } else if backend_l.contains(tok)
            || backend_k.contains(&tok_k)
            || alias_l.as_deref().is_some_and(|a| a.contains(tok))
            || alias_k.as_deref().is_some_and(|a| a.contains(&tok_k))
            || router_l.contains(tok)
        {
            best = best.max(50);
        }

        if server_l == *tok || server_k == tok_k {
            best = best.max(60);
        } else if server_l.starts_with(tok) || server_k.starts_with(&tok_k) {
            best = best.max(40);
        } else if server_l.contains(tok) || server_k.contains(&tok_k) {
            best = best.max(30);
        }

        if !title_l.is_empty() {
            if title_l == *tok {
                best = best.max(45);
            } else if title_l.contains(tok) {
                best = best.max(35);
            }
        }

        for (pl, pk) in &param_names {
            if pl == tok || pk == &tok_k {
                best = best.max(28);
            } else if pl.starts_with(tok) || pk.starts_with(&tok_k) {
                best = best.max(22);
            } else if pl.contains(tok) || pk.contains(&tok_k) {
                best = best.max(18);
            }
        }

        if desc_l.contains(tok) {
            best = best.max(15);
        }

        if param_descs.iter().any(|d| d.contains(tok)) {
            best = best.max(10);
        }

        if best == 0 {
            return None;
        }
        total = total.saturating_add(best);
    }

    // Full-query identifier bonus: exact > prefix > substring.
    let srv_display = format!("{server_l} {display_k}");
    let srv_backend = format!("{server_l} {backend_l}");
    if backend_l == q_lower
        || backend_k == q_kebab
        || alias_l.as_deref() == Some(q_lower.as_str())
        || alias_k.as_deref() == Some(q_kebab.as_str())
        || router_l == q_lower
        || srv_display == q_lower
        || srv_backend == q_lower
    {
        total = total.saturating_add(200);
    } else if backend_l.starts_with(&q_lower)
        || backend_k.starts_with(&q_kebab)
        || alias_l.as_deref().is_some_and(|a| a.starts_with(&q_lower))
        || alias_k.as_deref().is_some_and(|a| a.starts_with(&q_kebab))
        || router_l.starts_with(&q_lower)
    {
        total = total.saturating_add(100);
    } else if backend_l.contains(&q_lower)
        || backend_k.contains(&q_kebab)
        || alias_l.as_deref().is_some_and(|a| a.contains(&q_lower))
        || alias_k.as_deref().is_some_and(|a| a.contains(&q_kebab))
        || router_l.contains(&q_lower)
    {
        total = total.saturating_add(50);
    }

    Some(total)
}

async fn skill(pool: &Pool, query: &HashMap<String, String>) -> (u16, Value) {
    let server_filter = query
        .get("server")
        .map(String::as_str)
        .filter(|s| !s.is_empty());
    let abouts = pool.server_abouts().await;
    let matched_servers: Vec<(String, Option<String>)> = match server_filter {
        Some(filter) => {
            let matched = {
                let names: Vec<&str> = abouts.iter().map(|(n, _)| n.as_str()).collect();
                match commands::match_name(filter, names) {
                    Match::Found(s) => Some(s.to_string()),
                    _ => None,
                }
            };
            match matched {
                Some(s) => abouts.into_iter().filter(|(n, _)| *n == s).collect(),
                None => Vec::new(),
            }
        }
        None => abouts,
    };

    let detailed = pool.list_all_detailed(server_filter, false).await;
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for item in &detailed {
        *counts.entry(item.exposed.server.as_str()).or_insert(0) += 1;
    }

    let server_count = matched_servers.len();
    let tool_count = detailed.len();
    let srv_word = if server_count == 1 {
        "server"
    } else {
        "servers"
    };
    let tool_word = if tool_count == 1 { "tool" } else { "tools" };

    let mut lines = vec![
        "# Loom Dynamic MCP CLI".to_string(),
        String::new(),
        "Discover and call live MCP tools on demand without dumping schemas into context. Schemas are validated live by the daemon on every call.".to_string(),
        String::new(),
        format!("## Enabled Servers ({server_count} {srv_word}, {tool_count} {tool_word})"),
    ];
    if matched_servers.is_empty() {
        lines.push("- None enabled (add with `loom server add <name> -- <cmd>`).".into());
    } else {
        for (name, about) in &matched_servers {
            let n = counts.get(name.as_str()).copied().unwrap_or(0);
            let tw = if n == 1 { "tool" } else { "tools" };
            match about.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(desc) => lines.push(format!("- `{name}` ({n} {tw}) — {desc}")),
                None => lines.push(format!("- `{name}` ({n} {tw})")),
            }
        }
    }
    lines.push(String::new());
    lines.push("## Progressive Workflow".into());
    lines.push("1. Find tools: `loom search \"<keywords>\" [--server <name>]`".into());
    lines.push("2. Inspect live flags: `loom describe <server> <tool>`".into());
    lines.push("3. Validate without executing: `loom <server> <tool> --dry-run [flags]`".into());
    lines.push("4. Run with structured output: `loom <server> <tool> [flags] --output json` (pass `--yes` for guarded tools)".into());
    lines.push("5. Async jobs: `loom <server> <tool> --async [flags]` then `loom task wait <id>` / `loom task cancel <id>`".into());
    lines.push("6. Resources & prompts: `loom resource list|read <uri>`, `loom prompt list|get <server> <name>`".into());
    lines.push(String::new());
    lines.push("Refused calls return `kind`, `suggest`, `missingRequired`, `nextCommand`, and compact `schema` so you can fix flags in one turn.".into());

    let markdown = lines.join("\n");
    let estimated_tokens = markdown.len().div_ceil(4);
    (
        200,
        json!({
            "markdown": markdown,
            "servers": server_count,
            "tools": tool_count,
            "estimatedTokens": estimated_tokens,
        }),
    )
}

async fn list_resources(pool: &Pool, query: &HashMap<String, String>) -> (u16, Value) {
    let server = query
        .get("server")
        .map(String::as_str)
        .filter(|s| !s.is_empty());
    let resources = pool.list_resources_for(server).await;
    (200, json!({"resources": resources}))
}

async fn list_resource_templates(pool: &Pool, query: &HashMap<String, String>) -> (u16, Value) {
    let server = query
        .get("server")
        .map(String::as_str)
        .filter(|s| !s.is_empty());
    let templates = pool.list_resource_templates_for(server).await;
    (200, json!({"resourceTemplates": templates}))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadResourceBody {
    uri: String,
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    source: Option<String>,
}

async fn read_resource(pool: &Pool, body: &[u8]) -> (u16, Value) {
    let req: ReadResourceBody = match serde_json::from_slice(body) {
        Ok(b) => b,
        Err(e) => return (400, json!({"error": format!("invalid read request: {e}")})),
    };
    if req.uri.trim().is_empty() {
        return (400, json!({"error": "uri is required"}));
    }
    let source = req.source.as_deref().unwrap_or("cli");
    let server = req.server.as_deref().filter(|s| !s.is_empty());
    if let Some(explicit) = server {
        let servers: Vec<String> = pool
            .server_abouts()
            .await
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        match commands::match_name(explicit, servers.iter().map(String::as_str)) {
            Match::Found(_) => {}
            Match::Ambiguous(both) => {
                return (
                    422,
                    json!({
                        "kind": "ambiguous",
                        "error": format!("{explicit} could be {}", both.join(" or ")),
                        "server": explicit,
                    }),
                )
            }
            Match::None => {
                return (
                    404,
                    json!({
                        "kind": "unknown_server",
                        "error": format!("no server {explicit}"),
                        "server": explicit,
                        "serving": servers,
                    }),
                )
            }
        }
    }
    match pool.read_resource_traced(&req.uri, server, source).await {
        Ok(result) => (200, json!({"result": result})),
        Err(e) => (502, json!({"error": e.to_string()})),
    }
}

async fn list_prompts(pool: &Pool, query: &HashMap<String, String>) -> (u16, Value) {
    let server = query
        .get("server")
        .map(String::as_str)
        .filter(|s| !s.is_empty());
    let prompts = pool.list_prompts_for(server).await;
    (200, json!({"prompts": prompts}))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetPromptBody {
    server: String,
    name: String,
    #[serde(default)]
    arguments: Option<Value>,
    #[serde(default)]
    source: Option<String>,
}

async fn get_prompt(pool: &Pool, body: &[u8]) -> (u16, Value) {
    let req: GetPromptBody = match serde_json::from_slice(body) {
        Ok(b) => b,
        Err(e) => {
            return (
                400,
                json!({"error": format!("invalid prompt request: {e}")}),
            )
        }
    };
    if req.server.trim().is_empty() || req.name.trim().is_empty() {
        return (400, json!({"error": "server and name are required"}));
    }
    let servers: Vec<String> = pool
        .server_abouts()
        .await
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    let server = match commands::match_name(&req.server, servers.iter().map(String::as_str)) {
        Match::Found(s) => s.to_string(),
        Match::Ambiguous(both) => {
            return (
                422,
                json!({
                    "kind": "ambiguous",
                    "error": format!("{} could be {}", req.server, both.join(" or ")),
                    "server": req.server,
                }),
            )
        }
        Match::None => {
            return (
                404,
                json!({
                    "kind": "unknown_server",
                    "error": format!("no server {}", req.server),
                    "server": req.server,
                    "serving": servers,
                }),
            )
        }
    };
    let source = req.source.as_deref().unwrap_or("cli");
    match pool
        .get_prompt_traced(&server, &req.name, req.arguments, source)
        .await
    {
        Ok(result) => (200, json!({"result": result})),
        Err(e) => (502, json!({"error": e.to_string()})),
    }
}

async fn task_detail(pool: &Pool, raw_id: &str) -> (u16, Value) {
    let Some(id) = decode_name(raw_id) else {
        return (400, json!({"error": "bad task id"}));
    };
    match pool.tasks().get_detail(&id).await {
        Some(detail) => (
            200,
            serde_json::to_value(detail).unwrap_or_else(|_| json!({})),
        ),
        None => (
            404,
            json!({
                "kind": "unknown_task",
                "error": format!("unknown task {id}"),
            }),
        ),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskWaitBody {
    #[serde(default)]
    timeout_secs: Option<f64>,
}

async fn task_wait(pool: &Pool, raw_id: &str, body: &[u8]) -> (u16, Value) {
    let Some(id) = decode_name(raw_id) else {
        return (400, json!({"error": "bad task id"}));
    };
    let req: TaskWaitBody = if body.is_empty() {
        TaskWaitBody::default()
    } else {
        match serde_json::from_slice(body) {
            Ok(b) => b,
            Err(e) => return (400, json!({"error": format!("invalid wait body: {e}")})),
        }
    };
    let secs = req
        .timeout_secs
        .filter(|v| v.is_finite())
        .unwrap_or(30.0)
        .clamp(0.0, 300.0);
    let timeout = Duration::from_secs_f64(secs);
    match pool.tasks().wait(&id, timeout).await {
        Some(wait_res) => (
            200,
            serde_json::to_value(wait_res).unwrap_or_else(|_| json!({})),
        ),
        None => (
            404,
            json!({
                "kind": "unknown_task",
                "error": format!("unknown task {id}"),
            }),
        ),
    }
}

async fn task_cancel(pool: &Pool, raw_id: &str) -> (u16, Value) {
    let Some(id) = decode_name(raw_id) else {
        return (400, json!({"error": "bad task id"}));
    };
    match pool.tasks().cancel(&id).await {
        Some(task) => {
            pool.audit().bump_event();
            (200, json!({"task": task}))
        }
        None => (
            404,
            json!({
                "kind": "unknown_task",
                "error": format!("unknown task {id}"),
            }),
        ),
    }
}

fn effective_annotations_json(eff: &EffectiveAnnotations) -> Option<Value> {
    if eff.title.is_none()
        && eff.read_only_hint.is_none()
        && eff.destructive_hint.is_none()
        && eff.idempotent_hint.is_none()
        && eff.open_world_hint.is_none()
    {
        return None;
    }
    serde_json::to_value(eff).ok()
}

fn detailed_tool_json(item: &DetailedTool) -> Value {
    let mut obj = enhance::tool_to_json_for_version(
        &item.exposed,
        item.policy.as_ref(),
        item.upstream_icons.as_ref(),
        protocol::PROTOCOL_VERSION,
    );
    let display = tool_display_name(&item.exposed);
    if let Some(map) = obj.as_object_mut() {
        map.insert("server".into(), Value::String(item.exposed.server.clone()));
        map.insert(
            "backendName".into(),
            Value::String(item.exposed.tool.clone()),
        );
        map.insert(
            "originSource".into(),
            Value::String(item.origin_source.clone()),
        );
        map.insert(
            "cliCommand".into(),
            Value::String(shims::cli_command_for(&item.exposed.server, &display)),
        );
        map.insert(
            "shimCommand".into(),
            Value::String(shims::tool_shim_name(&item.exposed.server, &display)),
        );
        map.insert("enabled".into(), Value::Bool(item.enabled));
        if let Some(alias) = item.policy.as_ref().and_then(|p| p.alias.clone()) {
            map.insert("alias".into(), Value::String(alias));
        }
        map.insert("requireConfirm".into(), Value::Bool(item.require_confirm));
        if let Some(at) = item.changed_at {
            map.insert("changedAt".into(), json!(at));
        }
        if let Some(diff) = &item.previous_diff {
            map.insert("schemaDiff".into(), json!(diff));
        }
    }
    obj
}

fn tool_display_name(tool: &ExposedTool) -> String {
    let prefix = format!("{}__", tool.server);
    tool.router_name
        .strip_prefix(&prefix)
        .filter(|s| !s.is_empty())
        .unwrap_or(&tool.tool)
        .to_string()
}

fn traces(pool: &Pool, query: &HashMap<String, String>) -> (u16, Value) {
    let server = query
        .get("server")
        .map(String::as_str)
        .filter(|s| !s.is_empty());
    let limit = query
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(100);
    let since = query
        .get("since")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let traces = pool.audit().list(server, limit, since);
    (
        200,
        json!({
            "traces": traces,
            "eventSeq": pool.audit().event_seq(),
        }),
    )
}

fn events(pool: &Pool, query: &HashMap<String, String>) -> (u16, Value) {
    let since = query
        .get("since")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    let seq = pool.audit().event_seq();
    (
        200,
        json!({
            "eventSeq": seq,
            "changed": seq != since,
        }),
    )
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncShimsBody {
    #[serde(default)]
    mode: Option<ShimMode>,
}

async fn sync_shims(pool: &Pool, body: &[u8]) -> (u16, Value) {
    let req: SyncShimsBody = if body.iter().all(|b| b.is_ascii_whitespace()) {
        SyncShimsBody::default()
    } else {
        match serde_json::from_slice(body) {
            Ok(b) => b,
            Err(e) => {
                return (
                    400,
                    json!({"error": format!("invalid shims sync body: {e}")}),
                )
            }
        }
    };
    if let Some(mode) = req.mode {
        let mut cfg = match read(pool) {
            Ok(cfg) => cfg,
            Err(e) => return (500, json!({"error": e.to_string()})),
        };
        cfg.shim_mode = Some(mode);
        cfg.auto_shims = mode != ShimMode::Off;
        if let Err(e) = config::save(pool.config_path(), &cfg) {
            return (500, json!({"error": e.to_string()}));
        }
        pool.apply_config(&cfg).await;
    }
    match pool.sync_shims_now().await {
        Ok(report) => (
            200,
            serde_json::to_value(report).unwrap_or_else(|_| json!({})),
        ),
        Err(e) => (500, json!({"error": e.to_string()})),
    }
}

async fn reload(pool: &Pool) -> (u16, Value) {
    let cfg = match read(pool) {
        Ok(cfg) => cfg,
        Err(e) => return (500, json!({"error": e.to_string()})),
    };
    pool.apply_config(&cfg).await;
    (200, json!({"ok": true, "servers": cfg.servers.len()}))
}

fn mcp_config(pool: &Pool) -> (u16, Value) {
    let cfg = match read(pool) {
        Ok(cfg) => cfg,
        Err(e) => return (500, json!({"error": e.to_string()})),
    };
    let listen = config::bound_addr().unwrap_or_else(|| cfg.listen_addr());
    let url = format!("http://{listen}/mcp");
    let stdio_command = "loom serve --stdio".to_string();
    let generic = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "loom": {
                "type": "http",
                "url": url,
            }
        }
    }))
    .unwrap_or_default();
    let claude = format!("claude mcp add --transport http loom {url}");
    let cursor = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "loom": {
                "url": url,
            }
        }
    }))
    .unwrap_or_default();
    let codex = format!("[mcp_servers.loom]\nurl = \"{url}\"");
    (
        200,
        json!({
            "url": url,
            "stdioCommand": stdio_command,
            "snippets": {
                "claude": claude,
                "cursor": cursor,
                "codex": codex,
                "generic": generic,
            }
        }),
    )
}

#[derive(Debug, Deserialize)]
struct CompleteBody {
    #[serde(default)]
    words: Vec<String>,
}

async fn complete(pool: &Pool, body: &[u8]) -> (u16, Value) {
    let req: CompleteBody = match serde_json::from_slice(body) {
        Ok(b) => b,
        Err(e) => return (400, json!({"error": format!("invalid complete body: {e}")})),
    };
    let words = &req.words;
    let abouts = pool.server_abouts().await;

    // 0 or 1 word -> complete server names.
    if words.len() <= 1 {
        let prefix = words.first().map(String::as_str).unwrap_or("");
        return (
            200,
            json!({"candidates": server_candidates(&abouts, prefix)}),
        );
    }

    // Handle subcommands (`call`, `describe`, `inspect`, `resource`, `prompt`, `task`).
    match words[0].as_str() {
        "call" => return complete_direct_server(pool, &abouts, &words[1..]).await,
        "describe" => {
            let sub = &words[1..];
            if sub.len() == 1 {
                return (
                    200,
                    json!({"candidates": server_candidates(&abouts, &sub[0])}),
                );
            }
            if sub.len() == 2 {
                return complete_direct_server(pool, &abouts, sub).await;
            }
            return (200, json!({"candidates": []}));
        }
        "inspect" => {
            if words.len() == 2 {
                return (
                    200,
                    json!({"candidates": server_candidates(&abouts, &words[1])}),
                );
            }
            return (200, json!({"candidates": []}));
        }
        "resource" | "resources" => return complete_resource(pool, &abouts, &words[1..]).await,
        "prompt" | "prompts" => return complete_prompt(pool, &abouts, &words[1..]).await,
        "task" | "tasks" => return complete_task(pool, &words[1..]).await,
        _ => {}
    }

    // Direct `<server> <tool> --flag` invocation.
    complete_direct_server(pool, &abouts, words).await
}

fn server_candidates(abouts: &[(String, Option<String>)], prefix: &str) -> Vec<Value> {
    abouts
        .iter()
        .filter(|(n, _)| n.starts_with(prefix))
        .map(|(n, about)| {
            let mut entry = json!({"value": n});
            if let Some(desc) = about {
                entry["description"] = Value::String(desc.clone());
            }
            entry
        })
        .collect()
}

fn static_candidates(items: &[(&str, &str)], prefix: &str) -> Vec<Value> {
    items
        .iter()
        .filter(|(v, _)| v.starts_with(prefix))
        .map(|(v, d)| json!({"value": v, "description": d}))
        .collect()
}

async fn complete_resource(
    pool: &Pool,
    abouts: &[(String, Option<String>)],
    sub: &[String],
) -> (u16, Value) {
    if sub.len() <= 1 {
        let prefix = sub.first().map(String::as_str).unwrap_or("");
        let candidates = static_candidates(
            &[
                ("list", "List available MCP resources"),
                ("templates", "List MCP resource URI templates"),
                ("read", "Read a resource by URI"),
            ],
            prefix,
        );
        return (200, json!({"candidates": candidates}));
    }
    let current = sub.last().map(String::as_str).unwrap_or("");
    let prev = sub
        .get(sub.len().saturating_sub(2))
        .map(String::as_str)
        .unwrap_or("");
    if prev == "--server" {
        return (
            200,
            json!({"candidates": server_candidates(abouts, current)}),
        );
    }
    if prev == "--output" {
        return (200, json!({"candidates": output_mode_candidates(current)}));
    }
    match sub[0].as_str() {
        "read" => {
            if current.starts_with('-') {
                let candidates = static_candidates(
                    &[
                        ("--server", "Route resource read to a specific server"),
                        ("--output", "Output format (text, json, or raw)"),
                        ("--max-chars", "Maximum characters before spilling to file"),
                        ("--no-truncate", "Disable output truncation"),
                    ],
                    current,
                );
                return (200, json!({"candidates": candidates}));
            }
            let resources = pool.list_resources_for(None).await;
            let candidates: Vec<Value> = resources
                .into_iter()
                .filter_map(|r| {
                    let uri = r.get("uri").and_then(Value::as_str)?;
                    if !uri.starts_with(current) {
                        return None;
                    }
                    let mut entry = json!({"value": uri});
                    let desc = r
                        .get("description")
                        .or_else(|| r.get("name"))
                        .and_then(Value::as_str);
                    if let Some(d) = desc {
                        entry["description"] = Value::String(d.to_string());
                    }
                    Some(entry)
                })
                .collect();
            (200, json!({"candidates": candidates}))
        }
        "list" | "templates" => {
            let candidates = static_candidates(
                &[
                    ("--server", "Filter to one server"),
                    ("--json", "Print raw JSON response"),
                ],
                current,
            );
            (200, json!({"candidates": candidates}))
        }
        _ => (200, json!({"candidates": []})),
    }
}

async fn complete_prompt(
    pool: &Pool,
    abouts: &[(String, Option<String>)],
    sub: &[String],
) -> (u16, Value) {
    if sub.len() <= 1 {
        let prefix = sub.first().map(String::as_str).unwrap_or("");
        let candidates = static_candidates(
            &[
                ("list", "List available MCP prompts"),
                ("get", "Render a prompt from a server"),
            ],
            prefix,
        );
        return (200, json!({"candidates": candidates}));
    }
    let current = sub.last().map(String::as_str).unwrap_or("");
    let prev = sub
        .get(sub.len().saturating_sub(2))
        .map(String::as_str)
        .unwrap_or("");
    if prev == "--server" {
        return (
            200,
            json!({"candidates": server_candidates(abouts, current)}),
        );
    }
    match sub[0].as_str() {
        "list" => {
            let candidates = static_candidates(
                &[
                    ("--server", "Filter to one server"),
                    ("--json", "Print raw JSON response"),
                ],
                current,
            );
            (200, json!({"candidates": candidates}))
        }
        "get" => {
            if sub.len() == 2 {
                return (
                    200,
                    json!({"candidates": server_candidates(abouts, &sub[1])}),
                );
            }
            let server_names: Vec<&str> = abouts.iter().map(|(n, _)| n.as_str()).collect();
            let Match::Found(server) = commands::match_name(&sub[1], server_names) else {
                return (200, json!({"candidates": []}));
            };
            let prompts = pool.list_prompts_for(Some(server)).await;
            if sub.len() == 3 {
                let prefix = &sub[2];
                let candidates: Vec<Value> = prompts
                    .into_iter()
                    .filter_map(|p| {
                        let name = p.get("name").and_then(Value::as_str)?;
                        if !name.starts_with(prefix.as_str()) {
                            return None;
                        }
                        let mut entry = json!({"value": name});
                        if let Some(d) = p.get("description").and_then(Value::as_str) {
                            entry["description"] = Value::String(d.to_string());
                        }
                        Some(entry)
                    })
                    .collect();
                return (200, json!({"candidates": candidates}));
            }
            let prompt = prompts
                .into_iter()
                .find(|p| p.get("name").and_then(Value::as_str) == Some(sub[2].as_str()));
            if prev == "--output" {
                return (200, json!({"candidates": output_mode_candidates(current)}));
            }
            if prev == "--arg" {
                let candidates: Vec<Value> = prompt
                    .as_ref()
                    .and_then(|p| p.get("arguments"))
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|arg| {
                        let name = arg.get("name").and_then(Value::as_str)?;
                        let val = format!("{name}=");
                        if !val.starts_with(current) {
                            return None;
                        }
                        let mut entry = json!({"value": val});
                        if let Some(d) = arg.get("description").and_then(Value::as_str) {
                            entry["description"] = Value::String(d.to_string());
                        }
                        Some(entry)
                    })
                    .collect();
                return (200, json!({"candidates": candidates}));
            }
            let Some(prompt) = prompt else {
                return (200, json!({"candidates": []}));
            };
            let mut candidates: Vec<Value> = prompt
                .get("arguments")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|arg| {
                    let name = arg.get("name").and_then(Value::as_str)?;
                    let val = format!("--arg={name}=");
                    if !val.starts_with(current) {
                        return None;
                    }
                    let mut entry = json!({"value": val});
                    if let Some(d) = arg.get("description").and_then(Value::as_str) {
                        entry["description"] = Value::String(d.to_string());
                    }
                    Some(entry)
                })
                .collect();
            let has_named_args = prompt
                .get("arguments")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            if !has_named_args && "--arg".starts_with(current) {
                candidates.push(json!({
                    "value": "--arg",
                    "description": "Pass prompt argument as KEY=VALUE",
                }));
            }
            candidates.extend(static_candidates(
                &[
                    (
                        "--json-args",
                        "Base JSON arguments object, @file, or - for stdin",
                    ),
                    ("--output", "Output format (text, json, or raw)"),
                    ("--max-chars", "Maximum characters before spilling to file"),
                    ("--no-truncate", "Disable output truncation"),
                ],
                current,
            ));
            (200, json!({"candidates": candidates}))
        }
        _ => (200, json!({"candidates": []})),
    }
}

fn output_mode_candidates(prefix: &str) -> Vec<Value> {
    static_candidates(
        &[
            ("text", "Human-readable text"),
            ("json", "Structured JSON"),
            ("raw", "Raw response payload"),
        ],
        prefix,
    )
}

async fn complete_task(pool: &Pool, sub: &[String]) -> (u16, Value) {
    if sub.len() <= 1 {
        let prefix = sub.first().map(String::as_str).unwrap_or("");
        let candidates = static_candidates(
            &[
                ("list", "List proxy async tasks"),
                ("get", "Inspect one async task"),
                ("wait", "Wait for an async task to finish"),
                ("cancel", "Cancel a running async task"),
            ],
            prefix,
        );
        return (200, json!({"candidates": candidates}));
    }
    if sub.len() == 2 && matches!(sub[0].as_str(), "get" | "wait" | "cancel") {
        let prefix = &sub[1];
        let tasks = pool.tasks().list().await;
        let candidates: Vec<Value> = tasks
            .into_iter()
            .filter(|t| t.task_id.starts_with(prefix.as_str()))
            .map(|t| {
                json!({
                    "value": t.task_id,
                    "description": format!("{} {} ({})", t.server, t.tool, t.status),
                })
            })
            .collect();
        return (200, json!({"candidates": candidates}));
    }
    (200, json!({"candidates": []}))
}

async fn complete_direct_server(
    pool: &Pool,
    abouts: &[(String, Option<String>)],
    words: &[String],
) -> (u16, Value) {
    if words.len() <= 1 {
        let prefix = words.first().map(String::as_str).unwrap_or("");
        return (
            200,
            json!({"candidates": server_candidates(abouts, prefix)}),
        );
    }

    let server_names: Vec<&str> = abouts.iter().map(|(n, _)| n.as_str()).collect();
    let Match::Found(server) = commands::match_name(&words[0], server_names) else {
        return (200, json!({"candidates": []}));
    };
    let tools = match pool.server_tools(server, false).await {
        Ok(t) => t,
        Err(_) => return (200, json!({"candidates": []})),
    };

    // Locate the `<tool>` token after any leading loom call flags.
    let mut idx = 1usize;
    while idx + 1 < words.len() {
        match words[idx].as_str() {
            "--yes" | "-y" | "--dry-run" | "--async" => idx += 1,
            "--output" | "--json" => idx += 2,
            w if w.starts_with("--output=") || w.starts_with("--json=") => idx += 1,
            _ => break,
        }
    }

    let current = words.last().map(String::as_str).unwrap_or("");
    let prev = words
        .get(words.len().saturating_sub(2))
        .map(String::as_str)
        .unwrap_or("");

    if prev == "--output" {
        let candidates = static_candidates(
            &[
                ("text", "Human-readable text output"),
                ("json", "Full MCP JSON payload"),
                ("raw", "Unwrapped structuredContent or raw text"),
            ],
            current,
        );
        return (200, json!({"candidates": candidates}));
    }

    // Still typing `<tool>` (or a leading flag before `<tool>`).
    if idx >= words.len().saturating_sub(1) {
        if current.starts_with('-') {
            let candidates = static_candidates(
                &[
                    ("--dry-run", "Validate flags without calling backend"),
                    ("--async", "Run tool asynchronously as a task"),
                    ("--yes", "Confirm guarded or destructive execution"),
                    ("--output", "Output format: text, json, or raw"),
                    ("--json", "Pass base JSON object"),
                    ("--help", "Show server tool list"),
                ],
                current,
            );
            return (200, json!({"candidates": candidates}));
        }
        let prefix = commands::kebab(current);
        let candidates: Vec<Value> = tools
            .iter()
            .filter_map(|t| {
                let display = commands::kebab(&tool_display_name(t));
                if !display.starts_with(&prefix) {
                    return None;
                }
                let mut entry = json!({"value": display});
                if let Some(desc) = &t.spec.description {
                    entry["description"] = Value::String(desc.clone());
                }
                Some(entry)
            })
            .collect();
        return (200, json!({"candidates": candidates}));
    }

    // Completing flags or enum values for `<server> <tool>`.
    let Ok(tool) = find(server, &tools, &words[idx]) else {
        return (200, json!({"candidates": []}));
    };
    let props = tool
        .spec
        .input_schema
        .as_ref()
        .and_then(|s| s.get("properties"))
        .and_then(Value::as_object);
    let Some(props) = props else {
        return (200, json!({"candidates": []}));
    };

    // If previous word was `--flag` for a property with `enum`, suggest choices.
    if let Some(flag_name) = prev.strip_prefix("--") {
        let prop_names: Vec<&str> = props.keys().map(String::as_str).collect();
        if let Match::Found(prop) = commands::match_name(flag_name, prop_names) {
            if let Some(choices) = props[prop].get("enum").and_then(Value::as_array) {
                let candidates: Vec<Value> = choices
                    .iter()
                    .map(|c| match c {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .filter(|s| s.starts_with(current))
                    .map(|s| json!({"value": s}))
                    .collect();
                return (200, json!({"candidates": candidates}));
            }
        }
    }

    // Suggest matching `--flags` from the live schema.
    let typed = current.trim_start_matches('-');
    let typed_kebab = commands::kebab(typed);
    let candidates: Vec<Value> = props
        .iter()
        .filter_map(|(k, spec)| {
            let flag = format!("--{}", commands::kebab(k));
            if !typed_kebab.is_empty() && !commands::kebab(k).starts_with(&typed_kebab) {
                return None;
            }
            let mut entry = json!({"value": flag});
            if let Some(desc) = spec.get("description").and_then(Value::as_str) {
                entry["description"] = Value::String(desc.to_string());
            }
            Some(entry)
        })
        .collect();
    (200, json!({"candidates": candidates}))
}

async fn write_and_apply(pool: &Pool, cfg: &Config) -> (u16, Value) {
    if let Err(e) = config::save(pool.config_path(), cfg) {
        return (500, json!({"error": e.to_string()}));
    }
    pool.apply_config(cfg).await;
    servers(pool).await
}

fn read(pool: &Pool) -> anyhow::Result<Config> {
    config::load(pool.config_path())
}

fn merge_policy_base(base: Option<&Value>, policy: Option<&ToolPolicy>) -> Option<Value> {
    let Some(policy) = policy else {
        return base.cloned();
    };
    if policy.default_args.is_empty() && policy.fixed_args.is_empty() {
        return base.cloned();
    }
    let mut map = serde_json::Map::new();
    for (k, v) in &policy.default_args {
        map.insert(k.clone(), v.clone());
    }
    match base {
        Some(Value::Object(obj)) => {
            for (k, v) in obj {
                map.insert(k.clone(), v.clone());
            }
        }
        Some(other) => return Some(other.clone()),
        None => {}
    }
    for (k, v) in &policy.fixed_args {
        map.insert(k.clone(), v.clone());
    }
    Some(Value::Object(map))
}

fn normalize_enhance(enh: &mut ServerEnhanceConfig) {
    enh.call_secs = enh.call_secs.filter(|n| *n > 0);
    enh.poll_secs = enh.poll_secs.filter(|n| *n > 0);
    enh.cache_ttl_secs = enh.cache_ttl_secs.filter(|n| *n > 0);
    enh.max_concurrency = enh.max_concurrency.filter(|n| *n > 0);
    enh.rate_limit_rpm = enh.rate_limit_rpm.filter(|n| *n > 0);
    enh.include_tools = enh
        .include_tools
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    enh.exclude_tools = enh
        .exclude_tools
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
}

fn split_target(target: &str) -> (&str, HashMap<String, String>) {
    let mut query = HashMap::new();
    let Some((path, raw_q)) = target.split_once('?') else {
        return (target, query);
    };
    for pair in raw_q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        query.insert(percent_decode_query(k), percent_decode_query(v));
    }
    (path, query)
}

fn percent_decode_query(s: &str) -> String {
    percent_decode(&s.replace('+', " "))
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

fn flag_refusal(tool: &ExposedTool, argv: &[String], e: &FlagError) -> (u16, Value) {
    let display = tool_display_name(tool);
    let base = shims::cli_command_for(&tool.server, &display);
    let next_command = match e.kind {
        FlagErrorKind::UnknownFlag => {
            if let (Some(bad), Some(sug)) = (e.flag.as_deref(), e.suggest.as_deref()) {
                let bad_flag = format!("--{bad}");
                let bad_eq = format!("--{bad}=");
                let sug_k = commands::kebab(sug);
                let fixed: Vec<String> = argv
                    .iter()
                    .map(|arg| {
                        if arg == &bad_flag {
                            format!("--{sug_k}")
                        } else if let Some(val) = arg.strip_prefix(&bad_eq) {
                            format!("--{sug_k}={}", format_cli_arg(val))
                        } else {
                            format_cli_arg(arg)
                        }
                    })
                    .collect();
                if fixed.is_empty() {
                    format!("{base} --{sug_k}")
                } else {
                    format!("{base} {}", fixed.join(" "))
                }
            } else {
                format!(
                    "loom describe {} {}",
                    tool.server,
                    commands::kebab(&display)
                )
            }
        }
        FlagErrorKind::Missing if !e.missing_required.is_empty() => {
            let mut parts: Vec<String> = argv.iter().map(|a| format_cli_arg(a)).collect();
            for flag in &e.missing_required {
                let placeholder = flag.trim_start_matches('-');
                parts.push(flag.clone());
                parts.push(format!("<{placeholder}>"));
            }
            format!("{base} {}", parts.join(" "))
        }
        _ => format!(
            "loom describe {} {}",
            tool.server,
            commands::kebab(&display)
        ),
    };

    let mut payload = json!({
        "kind": e.kind.as_str(),
        "error": e.message,
        "server": tool.server,
        "tool": display,
        "flag": e.flag,
        "suggest": e.suggest,
        "removed": e.removed,
        "schema": commands::compact_schema(tool),
        "nextCommand": next_command,
    });
    if !e.missing_required.is_empty() {
        payload["missingRequired"] = json!(e.missing_required);
    }
    (422, payload)
}

fn confirm_refusal(
    guard: &GuardError,
    exposed: &ExposedTool,
    argv: &[String],
    base_json: Option<&Value>,
    is_async: bool,
) -> (u16, Value) {
    let display = tool_display_name(exposed);
    let mut parts = vec!["loom".to_string(), "call".to_string(), "--yes".to_string()];
    if is_async {
        parts.push("--async".to_string());
    }
    if argv.is_empty() {
        if let Some(val) = base_json.filter(|v| !v.is_null()) {
            let serialized = val.to_string();
            if serialized != "{}" && serialized.len() <= 120 {
                parts.push("--json".to_string());
                parts.push(format_cli_arg(&serialized));
            }
        }
    }
    parts.push(guard.server.clone());
    parts.push(commands::kebab(&display));
    for arg in argv {
        parts.push(format_cli_arg(arg));
    }
    (
        403,
        json!({
            "kind": "confirm_required",
            "error": guard.to_string(),
            "server": guard.server,
            "tool": guard.tool,
            "nextCommand": parts.join(" "),
        }),
    )
}

fn format_cli_arg(arg: &str) -> String {
    if arg.is_empty()
        || arg.chars().any(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '\'' | '"' | '\\' | '$' | '`' | '|' | '&' | ';' | '<' | '>' | '(' | ')'
                )
        })
    {
        format!("'{}'", arg.replace('\'', "'\\''"))
    } else {
        arg.to_string()
    }
}
