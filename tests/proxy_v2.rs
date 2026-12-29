//! Integration tests for Loom v2 MCP Proxy capabilities and expanded Control API:
//! - Dual-era protocol negotiation (`2026-07-28` `server/discover` + `2025-11-25`)
//! - Cursor pagination & `ttlMs` catalog metadata on `tools/list`
//! - Resources, resource templates, prompts, and completions aggregation
//! - Proxy-synthesized async tasks (`tasks/get`, `tasks/result`, `tasks/list`, `tasks/cancel`)
//! - Upstream `notifications/cancelled` propagation
//! - Full Control API routes (`status`, `servers`, `PATCH`, `refresh`, `reconnect`, `policy`,
//!   `tools/:s/:t`, `traces`, `tasks`, `shims`, `complete`, `events`, `mcp-config`)
//! - Wire-level HTTP header negotiation, `Connection: close`, and `Last-Event-ID` SSE replay.

use std::path::PathBuf;
use std::time::Duration;

use loom::config::Config;
use loom::config::ServerConfig;
use loom::config::ShimMode;
use loom::control;
use loom::server::Front;
use loom::Pool;
use serde_json::json;
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;

const FULL_FAKE: &str = r#"
import json, os, sys, threading, time

name = sys.argv[1]
log_dir = sys.argv[2]
cancelled_file = os.path.join(log_dir, name + ".cancelled")
schema_flag = os.path.join(log_dir, name + ".bump")
lock = threading.Lock()

def send(obj):
    with lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

def reply(i, result):
    send({"jsonrpc": "2.0", "id": i, "result": result})

