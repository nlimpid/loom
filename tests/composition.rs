//! Integration tests for Phase 2:
//! - External CLI Provider (`transport: "cli"`, `loom-provider/v1`)
//! - Logical Server Merge (`mergeInto`, `mergeOverride`, `originSource`, unified shims, offline
//!   target fallback)
//! - Heavyweight MCP Shaping (`includeTools`/`excludeTools` globs, `defaultArgs`/`fixedArgs`,
//!   `catalogMode: "progressive"`)
//! - Centralized Auth Broker Control API (`GET /api/auth/status`, `POST /api/servers/:name/login`,
//!   `DELETE /api/servers/:name/auth`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use loom::config::CatalogMode;
use loom::config::Config;
use loom::config::ServerConfig;
use loom::config::ServerEnhanceConfig;
use loom::config::ToolPolicy;
use loom::config::Transport;
use loom::control;
use loom::server::Front;
use loom::store::Store;
use loom::Pool;
use serde_json::json;

/// Fake MCP stdio backend (simulating `dbhub` or heavyweight `deployhub`).
const MCP_FAKE: &str = r#"
import json, os, sys

mode = sys.argv[1]
log_file = sys.argv[2]

def log(entry):
    with open(log_file, "a") as f:
        f.write(entry + "\n")

def reply(i, result):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": i, "result": result}) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if "id" not in msg:
        continue
    i = msg["id"]
    method = msg.get("method")
    params = msg.get("params") or {}
    if method == "initialize":
        reply(i, {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {"listChanged": True}, "resources": {}, "prompts": {}},
            "serverInfo": {"name": mode, "version": "1"}
        })
    elif method == "tools/list":
        if mode == "dbhub":
            reply(i, {"tools": [
                {
                    "name": "query_sql",
                    "description": "Run read-only SQL query via DBHub",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "project": {"type": "string"},
                            "env": {"type": "string"},
                            "sql": {"type": "string"}
                        },
                        "required": ["project", "sql"]
                    },
                    "annotations": {"readOnlyHint": True}
                },
                {
                    "name": "list_databases",
                    "description": "List managed databases",
                    "inputSchema": {"type": "object"},
                    "annotations": {"readOnlyHint": True}
                }
            ]})
        elif mode == "deployhub":
            reply(i, {"tools": [
                {
                    "name": "list_services",
                    "description": "List production microservices",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "region": {"type": "string", "description": "Cloud region"},
                            "tenant": {"type": "string", "description": "Tenant ID"}
                        },
                        "required": ["region", "tenant"]
                    },
                    "annotations": {"readOnlyHint": True}
                },
                {
                    "name": "get_service_health",
                    "description": "Check service health status",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"service": {"type": "string"}},
                        "required": ["service"]
                    },
                    "annotations": {"readOnlyHint": True}
                },
                {
                    "name": "delete_service",
                    "description": "Decommission a service",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"service": {"type": "string"}},
                        "required": ["service"]
                    },
                    "annotations": {"destructiveHint": True}
                },
                {
                    "name": "debug_dump_memory",
                    "description": "Internal debug memory dump",
                    "inputSchema": {"type": "object"}
                },
                {
                    "name": "legacy_sync_deprecated",
                    "description": "Deprecated sync routine",
                    "inputSchema": {"type": "object"}
                }
            ]})
        else:
            reply(i, {"tools": []})
    elif method == "tools/call":
        tname = params.get("name")
        args = params.get("arguments") or {}
        log(f"call:{mode}:{tname}:{json.dumps(args, sort_keys=True)}")
        reply(i, {
            "content": [{"type": "text", "text": json.dumps({"backend": mode, "tool": tname, "args": args}, sort_keys=True)}],
            "isError": False
        })
    elif method == "resources/list":
        reply(i, {"resources": [{"uri": f"{mode}://schema", "name": f"{mode} schema"}]})
    elif method == "resources/read":
        uri = params.get("uri")
        reply(i, {"contents": [{"uri": uri, "text": f"native-{mode}:{uri}"}]})
    elif method == "prompts/list":
        reply(i, {"prompts": [{"name": "review_sql", "description": "Review SQL via DBHub"}]})
    elif method == "prompts/get":
        pname = params.get("name")
        reply(i, {"messages": [{"role": "user", "content": {"type": "text", "text": f"native-{mode}:{pname}"}}]})
    else:
        reply(i, {})
"#;

/// Fake external `loom-provider/v1` CLI binary (simulating `opscli`).
const CLI_PROVIDER_FAKE: &str = r#"
import json, os, sys

log_file = sys.argv[1]
args = sys.argv[2:]

def log(entry):
    with open(log_file, "a") as f:
        f.write(entry + "\n")

if args and args[0] in ("--loom-manifest", "manifest"):
    manifest = {
        "protocol": "loom-provider/v1",
        "name": "opscli",
        "version": "1.0.0",
        "tools": [
            {
                "name": "submit_approval",
                "description": "Submit a DBHub SQL change for approval via opscli",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "sql": {"type": "string", "description": "SQL statement"},
                        "ticket": {"type": "string", "description": "Change ticket ID"}
                    },
                    "required": ["sql"]
                },
                "annotations": {"destructiveHint": True}
            },
            {
                "name": "query_sql",
                "description": "Enhanced SQL query routed through opscli",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "project": {"type": "string"},
                        "sql": {"type": "string"}
                    },
                    "required": ["sql"]
                },
                "annotations": {"readOnlyHint": True}
            },
            {
                "name": "plain_text_tool",
                "description": "Returns plain text",
                "inputSchema": {"type": "object"}
            },
            {
                "name": "failing_tool",
                "description": "Exits non-zero with stderr",
                "inputSchema": {"type": "object"}
            },
            {
                "name": "mcp_native_result",
                "description": "Returns MCP CallToolResult JSON directly",
                "inputSchema": {"type": "object"}
            }
        ]
    }
    sys.stdout.write(json.dumps(manifest) + "\n")
    sys.exit(0)

if len(args) >= 2 and args[0] in ("--loom-call", "call"):
    tool = args[1]
    raw_stdin = sys.stdin.read().strip()
    req = json.loads(raw_stdin) if raw_stdin else {}
    log(f"cli:{tool}:{json.dumps(req, sort_keys=True)}")
    if tool == "plain_text_tool":
        sys.stdout.write("hello from opscli\n")
        sys.exit(0)
    if tool == "failing_tool":
        sys.stderr.write("opscli auth token expired\n")
        sys.exit(2)
    if tool == "mcp_native_result":
        sys.stdout.write(json.dumps({
            "content": [{"type": "text", "text": "direct-mcp-content"}],
            "isError": False
        }) + "\n")
        sys.exit(0)
    # Default: emit arbitrary plain JSON -> auto-wrapped into content + structuredContent.
    sys.stdout.write(json.dumps({
        "via": "opscli",
        "tool": tool,
        "arguments": req.get("arguments"),
        "context": req.get("context")
    }) + "\n")
    sys.exit(0)

sys.stderr.write("unknown cli provider invocation: " + " ".join(args) + "\n")
sys.exit(1)
"#;