def handle(msg):
    method = msg.get("method")
    if "id" not in msg:
        if method == "notifications/cancelled":
            with open(cancelled_file, "a") as f:
                f.write(json.dumps(msg.get("params") or {}) + "\n")
        return
    i = msg["id"]
    params = msg.get("params") or {}
    if method == "initialize":
        reply(i, {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {"listChanged": True}, "resources": {}, "prompts": {}, "completions": {}},
            "serverInfo": {"name": name, "version": "1"}
        })
    elif method == "tools/list":
        props = {
            "mode": {"type": "string", "enum": ["fast", "deep"], "description": "execution mode"},
            "delayMs": {"type": "integer", "description": "sleep duration"}
        }
        if os.path.exists(schema_flag):
            props["extra"] = {"type": "string"}
        reply(i, {
            "tools": [
                {"name": "echo_one", "description": "First tool", "inputSchema": {"type": "object", "properties": props}},
                {"name": "slow_job", "description": "Sleeps before answering", "inputSchema": {"type": "object", "properties": {"delayMs": {"type": "integer"}}}},
                {"name": "trigger_change", "description": "Emits list_changed", "inputSchema": {"type": "object"}}
            ]
        })
    elif method == "tools/call":
        tname = params.get("name")
        args = params.get("arguments") or {}
        if tname == "slow_job":
            delay = int(args.get("delayMs") or 120)
            time.sleep(delay / 1000.0)
            reply(i, {"content": [{"type": "text", "text": f"{name}:slow-done"}], "isError": False})
        elif tname == "trigger_change":
            with open(schema_flag, "w") as f:
                f.write("1")
            send({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
            reply(i, {"content": [{"type": "text", "text": "changed"}], "isError": False})
        else:
            reply(i, {"content": [{"type": "text", "text": f"{name}:{tname}:{json.dumps(args, sort_keys=True)}"}], "isError": False})
    elif method == "resources/list":
        reply(i, {"resources": [{"uri": f"{name}://readme", "name": f"{name} readme", "mimeType": "text/plain"}]})
    elif method == "resources/templates/list":
        reply(i, {"resourceTemplates": [{"uriTemplate": f"{name}://item/{{id}}", "name": "item"}]})
    elif method == "resources/read":
        uri = params.get("uri")
        reply(i, {"contents": [{"uri": uri, "mimeType": "text/plain", "text": f"content from {name} for {uri}"}]})
    elif method == "prompts/list":
        reply(i, {"prompts": [{"name": "summarize", "description": f"Summarize via {name}"}]})
    elif method == "prompts/get":
        pname = params.get("name")
        reply(i, {"description": pname, "messages": [{"role": "user", "content": {"type": "text", "text": f"{name}:{pname}"}}]})
    elif method == "completion/complete":
        ref = params.get("ref") or {}
        reply(i, {"completion": {"values": [f"{name}:{ref.get('type')}:{ref.get('name') or ref.get('uri')}"], "hasMore": False}})
    else:
        reply(i, {})

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    # Run slow calls on worker threads so notifications/cancelled arrives concurrently.
    if msg.get("method") == "tools/call" and (msg.get("params") or {}).get("name") == "slow_job":
        threading.Thread(target=handle, args=(msg,), daemon=True).start()
    else:
        handle(msg)
"#;

fn setup(tag: &str, names: &[&str]) -> (PathBuf, Config) {
    let dir = std::env::temp_dir().join(format!("loom-v2-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("fake.py");
    std::fs::write(&script, FULL_FAKE).unwrap();

    let mut cfg = Config {
        call_secs: 10,
        ..Config::default()
    };
    for &name in names {
        let mut s = ServerConfig::blank();
        s.name = name.into();
        s.command = Some("python3".into());
        s.args = vec![
            script.display().to_string(),
            name.into(),
            dir.display().to_string(),
        ];
        s.about = Some(format!("{name} backend"));
        cfg.servers.push(s);
    }
    loom::config::save(&dir.join("loom.json"), &cfg).unwrap();
    (dir, cfg)
}

#[tokio::test]
async fn dual_era_discover_pagination_resources_prompts_and_completions() {
    let (dir, cfg) = setup("primitives", &["alpha", "beta"]);
    let pool = Pool::start(&cfg, &dir).await;
    let front = Front::new(pool.clone());

    // 2026-07-28 stateless discovery (explicit and unversioned default).
    let disc = front
        .handle_rpc_pub("s1", &json!(1), "server/discover", None, "2026-07-28")
        .await
        .unwrap();
    assert_eq!(disc["protocolVersion"], "2026-07-28");
    let disc_unver = front
        .handle_rpc_pub("s-unver", &json!(1), "server/discover", None, "")
        .await
        .unwrap();
    assert_eq!(disc_unver["protocolVersion"], "2026-07-28");
    assert_eq!(disc["capabilities"]["tools"]["listChanged"], true);
    assert!(disc["capabilities"].get("tasks").is_some());
    assert!(disc["capabilities"].get("completions").is_some());

    // Cursor-based pagination + 2026-07-28 ttlMs metadata on tools/list.
    let page1 = front
        .handle_rpc_pub(
            "s1",
            &json!(2),
            "tools/list",
            Some(json!({"pageSize": 2})),
            "2026-07-28",
        )
        .await
        .unwrap();
    assert_eq!(page1["tools"].as_array().unwrap().len(), 2);
    assert_eq!(page1["ttlMs"], 30_000);
    assert_eq!(page1["cacheScope"], "session");
    let cursor = page1["nextCursor"]
        .as_str()
        .expect("nextCursor")
        .to_string();

    let page2 = front
        .handle_rpc_pub(
            "s1",
            &json!(3),
            "tools/list",
            Some(json!({"cursor": cursor, "pageSize": 2})),
            "2026-07-28",
        )
        .await
        .unwrap();
    assert_eq!(page2["tools"].as_array().unwrap().len(), 2);

    // Resources list + templates + URI read routing.
    let res_list = front
        .handle_rpc_pub("s1", &json!(4), "resources/list", None, "2025-11-25")
        .await
        .unwrap();
    let uris: Vec<&str> = res_list["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uri"].as_str().unwrap())
        .collect();
    assert!(uris.contains(&"alpha://readme"));
    assert!(uris.contains(&"beta://readme"));

    let tpls = front
        .handle_rpc_pub(
            "s1",
            &json!(5),
            "resources/templates/list",
            None,
            "2025-11-25",
        )
        .await
        .unwrap();
    assert_eq!(tpls["resourceTemplates"].as_array().unwrap().len(), 2);

    let read_beta = front
        .handle_rpc_pub(
            "s1",
            &json!(6),
            "resources/read",
            Some(json!({"uri": "beta://readme"})),
            "2025-11-25",
        )
        .await
        .unwrap();
    assert_eq!(
        read_beta["contents"][0]["text"],
        "content from beta for beta://readme"
    );

    // Prompts list (<server>__<prompt>) + prompts/get routing.
    let prompts = front
        .handle_rpc_pub("s1", &json!(7), "prompts/list", None, "2025-11-25")
        .await
        .unwrap();
    let pnames: Vec<&str> = prompts["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert!(pnames.contains(&"alpha__summarize"));
    assert!(pnames.contains(&"beta__summarize"));

    let got_prompt = front
        .handle_rpc_pub(
            "s1",
            &json!(8),
            "prompts/get",
            Some(json!({"name": "alpha__summarize"})),
            "2025-11-25",
        )
        .await
        .unwrap();
    assert_eq!(
        got_prompt["messages"][0]["content"]["text"],
        "alpha:summarize"
    );

    // Completion routing for both prompt and resource refs.
    let comp_p = front
        .handle_rpc_pub(
            "s1",
            &json!(9),
            "completion/complete",
            Some(json!({"ref": {"type": "ref/prompt", "name": "beta__summarize"}, "argument": {"name": "topic", "value": "r"}})),
            "2025-11-25",
        )
        .await
        .unwrap();
    assert_eq!(
        comp_p["completion"]["values"][0],
        "beta:ref/prompt:summarize"
    );

    let comp_r = front
        .handle_rpc_pub(
            "s1",
            &json!(10),
            "completion/complete",
            Some(json!({"ref": {"type": "ref/resource", "uri": "alpha://readme"}, "argument": {"name": "id", "value": "1"}})),
            "2025-11-25",
        )
        .await
        .unwrap();
    assert_eq!(
        comp_r["completion"]["values"][0],
        "alpha:ref/resource:alpha://readme"
    );

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn proxy_synthesized_async_tasks_lifecycle_and_cancellation() {
    let (dir, cfg) = setup("tasks", &["worker"]);
    let pool = Pool::start(&cfg, &dir).await;
    let front = Front::new(pool.clone());

    // 1. Spawn async task via tools/call + params.task -> returns immediately with status
    //    "working".
    let created = front
        .handle_rpc_pub(
            "s1",
            &json!(1),
            "tools/call",
            Some(json!({
                "name": "worker__slow_job",
                "arguments": {"delayMs": 120},
                "task": {"ttl": 60000}
            })),
            "2026-07-28",
        )
        .await
        .unwrap();
    assert_eq!(created["resultType"], "task");
    assert_eq!(created["status"], "working");
    let task_id = created["taskId"].as_str().unwrap().to_string();

    // GET /api/tasks exposes the task.
    let (st, api_tasks) = control::window(&pool, "GET", "/api/tasks", b"").await;
    assert_eq!(st, 200);
    assert!(api_tasks["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["taskId"] == task_id));

    // Wait for result via tasks/result.
    let result = front
        .handle_rpc_pub(
            "s1",
            &json!(2),
            "tasks/result",
            Some(json!({"taskId": task_id})),
            "2026-07-28",
        )
        .await
        .unwrap();
    assert_eq!(result["content"][0]["text"], "worker:slow-done");

    let status_after = front
        .handle_rpc_pub(
            "s1",
            &json!(3),
            "tasks/get",
            Some(json!({"taskId": task_id})),
            "2026-07-28",
        )
        .await
        .unwrap();
    assert_eq!(status_after["status"], "completed");

    // 2. Spawn a long task and cancel it mid-flight -> upstream gets notifications/cancelled.
    let slow = front
        .handle_rpc_pub(
            "s1",
            &json!(4),
            "tools/call",
            Some(json!({
                "name": "worker__slow_job",
                "arguments": {"delayMs": 5000},
                "task": {}
            })),
            "2025-11-25",
        )
        .await
        .unwrap();
    let cancel_id = slow["taskId"].as_str().unwrap().to_string();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let cancelled = front
        .handle_rpc_pub(
            "s1",
            &json!(5),
            "tasks/cancel",
            Some(json!({"taskId": cancel_id})),
            "2025-11-25",
        )
        .await
        .unwrap();
    assert_eq!(cancelled["status"], "cancelled");

    // Verify `tasks/cancel` itself delivered `notifications/cancelled` upstream
    // before the fallback abort elapsed.
    let mut task_cancel_logged = false;
    for _ in 0..20 {
        let text = std::fs::read_to_string(dir.join("worker.cancelled")).unwrap_or_default();
        if text.lines().count() >= 1 {
            task_cancel_logged = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        task_cancel_logged,
        "tasks/cancel did not deliver notifications/cancelled upstream"
    );

    // 3. Synchronous in-flight call cancelled via notifications/cancelled forwards upstream, and
    //    explicit cross-session cancellations are ignored.
    let front_bg = front.clone();
    let inflight = tokio::spawn(async move {
        front_bg
            .handle_rpc_pub(
                "s1",
                &json!(77),
                "tools/call",
                Some(json!({"name": "worker__slow_job", "arguments": {"delayMs": 5000}})),
                "2025-11-25",
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    // Different explicit session must NOT cancel s1's requestId 77.
    front
        .cancel_in_flight_pub("s2", Some(&json!({"requestId": 77})))
        .await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        !inflight.is_finished(),
        "explicit session s2 must not cancel s1's in-flight request"
    );
    front
        .cancel_in_flight_pub("s1", Some(&json!({"requestId": 77})))
        .await;
    let cancel_res = tokio::time::timeout(Duration::from_secs(2), inflight)
        .await
        .expect("in-flight call should abort promptly")
        .unwrap()
        .unwrap();
    assert_eq!(cancel_res["isError"], true);
    let mut both_logged = false;
    for _ in 0..20 {
        let text = std::fs::read_to_string(dir.join("worker.cancelled")).unwrap_or_default();
        if text.lines().count() >= 2 {
            both_logged = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        both_logged,
        "upstream did not receive both async and sync notifications/cancelled"
    );

    let list = front
        .handle_rpc_pub("s1", &json!(6), "tasks/list", None, "2025-11-25")
        .await
        .unwrap();
    assert!(list["tasks"].as_array().unwrap().len() >= 2);

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn control_api_full_contract_patch_policy_complete_shims_events_and_server_help() {
    let (dir, mut cfg) = setup("control", &["alpha"]);
    cfg.servers[0]
        .headers
        .insert("Authorization".into(), "Bearer secret-keep-me".into());
    loom::config::save(&dir.join("loom.json"), &cfg).unwrap();
    let pool = Pool::start(&cfg, &dir).await;

    // 1. GET /api/status carries protocolVersions, activeTasks, shimsDir, shimMode, eventSeq.
    let (st, status) = control::window(&pool, "GET", "/api/status", b"").await;
    assert_eq!(st, 200, "{status}");
    assert_eq!(status["running"], true);
    assert_eq!(status["shimMode"], "server");
    assert_eq!(status["autoShims"], true);
    assert!(status["protocolVersions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "2026-07-28"));
    assert_eq!(status["activeTasks"], 0);
    let seq0 = status["eventSeq"].as_u64().unwrap();

    // 2. PATCH /api/servers/alpha updates about & enhance while preserving secret header!
    let patch_body = serde_json::to_vec(&json!({
        "about": "updated docs",
        "callSecs": 15,
        "enhance": {
            "normalizeStructuredOutput": true,
            "guardDestructive": true,
            "cacheTtlSecs": 45
        }
    }))
    .unwrap();
    let (st, patched) = control::window(&pool, "PATCH", "/api/servers/alpha", &patch_body).await;
    assert_eq!(st, 200, "{patched}");
    assert_eq!(patched["server"]["about"], "updated docs");
    assert_eq!(patched["server"]["hasHeaders"], true);
    assert!(patched["server"]["activeEnhancements"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "Destructive Guard"));
    let saved_cfg = loom::config::load(&dir.join("loom.json")).unwrap();
    assert_eq!(
        saved_cfg.servers[0]
            .headers
            .get("Authorization")
            .map(String::as_str),
        Some("Bearer secret-keep-me")
    );

    // 2b. Partial PATCH with only one enhance field preserves all omitted enhance fields!
    let partial_patch = serde_json::to_vec(&json!({
        "enhance": {
            "maxRetries": 2
        }
    }))
    .unwrap();
    let (st, partial) = control::window(&pool, "PATCH", "/api/servers/alpha", &partial_patch).await;
    assert_eq!(st, 200, "{partial}");
    assert_eq!(partial["server"]["enhance"]["maxRetries"], 2);
    assert_eq!(
        partial["server"]["enhance"]["normalizeStructuredOutput"],
        true
    );
    assert_eq!(partial["server"]["enhance"]["guardDestructive"], true);
    assert_eq!(partial["server"]["enhance"]["cacheTtlSecs"], 45);
    assert_eq!(partial["server"]["enhance"]["callSecs"], 15);

    // 3. POST /api/servers/alpha/refresh forces list & updates tools.
    let (st, refreshed) = control::window(&pool, "POST", "/api/servers/alpha/refresh", b"").await;
    assert_eq!(st, 200, "{refreshed}");
    assert_eq!(refreshed["tools"].as_array().unwrap().len(), 3);

    // 4. POST /api/servers/alpha/tools/echo_one/policy sets alias & icons.
    let policy_body = serde_json::to_vec(&json!({
        "alias": "ping_one",
        "icons": [{"src": "https://loom.test/ping.svg"}]
    }))
    .unwrap();
    let (st, pol) = control::window(
        &pool,
        "POST",
        "/api/servers/alpha/tools/echo_one/policy",
        &policy_body,
    )
    .await;
    assert_eq!(st, 200, "{pol}");
    assert!(pol["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "alpha__ping_one"));

    // 5. GET /api/tools/alpha/echo_one returns detail + cliHelp.
    let (st, detail) = control::window(&pool, "GET", "/api/tools/alpha/echo_one", b"").await;
    assert_eq!(st, 200, "{detail}");
    assert!(detail["cliHelp"].as_str().unwrap().contains("--mode"));

    // 6. POST /api/call with empty tool prints server-level live tool help.
    let help_req = serde_json::to_vec(&json!({"server": "alpha"})).unwrap();
    let (st, help_res) = control::call(&pool, &help_req).await;
    assert_eq!(st, 200, "{help_res}");
    assert!(help_res["help"].as_str().unwrap().contains("ping-one"));

    // 7. POST /api/complete completes servers, tools, flags, and enum choices.
    let (st, c_srv) = control::window(
        &pool,
        "POST",
        "/api/complete",
        &serde_json::to_vec(&json!({"words": ["al"]})).unwrap(),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(c_srv["candidates"][0]["value"], "alpha");

    let (st, c_enum) = control::window(
        &pool,
        "POST",
        "/api/complete",
        &serde_json::to_vec(&json!({"words": ["alpha", "ping-one", "--mode", "f"]})).unwrap(),
    )
    .await;
    assert_eq!(st, 200, "{c_enum}");
    assert_eq!(c_enum["candidates"][0]["value"], "fast");

    // 8. Shims (`server` default -> `all` -> `server` pruning -> `off` pruning), server detail,
    //    events, mcp-config, reconnect, reload, traces clear.
    let shims_dir = pool.shims_dir().await;
    let (st, shims_srv) = control::window(&pool, "POST", "/api/shims/sync", b"").await;
    assert_eq!(st, 200, "{shims_srv}");
    assert_eq!(shims_srv["shimMode"], "server");
    assert_eq!(shims_srv["autoShims"], true);
    let srv_names: Vec<&str> = shims_srv["shims"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(srv_names, vec!["alpha"]);
    assert!(shims_dir.join("alpha").exists());
    assert!(!shims_dir.join("alpha-ping-one").exists());

    let (st, shims_all) = control::window(
        &pool,
        "POST",
        "/api/shims/sync",
        &serde_json::to_vec(&json!({"mode": "all"})).unwrap(),
    )
    .await;
    assert_eq!(st, 200, "{shims_all}");
    assert_eq!(shims_all["shimMode"], "all");
    assert!(shims_all["shims"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["name"] == "alpha-ping-one"));
    assert!(shims_dir.join("alpha-ping-one").exists());
    assert_eq!(
        loom::config::load(&dir.join("loom.json"))
            .unwrap()
            .shim_mode,
        Some(ShimMode::All)
    );

    // Switching back to `server` prunes stale managed flat tool shims immediately.
    let (st, shims_back) = control::window(
        &pool,
        "POST",
        "/api/shims/sync",
        &serde_json::to_vec(&json!({"mode": "server"})).unwrap(),
    )
    .await;
    assert_eq!(st, 200, "{shims_back}");
    assert_eq!(shims_back["shimMode"], "server");
    assert!(shims_dir.join("alpha").exists());
    assert!(!shims_dir.join("alpha-ping-one").exists());

    // Switching to `off` prunes all managed shims and persists `autoShims: false`.
    let (st, shims_off) = control::window(
        &pool,
        "POST",
        "/api/shims/sync",
        &serde_json::to_vec(&json!({"mode": "off"})).unwrap(),
    )
    .await;
    assert_eq!(st, 200, "{shims_off}");
    assert_eq!(shims_off["shimMode"], "off");
    assert_eq!(shims_off["autoShims"], false);
    assert!(shims_off["shims"].as_array().unwrap().is_empty());
    assert!(!shims_dir.join("alpha").exists());
    let off_cfg = loom::config::load(&dir.join("loom.json")).unwrap();
    assert_eq!(off_cfg.shim_mode, Some(ShimMode::Off));
    assert!(!off_cfg.auto_shims);

    let (st, bad_mode) = control::window(
        &pool,
        "POST",
        "/api/shims/sync",
        &serde_json::to_vec(&json!({"mode": "bogus"})).unwrap(),
    )
    .await;
    assert_eq!(st, 400, "{bad_mode}");

    let (st, ev) = control::window(&pool, "GET", &format!("/api/events?since={seq0}"), b"").await;
    assert_eq!(st, 200);
    assert_eq!(ev["changed"], true);

    let (st, mcp_cfg) = control::window(&pool, "GET", "/api/mcp-config", b"").await;
    assert_eq!(st, 200);
    assert!(mcp_cfg["snippets"]["claude"]
        .as_str()
        .unwrap()
        .contains("/mcp"));

    let (st, det) = control::window(&pool, "GET", "/api/servers/alpha", b"").await;
    assert_eq!(st, 200, "{det}");
    assert_eq!(det["server"]["name"], "alpha");

    let (st, _) = control::window(&pool, "POST", "/api/servers/alpha/reconnect", b"").await;
    assert_eq!(st, 200);

    let (st, _) = control::window(&pool, "POST", "/api/reload", b"").await;
    assert_eq!(st, 200);

    let (st, _) = control::window(&pool, "DELETE", "/api/traces", b"").await;
    assert_eq!(st, 200);
    let (st, empty_traces) = control::window(&pool, "GET", "/api/traces", b"").await;
    assert_eq!(st, 200);
    assert!(empty_traces["traces"].as_array().unwrap().is_empty());

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Wire-level HTTP test: verifies `MCP-Protocol-Version: 2026-07-28`,
/// `Mcp-Method`/`Mcp-Name`, `server/discover`, `Last-Event-ID` SSE replay,
/// and single `connection: close` header on `/api/*`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tcp_dual_era_http_headers_resumable_sse_and_api_connection_close() {
    let (dir, cfg) = setup("tcp", &["alpha"]);
    let token = "1".repeat(64);
    let pool = Pool::start(&cfg, &dir).await;
    let front = Front::local(pool.clone(), token.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let served = front.clone();
    let server_task = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let f = served.clone();
            tokio::spawn(async move {
                let _ = f.handle_conn_pub(socket).await;
            });
        }
    });

    // 1. `/api/status` has exactly one Connection header (`close`), never keep-alive.
    let raw_api = raw_http(
        &addr,
        &format!(
            "GET /api/status HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        ),
        b"",
    )
    .await;
    let head = raw_api
        .split("\r\n\r\n")
        .next()
        .unwrap()
        .to_ascii_lowercase();
    assert_eq!(
        head.lines()
            .filter(|l| l.starts_with("connection:"))
            .count(),
        1,
        "expected single connection header:\n{head}"
    );
    assert!(head.contains("connection: close"), "{head}");

    // 2. `server/discover` over POST /mcp with 2026-07-28 + routing headers echoes
    //    MCP-Protocol-Version.
    let discover_body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "server/discover"
    }))
    .unwrap();
    let raw_disc = raw_http(
        &addr,
        &format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nMCP-Protocol-Version: 2026-07-28\r\nMcp-Method: server/discover\r\nMcp-Name: loom\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            discover_body.len()
        ),
        &discover_body,
    )
    .await;
    let (disc_head, disc_body) = raw_disc.split_once("\r\n\r\n").unwrap();
    assert!(
        disc_head
            .to_ascii_lowercase()
            .contains("mcp-protocol-version: 2026-07-28"),
        "{disc_head}"
    );
    let disc_json: Value = serde_json::from_str(disc_body).unwrap();
    assert_eq!(disc_json["result"]["protocolVersion"], "2026-07-28");

    // 2b. Unversioned `server/discover` (no MCP-Protocol-Version header, no _meta) defaults
    //     to `2026-07-28`.
    let raw_unver = raw_http(
        &addr,
        &format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            discover_body.len()
        ),
        &discover_body,
    )
    .await;
    let (unver_head, unver_body) = raw_unver.split_once("\r\n\r\n").unwrap();
    assert!(
        unver_head
            .to_ascii_lowercase()
            .contains("mcp-protocol-version: 2026-07-28"),
        "{unver_head}"
    );
    let unver_json: Value = serde_json::from_str(unver_body).unwrap();
    assert_eq!(unver_json["result"]["protocolVersion"], "2026-07-28");

    // 3. Trigger a schema change while NO SSE client is connected, then connect with
    //    `Last-Event-ID: 0` and verify the missed notice is replayed with `id: 1`.
    let _ = pool.list_all().await;
    let _ = pool.call("alpha__trigger_change", json!({})).await.unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;

    let mut stream = tokio::net::TcpStream::connect(&addr).await.unwrap();
    let req = format!(
        "GET /mcp HTTP/1.1\r\nHost: {addr}\r\nAccept: text/event-stream\r\nLast-Event-ID: 0\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut sse_buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(rem, stream.read(&mut chunk)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => {
                sse_buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&sse_buf);
                if text.contains("notifications/tools/list_changed") {
                    break;
                }
            }
            Ok(Err(e)) => panic!("sse read: {e}"),
        }
    }
    let sse = String::from_utf8_lossy(&sse_buf);
    assert!(sse.contains("id: 1\n"), "missing event id:\n{sse}");
    assert!(
        sse.contains("notifications/tools/list_changed"),
        "missed event was not replayed:\n{sse}"
    );

    server_task.abort();
    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

async fn raw_http(addr: &str, head: &str, body: &[u8]) -> String {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut buf)).await;
    String::from_utf8_lossy(&buf).into_owned()
}