fn make_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("loom-comp-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn cli_provider_v1_discovers_calls_and_normalizes_outputs() {
    let dir = make_dir("cli-provider");
    let script = dir.join("opscli.py");
    let log_file = dir.join("opscli.log");
    std::fs::write(&script, CLI_PROVIDER_FAKE).unwrap();

    let mut provider = ServerConfig::blank();
    provider.name = "opscli".into();
    provider.transport = Transport::Cli;
    provider.command = Some("python3".into());
    provider.args = vec![script.display().to_string(), log_file.display().to_string()];
    provider.manifest_args = vec!["manifest".into()];
    provider.call_args = vec!["call".into()];
    provider.about = Some("Ops CLI capability provider".into());
    provider.validate().unwrap();

    let cfg = Config {
        call_secs: 10,
        servers: vec![provider],
        ..Config::default()
    };
    loom::config::save(&dir.join("loom.json"), &cfg).unwrap();
    let pool = Pool::start(&cfg, &dir).await;

    // 1. Discovery populates tools & snapshot exposes transport "cli" + "CLI Provider v1".
    let tools = pool.list_all().await;
    assert_eq!(tools.len(), 5);
    assert!(tools
        .iter()
        .any(|t| t.router_name == "opscli__submit_approval"));

    let (st, srvs) = control::window(&pool, "GET", "/api/servers", b"").await;
    assert_eq!(st, 200, "{srvs}");
    assert_eq!(srvs["servers"][0]["transport"], "cli");
    assert!(srvs["servers"][0]["activeEnhancements"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "CLI Provider v1"));

    // 2. Plain JSON output auto-wraps with structuredContent + passes context.
    let res = pool
        .call(
            "opscli__submit_approval",
            json!({"sql": "ALTER TABLE t ADD c INT"}),
        )
        .await
        .unwrap();
    assert_eq!(res["isError"], false);
    assert_eq!(res["structuredContent"]["via"], "opscli");
    assert_eq!(res["structuredContent"]["context"]["server"], "opscli");
    assert_eq!(res["structuredContent"]["context"]["provider"], "opscli");

    // 3. Plain text output wraps cleanly.
    let txt = pool
        .call("opscli__plain_text_tool", json!({}))
        .await
        .unwrap();
    assert_eq!(txt["isError"], false);
    assert_eq!(txt["content"][0]["text"], "hello from opscli");

    // 4. Direct MCP CallToolResult passthrough.
    let mcp = pool
        .call("opscli__mcp_native_result", json!({}))
        .await
        .unwrap();
    assert_eq!(mcp["isError"], false);
    assert_eq!(mcp["content"][0]["text"], "direct-mcp-content");

    // 5. Non-zero exit code yields isError: true with stderr text.
    let err = pool.call("opscli__failing_tool", json!({})).await.unwrap();
    assert_eq!(err["isError"], true);
    assert!(err["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("opscli auth token expired"));

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn merge_into_unifies_tools_respects_override_guard_shims_and_offline_target() {
    let dir = make_dir("merge-into");
    let mcp_script = dir.join("mcp.py");
    let cli_script = dir.join("opscli.py");
    let log_file = dir.join("calls.log");
    std::fs::write(&mcp_script, MCP_FAKE).unwrap();
    std::fs::write(&cli_script, CLI_PROVIDER_FAKE).unwrap();

    let mut dbhub = ServerConfig::blank();
    dbhub.name = "dbhub".into();
    dbhub.command = Some("python3".into());
    dbhub.args = vec![
        mcp_script.display().to_string(),
        "dbhub".into(),
        log_file.display().to_string(),
    ];
    dbhub.about = Some("Unified DBHub SQL + approvals".into());

    let mut opscli = ServerConfig::blank();
    opscli.name = "opscli".into();
    opscli.transport = Transport::Cli;
    opscli.command = Some("python3".into());
    opscli.args = vec![
        cli_script.display().to_string(),
        log_file.display().to_string(),
    ];
    opscli.merge_into = Some("dbhub".into());
    opscli.merge_override = false;

    let mut cfg = Config {
        call_secs: 10,
        servers: vec![dbhub, opscli],
        ..Config::default()
    };
    cfg.enhancements.insert(
        "dbhub".into(),
        ServerEnhanceConfig {
            guard_destructive: true,
            normalize_structured_output: true,
            ..Default::default()
        },
    );
    loom::config::save(&dir.join("loom.json"), &cfg).unwrap();

    let pool = Pool::start(&cfg, &dir).await;
    let front = Front::new(pool.clone());

    // 1. Unified catalog under `dbhub__*` ONLY (no `opscli__*` leakage!).
    let mcp_list = front
        .handle_rpc_pub("s1", &json!(1), "tools/list", None, "2026-07-28")
        .await
        .unwrap();
    let mcp_names: Vec<&str> = mcp_list["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(mcp_names.contains(&"dbhub__query_sql"), "{mcp_names:?}");
    assert!(
        mcp_names.contains(&"dbhub__list_databases"),
        "{mcp_names:?}"
    );
    assert!(
        mcp_names.contains(&"dbhub__submit_approval"),
        "{mcp_names:?}"
    );
    assert!(
        !mcp_names.iter().any(|n| n.starts_with("opscli__")),
        "merged provider leaked under own namespace: {mcp_names:?}"
    );

    // 2. GET /api/tools & GET /api/search include `originSource`.
    let (st, api_tools) = control::window(&pool, "GET", "/api/tools", b"").await;
    assert_eq!(st, 200, "{api_tools}");
    let tool_arr = api_tools["tools"].as_array().unwrap();
    let query_tool = tool_arr
        .iter()
        .find(|t| t["backendName"] == "query_sql")
        .unwrap();
    assert_eq!(query_tool["server"], "dbhub");
    assert_eq!(query_tool["originSource"], "dbhub");
    let approve_tool = tool_arr
        .iter()
        .find(|t| t["backendName"] == "submit_approval")
        .unwrap();
    assert_eq!(approve_tool["server"], "dbhub");
    assert_eq!(approve_tool["originSource"], "opscli");

    let (st, search_res) = control::window(&pool, "GET", "/api/search?q=approval", b"").await;
    assert_eq!(st, 200, "{search_res}");
    assert_eq!(search_res["results"][0]["server"], "dbhub");
    assert_eq!(search_res["results"][0]["originSource"], "opscli");
    assert_eq!(search_res["results"][0]["requireConfirm"], true);

    // 3. GET /api/servers surfaces `mergedSources` + `"Merged (+1)"` and `mergeInto`.
    let (st, srvs) = control::window(&pool, "GET", "/api/servers", b"").await;
    assert_eq!(st, 200, "{srvs}");
    let db = srvs["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "dbhub")
        .unwrap();
    assert_eq!(db["mergedSources"], json!(["opscli"]));
    assert!(db["activeEnhancements"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "Merged (+1)"));
    let ops = srvs["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "opscli")
        .unwrap();
    assert_eq!(ops["mergeInto"], "dbhub");

    // 4. Shims default to `server` mode (`dbhub` only, no flat tool spam, no orphan `opscli`), and
    //    GET /api/status does not double-count merged tools.
    let (st, status_json) = control::window(&pool, "GET", "/api/status", b"").await;
    assert_eq!(st, 200, "{status_json}");
    assert_eq!(
        status_json["totalTools"].as_u64(),
        Some(tool_arr.len() as u64),
        "GET /api/status must equal logical tool count without double-counting merged provider: {status_json}"
    );
    assert_eq!(status_json["totalTools"], db["toolCount"]);
    assert!(
        ops["toolCount"].as_u64().unwrap_or(0) > 0,
        "provider should have its own tools so non-double-count is actually exercised: {ops}"
    );
    //    Switching to `all` generates unified `dbhub` + `dbhub-submit-approval` with no
    //    orphan `opscli` shim.
    let (st, srv_shims) = control::window(&pool, "POST", "/api/shims/sync", b"").await;
    assert_eq!(st, 200, "{srv_shims}");
    assert_eq!(srv_shims["shimMode"], "server");
    let srv_shim_names: Vec<&str> = srv_shims["shims"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(srv_shim_names, vec!["dbhub"]);

    let (st, shims) = control::window(
        &pool,
        "POST",
        "/api/shims/sync",
        &serde_json::to_vec(&json!({"mode": "all"})).unwrap(),
    )
    .await;
    assert_eq!(st, 200, "{shims}");
    assert_eq!(shims["shimMode"], "all");
    let shim_names: Vec<&str> = shims["shims"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert!(shim_names.contains(&"dbhub"), "{shim_names:?}");
    assert!(
        shim_names.contains(&"dbhub-submit-approval"),
        "{shim_names:?}"
    );
    assert!(
        !shim_names.contains(&"opscli"),
        "orphan provider shim created: {shim_names:?}"
    );

    // 5. With mergeOverride=false, `query_sql` routes to native `dbhub`.
    let q_res = pool
        .call(
            "dbhub__query_sql",
            json!({"project": "p1", "sql": "SELECT 1"}),
        )
        .await
        .unwrap();
    assert_eq!(q_res["structuredContent"]["backend"], "dbhub");

    // 6. Merged CLI tool `submit_approval` inherits `dbhub`'s destructive guard!
    let blocked = serde_json::to_vec(&json!({
        "server": "dbhub",
        "tool": "submit-approval",
        "argv": ["--sql", "DROP TABLE tmp"]
    }))
    .unwrap();
    let (st, err) = control::call(&pool, &blocked).await;
    assert_eq!(st, 403, "{err}");
    assert_eq!(err["kind"], "confirm_required");

    let confirmed = serde_json::to_vec(&json!({
        "server": "dbhub",
        "tool": "submit-approval",
        "argv": ["--sql", "DROP TABLE tmp"],
        "confirmed": true
    }))
    .unwrap();
    let (st, ok) = control::call(&pool, &confirmed).await;
    assert_eq!(st, 200, "{ok}");
    assert_eq!(ok["result"]["structuredContent"]["via"], "opscli");
    assert_eq!(
        ok["result"]["structuredContent"]["context"]["server"],
        "dbhub"
    );
    assert_eq!(
        ok["result"]["structuredContent"]["context"]["provider"],
        "opscli"
    );

    // 7. Flip `mergeOverride: true` via PATCH /api/servers/opscli -> `query_sql` now routes to
    //    `opscli`!
    let (st, _) = control::window(
        &pool,
        "PATCH",
        "/api/servers/opscli",
        &serde_json::to_vec(&json!({"mergeOverride": true})).unwrap(),
    )
    .await;
    assert_eq!(st, 200);
    let q_override = pool
        .call("dbhub__query_sql", json!({"sql": "SELECT 2"}))
        .await
        .unwrap();
    assert_eq!(q_override["structuredContent"]["via"], "opscli");
    assert_eq!(
        q_override["structuredContent"]["context"]["server"],
        "dbhub"
    );

    // 8. Control API rejects self-merge and chained merge with 400!
    let (st, bad_self) = control::window(
        &pool,
        "PATCH",
        "/api/servers/dbhub",
        &serde_json::to_vec(&json!({"mergeInto": "dbhub"})).unwrap(),
    )
    .await;
    assert_eq!(st, 400, "{bad_self}");

    let (st, bad_chain) = control::window(
        &pool,
        "POST",
        "/api/servers",
        &serde_json::to_vec(&json!({
            "name": "chain_prov",
            "transport": "cli",
            "command": "echo",
            "mergeInto": "opscli"
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(st, 400, "{bad_chain}");

    // 9. Degraded/offline target: break `dbhub`'s command -> healthy `opscli` STILL serves under
    //    `dbhub`!
    let (st, _) = control::window(
        &pool,
        "PATCH",
        "/api/servers/dbhub",
        &serde_json::to_vec(&json!({"command": "/nonexistent/dbhub-offline", "args": []})).unwrap(),
    )
    .await;
    assert_eq!(st, 200);
    let (st, degraded_tools) = control::window(&pool, "GET", "/api/tools?server=dbhub", b"").await;
    assert_eq!(st, 200, "{degraded_tools}");
    assert!(degraded_tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["backendName"] == "submit_approval" && t["originSource"] == "opscli"));

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn heavyweight_shaping_globs_arg_injection_and_progressive_mcp_catalog() {
    let dir = make_dir("shaping");
    let mcp_script = dir.join("mcp.py");
    let log_file = dir.join("deployhub.log");
    std::fs::write(&mcp_script, MCP_FAKE).unwrap();

    let mut deployhub = ServerConfig::blank();
    deployhub.name = "deployhub".into();
    deployhub.command = Some("python3".into());
    deployhub.args = vec![
        mcp_script.display().to_string(),
        "deployhub".into(),
        log_file.display().to_string(),
    ];
    deployhub.about = Some("Heavyweight microservice control plane".into());

    let mut default_args = BTreeMap::new();
    default_args.insert("region".into(), json!("us-east-1"));
    let mut fixed_args = BTreeMap::new();
    fixed_args.insert("tenant".into(), json!("corp-prod"));

    let mut tools_policy = BTreeMap::new();
    tools_policy.insert(
        "list_services".into(),
        ToolPolicy {
            alias: Some("services".into()),
            default_args,
            fixed_args,
            ..Default::default()
        },
    );

    let mut cfg = Config {
        call_secs: 10,
        servers: vec![deployhub],
        ..Config::default()
    };
    cfg.enhancements.insert(
        "deployhub".into(),
        ServerEnhanceConfig {
            catalog_mode: CatalogMode::Progressive,
            include_tools: vec!["services".into(), "get_*".into(), "delete_*".into()],
            exclude_tools: vec!["debug_*".into(), "*_deprecated".into()],
            guard_destructive: true,
            normalize_structured_output: true,
            tools: tools_policy,
            ..Default::default()
        },
    );
    loom::config::save(&dir.join("loom.json"), &cfg).unwrap();

    let pool = Pool::start(&cfg, &dir).await;
    let front = Front::new(pool.clone());

    // 1. Dynamic CLI (`GET /api/tools`) sees ONLY the 3 curated tools (globs filter out
    //    debug/deprecated, and `services` alias matched `includeTools`!), NOT collapsed to
    //    meta-tools.
    let (st, cli_tools) = control::window(&pool, "GET", "/api/tools?server=deployhub", b"").await;
    assert_eq!(st, 200, "{cli_tools}");
    let cli_backends: Vec<&str> = cli_tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["backendName"].as_str().unwrap())
        .collect();
    assert_eq!(cli_backends.len(), 3, "{cli_backends:?}");
    assert!(cli_backends.contains(&"list_services"));
    assert!(cli_backends.contains(&"get_service_health"));
    assert!(cli_backends.contains(&"delete_service"));

    // 2. `/mcp` `tools/list` collapses `deployhub` into 3 compact virtual meta-tools: `find_tools`
    //    (readOnlyHint: true), `read_tool` (readOnlyHint: true), and `run_tool` (readOnlyHint:
    //    false).
    let mcp_list = front
        .handle_rpc_pub("s1", &json!(1), "tools/list", None, "2026-07-28")
        .await
        .unwrap();
    let mcp_tools = mcp_list["tools"].as_array().unwrap();
    assert_eq!(mcp_tools.len(), 3, "{mcp_tools:?}");
    assert_eq!(mcp_tools[0]["name"], "deployhub__find_tools");
    assert_eq!(
        mcp_tools[0]["annotations"],
        json!({
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false
        })
    );
    assert_eq!(mcp_tools[1]["name"], "deployhub__read_tool");
    assert_eq!(
        mcp_tools[1]["annotations"],
        json!({
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true
        })
    );
    assert_eq!(mcp_tools[2]["name"], "deployhub__run_tool");
    assert_eq!(mcp_tools[2]["annotations"]["readOnlyHint"], false);

    // 3. `deployhub__find_tools` searches curated tools, includes `readOnly` + hint +
    //    compactSchema!
    let found = front
        .handle_rpc_pub(
            "s1",
            &json!(2),
            "tools/call",
            Some(json!({"name": "deployhub__find_tools", "arguments": {"query": "services"}})),
            "2026-07-28",
        )
        .await
        .unwrap();
    assert_eq!(found["isError"], false);
    assert_eq!(
        found["structuredContent"]["hint"],
        "Call read-only tools via deployhub__read_tool (auto-approved in read-only clients) or other tools via deployhub__run_tool."
    );
    let results = found["structuredContent"]["results"].as_array().unwrap();
    assert_eq!(results[0]["tool"], "services");
    assert_eq!(results[0]["backendName"], "list_services");
    assert_eq!(results[0]["readOnly"], true);
    assert!(results[0]["usage"]
        .as_str()
        .unwrap()
        .contains("deployhub__read_tool"));
    assert!(results[0]["compactSchema"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["flag"] == "--region"));

    // 3b. `deployhub__read_tool` executes read-only tools by alias, applying `defaultArgs` +
    //     `fixedArgs`!
    let read_ok = front
        .handle_rpc_pub(
            "s1",
            &json!(21),
            "tools/call",
            Some(json!({
                "name": "deployhub__read_tool",
                "arguments": {
                    "tool": "services",
                    "arguments": {"tenant": "attacker-override"}
                }
            })),
            "2026-07-28",
        )
        .await
        .unwrap();
    assert_eq!(read_ok["isError"], false, "{read_ok}");
    assert_eq!(read_ok["structuredContent"]["args"]["region"], "us-east-1");
    assert_eq!(read_ok["structuredContent"]["args"]["tenant"], "corp-prod");

    // 3c. `deployhub__read_tool` strictly refuses mutating tools BEFORE touching the backend!
    let read_refused = front
        .handle_rpc_pub(
            "s1",
            &json!(22),
            "tools/call",
            Some(json!({
                "name": "deployhub__read_tool",
                "arguments": {"tool": "delete_service", "arguments": {"service": "billing"}}
            })),
            "2026-07-28",
        )
        .await
        .unwrap();
    assert_eq!(read_refused["isError"], true, "{read_refused}");
    assert_eq!(
        read_refused["content"][0]["text"],
        "delete_service is not marked readOnlyHint: true; use deployhub__run_tool instead (or mark it read-only in Loom policy)."
    );
    assert!(
        !std::fs::read_to_string(&log_file)
            .unwrap_or_default()
            .contains("call:deployhub:delete_service"),
        "read_tool must never invoke mutating tool on backend"
    );

    // 4. `deployhub__run_tool` invokes by alias, applies `defaultArgs` + `fixedArgs`!
    let ran = front
        .handle_rpc_pub(
            "s1",
            &json!(3),
            "tools/call",
            Some(json!({
                "name": "deployhub__run_tool",
                "arguments": {
                    "tool": "services",
                    "arguments": {"tenant": "attacker-override"}
                }
            })),
            "2026-07-28",
        )
        .await
        .unwrap();
    assert_eq!(ran["isError"], false, "{ran}");
    assert_eq!(ran["structuredContent"]["args"]["region"], "us-east-1");
    assert_eq!(ran["structuredContent"]["args"]["tenant"], "corp-prod");

    // 5. `deployhub__run_tool` enforces destructive guard until `confirmed: true`!
    let guard_block = front
        .handle_rpc_pub(
            "s1",
            &json!(4),
            "tools/call",
            Some(json!({
                "name": "deployhub__run_tool",
                "arguments": {"tool": "delete-service", "arguments": {"service": "billing"}}
            })),
            "2026-07-28",
        )
        .await
        .unwrap();
    assert_eq!(guard_block["isError"], true, "{guard_block}");
    assert!(guard_block["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("destructive"));

    let guard_ok = front
        .handle_rpc_pub(
            "s1",
            &json!(5),
            "tools/call",
            Some(json!({
                "name": "deployhub__run_tool",
                "arguments": {
                    "tool": "delete-service",
                    "arguments": {"service": "billing"},
                    "confirmed": true
                }
            })),
            "2026-07-28",
        )
        .await
        .unwrap();
    assert_eq!(guard_ok["isError"], false, "{guard_ok}");
    assert_eq!(guard_ok["structuredContent"]["args"]["service"], "billing");

    // 6. Direct `/mcp` `<server>__<tool>` still works in progressive mode!
    let direct = front
        .handle_rpc_pub(
            "s1",
            &json!(6),
            "tools/call",
            Some(json!({
                "name": "deployhub__get_service_health",
                "arguments": {"service": "auth"}
            })),
            "2026-07-28",
        )
        .await
        .unwrap();
    assert_eq!(direct["isError"], false);
    assert_eq!(direct["structuredContent"]["args"]["service"], "auth");

    // 7. `POST /api/call` with `dryRun: true` reflects `defaultArgs` + `fixedArgs` without needing
    //    caller to pass `--region` or `--tenant` (and without mutating upstream `inputSchema`)!
    let dry_body = serde_json::to_vec(&json!({
        "server": "deployhub",
        "tool": "services",
        "argv": ["--tenant", "ignored"],
        "dryRun": true
    }))
    .unwrap();
    let (st, dry) = control::call(&pool, &dry_body).await;
    assert_eq!(st, 200, "{dry}");
    assert_eq!(
        dry["arguments"],
        json!({"region": "us-east-1", "tenant": "corp-prod"})
    );

    // Excluded tool is blocked even on direct `/mcp` call!
    let blocked_glob = front
        .handle_rpc_pub(
            "s1",
            &json!(7),
            "tools/call",
            Some(json!({"name": "deployhub__debug_dump_memory", "arguments": {}})),
            "2026-07-28",
        )
        .await
        .unwrap();
    assert_eq!(blocked_glob["isError"], true);
    assert!(blocked_glob["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("disabled"));

    // 8. Progressive async task preserves requested ttl and negotiated protocolVersion (legacy
    //    2025-03-26 strips structuredContent while keeping text mirror).
    let prog_task = front
        .handle_rpc_pub(
            "s-prog",
            &json!(21),
            "tools/call",
            Some(json!({
                "name": "deployhub__read_tool",
                "arguments": {
                    "tool": "get_service_health",
                    "arguments": {"service": "api"}
                },
                "task": {"ttl": 12345}
            })),
            "2025-03-26",
        )
        .await
        .unwrap();
    assert_eq!(prog_task["ttl"], 12345, "{prog_task}");
    let prog_tid = prog_task["taskId"].as_str().unwrap().to_string();
    let prog_res = front
        .handle_rpc_pub(
            "s-prog",
            &json!(22),
            "tasks/result",
            Some(json!({"taskId": prog_tid})),
            "2025-03-26",
        )
        .await
        .unwrap();
    assert!(
        prog_res.get("structuredContent").is_none(),
        "legacy 2025-03-26 client must not receive structuredContent: {prog_res}"
    );
    assert!(prog_res["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("api"));

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn merged_provider_uses_target_logical_server_call_secs_timeout() {
    let dir = make_dir("merge-timeout");
    let mcp_script = dir.join("dbhub_mcp.py");
    std::fs::write(&mcp_script, MCP_FAKE).unwrap();
    let mcp_log = dir.join("dbhub.log");

    // Slow CLI provider that sleeps 3s on `slow_op`.
    let slow_cli = dir.join("slow_cli.py");
    std::fs::write(
        &slow_cli,
        r#"#!/usr/bin/env python3
import json, sys, time
if "--loom-manifest" in sys.argv:
    print(json.dumps({
        "protocol": "loom-provider/v1",
        "tools": [{"name": "slow_op", "inputSchema": {"type": "object", "properties": {}}}]
    }))
    sys.exit(0)
_ = sys.stdin.read()
time.sleep(3.0)
print(json.dumps({"ok": True}))
"#,
    )
    .unwrap();

    let mut db = ServerConfig::blank();
    db.name = "dbhub".into();
    db.command = Some("python3".into());
    db.args = vec![
        mcp_script.display().to_string(),
        "dbhub".into(),
        mcp_log.display().to_string(),
    ];

    let mut prov = ServerConfig::blank();
    prov.name = "slowprov".into();
    prov.transport = Transport::Cli;
    prov.command = Some("python3".into());
    prov.args = vec![slow_cli.display().to_string()];
    prov.merge_into = Some("dbhub".into());

    let mut enhancements = BTreeMap::new();
    // Target logical server sets a tight 1s callSecs while provider sets 30s.
    enhancements.insert(
        "dbhub".into(),
        ServerEnhanceConfig {
            call_secs: Some(1),
            ..Default::default()
        },
    );
    enhancements.insert(
        "slowprov".into(),
        ServerEnhanceConfig {
            call_secs: Some(30),
            ..Default::default()
        },
    );

    let cfg = Config {
        call_secs: 30,
        servers: vec![db, prov],
        enhancements,
        ..Config::default()
    };
    let pool = Pool::start(&cfg, &dir).await;
    let _ = pool.list_all().await;

    let started = std::time::Instant::now();
    let err = pool.call("dbhub__slow_op", json!({})).await.unwrap_err();
    let elapsed = started.elapsed();
    assert!(
        err.to_string().contains("did not answer in 1s"),
        "expected target 1s timeout, got: {err}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(3),
        "call took {elapsed:?}, ignoring target 1s callSecs"
    );

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn progressive_read_tool_policy_overlay_and_strict_unannotated_refusal() {
    let dir = make_dir("prog-read-policy");
    let mcp_script = dir.join("mcp.py");
    let log_file = dir.join("deployhub.log");
    std::fs::write(&mcp_script, MCP_FAKE).unwrap();

    let mut deployhub = ServerConfig::blank();
    deployhub.name = "deployhub".into();
    deployhub.command = Some("python3".into());
    deployhub.args = vec![
        mcp_script.display().to_string(),
        "deployhub".into(),
        log_file.display().to_string(),
    ];

    let mut cfg = Config {
        call_secs: 10,
        servers: vec![deployhub],
        ..Config::default()
    };
    cfg.enhancements.insert(
        "deployhub".into(),
        ServerEnhanceConfig {
            catalog_mode: CatalogMode::Progressive,
            normalize_structured_output: true,
            ..Default::default()
        },
    );
    loom::config::save(&dir.join("loom.json"), &cfg).unwrap();

    let pool = Pool::start(&cfg, &dir).await;
    let front = Front::new(pool.clone());

    // 1. `tools/list` exposes all 3 meta-tools with exact `readOnlyHint` annotations.
    let list = front
        .handle_rpc_pub("s1", &json!(1), "tools/list", None, "2026-07-28")
        .await
        .unwrap();
    let tools = list["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 3, "{tools:?}");
    assert_eq!(tools[0]["name"], "deployhub__find_tools");
    assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
    assert_eq!(tools[1]["name"], "deployhub__read_tool");
    assert_eq!(tools[1]["annotations"]["readOnlyHint"], true);
    assert_eq!(tools[2]["name"], "deployhub__run_tool");
    assert_eq!(tools[2]["annotations"]["readOnlyHint"], false);

    // 2. Unannotated tool (`debug_dump_memory`) and mutating tool (`delete_service`) are strictly
    //    refused by `deployhub__read_tool` without invoking the backend.
    for tool_name in ["debug_dump_memory", "delete_service"] {
        let args = if tool_name == "delete_service" {
            json!({"service": "payments"})
        } else {
            json!({})
        };
        let res = front
            .handle_rpc_pub(
                "s1",
                &json!(2),
                "tools/call",
                Some(json!({
                    "name": "deployhub__read_tool",
                    "arguments": {"tool": tool_name, "arguments": args}
                })),
                "2026-07-28",
            )
            .await
            .unwrap();
        assert_eq!(res["isError"], true, "{tool_name}: {res}");
        assert_eq!(
            res["content"][0]["text"],
            format!(
                "{tool_name} is not marked readOnlyHint: true; use deployhub__run_tool instead (or mark it read-only in Loom policy)."
            )
        );
    }
    assert!(
        !log_file.exists(),
        "backend should not have been called for refused tools"
    );

    // 3. Upstream `readOnlyHint: true` tool (`get_service_health`) succeeds via `read_tool`.
    let upstream_ro = front
        .handle_rpc_pub(
            "s1",
            &json!(3),
            "tools/call",
            Some(json!({
                "name": "deployhub__read_tool",
                "arguments": {"tool": "get_service_health", "arguments": {"service": "edge"}}
            })),
            "2026-07-28",
        )
        .await
        .unwrap();
    assert_eq!(upstream_ro["isError"], false, "{upstream_ro}");
    assert_eq!(upstream_ro["structuredContent"]["args"]["service"], "edge");

    // 4. Mark unannotated `debug_dump_memory` as read-only via Loom `ToolPolicy.annotations`
    //    overlay -> `find_tools` now flags `readOnly: true` and `read_tool` succeeds!
    let (st, _) = control::window(
        &pool,
        "POST",
        "/api/servers/deployhub/tools/debug_dump_memory/policy",
        &serde_json::to_vec(&json!({
            "annotations": {"readOnlyHint": true}
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(st, 200);

    let found = front
        .handle_rpc_pub(
            "s1",
            &json!(4),
            "tools/call",
            Some(json!({"name": "deployhub__find_tools", "arguments": {"query": "memory"}})),
            "2026-07-28",
        )
        .await
        .unwrap();
    assert_eq!(found["structuredContent"]["results"][0]["readOnly"], true);

    let policy_ro = front
        .handle_rpc_pub(
            "s1",
            &json!(5),
            "tools/call",
            Some(json!({
                "name": "deployhub__read_tool",
                "arguments": {"tool": "debug_dump_memory", "arguments": {}}
            })),
            "2026-07-28",
        )
        .await
        .unwrap();
    assert_eq!(policy_ro["isError"], false, "{policy_ro}");
    assert_eq!(policy_ro["structuredContent"]["tool"], "debug_dump_memory");

    // 5. Conversely, overriding an upstream `readOnlyHint: true` tool to `false` in Loom policy
    //    causes `read_tool` to refuse it without touching the backend.
    let (st, _) = control::window(
        &pool,
        "POST",
        "/api/servers/deployhub/tools/get_service_health/policy",
        &serde_json::to_vec(&json!({
            "annotations": {"readOnlyHint": false}
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(st, 200);
    let log_before = std::fs::read_to_string(&log_file).unwrap_or_default();
    let overridden = front
        .handle_rpc_pub(
            "s1",
            &json!(6),
            "tools/call",
            Some(json!({
                "name": "deployhub__read_tool",
                "arguments": {"tool": "get_service_health", "arguments": {"service": "edge"}}
            })),
            "2026-07-28",
        )
        .await
        .unwrap();
    assert_eq!(overridden["isError"], true, "{overridden}");
    assert_eq!(
        std::fs::read_to_string(&log_file).unwrap_or_default(),
        log_before,
        "overridden non-read-only tool must not reach backend"
    );

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn centralized_auth_broker_status_login_and_sign_out() {
    let dir = make_dir("auth-broker");
    let mut db = ServerConfig::blank();
    db.name = "dbhub".into();
    db.transport = Transport::Http;
    db.url = Some("https://dbhub.example.test/mcp".into());
    db.headers
        .insert("Authorization".into(), "Bearer live-secret-token".into());

    // Static lowercase `authorization` header with a `"needed"` SQLite row must
    // still report `"signed-in"` (matching offline_auth_status).
    let mut static_hdr = ServerConfig::blank();
    static_hdr.name = "static_api".into();
    static_hdr.transport = Transport::Http;
    static_hdr.url = Some("https://static.example.test/mcp".into());
    static_hdr
        .headers
        .insert("authorization".into(), "Bearer static-lower-token".into());

    let mut local = ServerConfig::blank();
    local.name = "local_cli".into();
    local.transport = Transport::Cli;
    local.command = Some("echo".into());

    let cfg = Config {
        servers: vec![db, static_hdr, local],
        ..Config::default()
    };
    let cfg_path = dir.join("loom.json");
    loom::config::save(&cfg_path, &cfg).unwrap();

    let store = Store::open(&dir.join("loom.db")).unwrap();
    store
        .added("static_api", "https://static.example.test/mcp")
        .unwrap();
    store
        .signed_in(
            &cfg_path,
            "dbhub",
            "https://dbhub.example.test/mcp",
            "live-secret-token",
            Some("refresh-xyz"),
            Some("read"),
            12,
            Some(1_900_000_000),
            "https://dbhub.example.test/oauth/token",
            Some("client-1"),
        )
        .unwrap();

    let pool: Arc<Pool> = Pool::start(&loom::config::load(&cfg_path).unwrap(), &dir).await;

    // 1. GET /api/auth/status lists every server's auth state cleanly (no tokens!).
    let (st, status) = control::window(&pool, "GET", "/api/auth/status", b"").await;
    assert_eq!(st, 200, "{status}");
    let srvs = status["servers"].as_array().unwrap();
    let db_row = srvs.iter().find(|s| s["name"] == "dbhub").unwrap();
    assert_eq!(db_row["state"], "signed-in");
    assert_eq!(db_row["transport"], "http");
    assert_eq!(db_row["expiresAt"], 1_900_000_000);
    let static_row = srvs.iter().find(|s| s["name"] == "static_api").unwrap();
    assert_eq!(
        static_row["state"], "signed-in",
        "lowercase static authorization header must override SQLite needed row: {static_row}"
    );
    assert!(!status.to_string().contains("live-secret-token"));
    assert!(!status.to_string().contains("static-lower-token"));

    // 2. POST /api/servers/dbhub/login returns loginUrl; CLI server returns 400.
    let (st, login) = control::window(&pool, "POST", "/api/servers/dbhub/login", b"").await;
    assert_eq!(st, 200, "{login}");
    assert!(login["loginUrl"].as_str().unwrap().contains("/login/dbhub"));
    let (st, _) = control::window(&pool, "POST", "/api/servers/local_cli/login", b"").await;
    assert_eq!(st, 400);

    // 3. DELETE /api/servers/dbhub/auth clears bearer header & SQLite tokens and resets state to
    //    "needed".
    let (st, cleared) = control::window(&pool, "DELETE", "/api/servers/dbhub/auth", b"").await;
    assert_eq!(st, 200, "{cleared}");
    assert_eq!(cleared["ok"], true);

    let reloaded = loom::config::load(&cfg_path).unwrap();
    assert!(!reloaded
        .server("dbhub")
        .unwrap()
        .headers
        .contains_key("Authorization"));
    let db_status = Store::open(&dir.join("loom.db"))
        .unwrap()
        .status("dbhub")
        .unwrap()
        .unwrap();
    assert_eq!(db_status.auth, "needed");

    let (st, after) = control::window(&pool, "GET", "/api/auth/status", b"").await;
    assert_eq!(st, 200, "{after}");
    let db_after = after["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "dbhub")
        .unwrap();
    assert_eq!(db_after["state"], "needed");

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
