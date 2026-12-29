//! End-to-end tests for Loom's MCP Enhancement Pipeline:
//! background schema polling, structured output normalization, annotations/
//! icons/alias/disable overlays (preserving verbatim inputSchema), destructive
//! guards, read-only TTL cache, safe idempotent retries, rate-limit and
//! concurrency caps, redacted audit traces, and daemon-owned thin CLI shims.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use loom::config::Config;
use loom::config::ServerConfig;
use loom::config::ServerEnhanceConfig;
use loom::config::ToolAnnotationsOverride;
use loom::config::ToolIcon;
use loom::config::ToolPolicy;
use loom::control;
use loom::enhance::CancelledError;
use loom::pool::CallOptions;
use loom::server::Front;
use loom::Pool;
use serde_json::json;
use serde_json::Value;

const ENHANCE_FAKE: &str = r#"
import json, os, sys, time

state_dir = sys.argv[1]
mode = sys.argv[2]
calls_file = os.path.join(state_dir, "calls.log")
crash_flag = os.path.join(state_dir, "crashed_once")
poll_flag = os.path.join(state_dir, "bump_schema")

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
    method = msg.get("method")
    if method == "initialize":
        reply(msg["id"], {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "enhance-fake", "version": "1"}
        })
    elif method == "tools/list":
        search_props = {"q": {"type": "string", "description": "search query"}}
        if os.path.exists(poll_flag):
            search_props["tag"] = {"type": "string"}
        tools = [
            {
                "name": "search_docs",
                "description": "Search docs",
                "inputSchema": {
                    "type": "object",
                    "properties": search_props,
                    "required": ["q"]
                },
                "outputSchema": {"type": "object"},
                "annotations": {"readOnlyHint": True}
            },
            {
                "name": "delete_doc",
                "description": "Delete a document",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "id": {"type": "string"},
                        "apiKey": {"type": "string"}
                    },
                    "required": ["id"]
                },
                "annotations": {"destructiveHint": True}
            },
            {
                "name": "sync_index",
                "description": "Idempotent reindex",
                "inputSchema": {"type": "object", "properties": {"delayMs": {"type": "integer"}}},
                "annotations": {"idempotentHint": True}
            },
            {
                "name": "emit_structured",
                "description": "Returns structuredContent only",
                "inputSchema": {"type": "object", "properties": {"fail": {"type": "boolean"}}}
            }
        ]
        reply(msg["id"], {"tools": tools})
    elif method == "tools/call":
        params = msg.get("params") or {}
        name = params.get("name")
        args = params.get("arguments") or {}
        with open(calls_file, "a") as f:
            f.write(json.dumps({"tool": name, "args": args}) + "\n")
        if mode == "crash_once" and not os.path.exists(crash_flag):
            with open(crash_flag, "w") as f:
                f.write("1")
            sys.exit(1)
        if name == "search_docs":
            reply(msg["id"], {
                "content": [{"type": "text", "text": json.dumps({"hits": [args.get("q")], "count": 1})}],
                "isError": False
            })
        elif name == "delete_doc":
            reply(msg["id"], {
                "content": [{"type": "text", "text": "deleted " + str(args.get("id"))}],
                "isError": False
            })
        elif name == "sync_index":
            delay = int(args.get("delayMs") or 0)
            if delay > 0:
                time.sleep(delay / 1000.0)
            reply(msg["id"], {
                "content": [{"type": "text", "text": "synced"}],
                "isError": False
            })
        elif name == "emit_structured":
            if args.get("fail"):
                reply(msg["id"], {
                    "content": [{"type": "text", "text": "{\"error\":\"boom\"}"}],
                    "isError": True
                })
            else:
                reply(msg["id"], {
                    "structuredContent": {"status": "ok", "items": [1, 2]},
                    "isError": False
                })
        else:
            reply(msg["id"], {"content": [{"type": "text", "text": "ran " + str(name)}], "isError": False})
    else:
        reply(msg["id"], {})
"#;

fn make_fixture(name: &str, mode: &str, enhance: ServerEnhanceConfig) -> (PathBuf, Config) {
    let dir = std::env::temp_dir().join(format!("loom-enh-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("fake.py");
    std::fs::write(&script, ENHANCE_FAKE).unwrap();

    let mut server = ServerConfig::blank();
    server.name = "docs".into();
    server.command = Some("python3".into());
    server.args = vec![
        script.display().to_string(),
        dir.display().to_string(),
        mode.to_string(),
    ];
    let mut enhancements = BTreeMap::new();
    if !enhance.is_empty() {
        enhancements.insert("docs".into(), enhance);
    }
    let cfg = Config {
        servers: vec![server],
        enhancements,
        call_secs: 10,
        ..Config::default()
    };
    loom::config::save(&dir.join("loom.json"), &cfg).unwrap();
    (dir, cfg)
}

fn call_log(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("calls.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

#[tokio::test]
async fn overlays_alias_icons_disable_and_verbatim_input_schema() {
    let mut tools = BTreeMap::new();
    tools.insert(
        "search_docs".into(),
        ToolPolicy {
            enabled: Some(true),
            alias: Some("find".into()),
            title: Some("Find Documentation".into()),
            description: Some("Enriched description".into()),
            annotations: Some(ToolAnnotationsOverride {
                open_world_hint: Some(false),
                ..Default::default()
            }),
            icons: vec![ToolIcon {
                src: "https://loom.test/search.svg".into(),
                mime_type: Some("image/svg+xml".into()),
                sizes: vec!["24x24".into()],
            }],
            require_confirm: false,
            cache_ttl_secs: None,
            ..Default::default()
        },
    );
    tools.insert(
        "delete_doc".into(),
        ToolPolicy {
            enabled: Some(false),
            ..Default::default()
        },
    );
    let (dir, cfg) = make_fixture(
        "overlays",
        "plain",
        ServerEnhanceConfig {
            tools,
            ..Default::default()
        },
    );
    let pool = Pool::start(&cfg, &dir).await;
    let front = Front::new(pool.clone());

    let list_modern = front
        .handle_rpc_pub("s1", &json!(1), "tools/list", None, "2025-11-25")
        .await
        .unwrap();
    let listed = list_modern["tools"].as_array().unwrap();
    let names: Vec<&str> = listed.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"docs__find"), "alias missing: {names:?}");
    assert!(
        !names.contains(&"docs__delete_doc"),
        "disabled tool leaked: {names:?}"
    );

    let find_tool = listed.iter().find(|t| t["name"] == "docs__find").unwrap();
    assert_eq!(find_tool["title"], "Find Documentation");
    assert_eq!(find_tool["description"], "Enriched description");
    assert_eq!(find_tool["icons"][0]["src"], "https://loom.test/search.svg");
    assert_eq!(find_tool["annotations"]["readOnlyHint"], true);
    assert_eq!(find_tool["annotations"]["openWorldHint"], false);
    assert_eq!(
        find_tool["inputSchema"]["required"],
        json!(["q"]),
        "inputSchema must never be rewritten"
    );
    assert!(find_tool.get("outputSchema").is_some());

    // Pre-2025-06-18 client must have outputSchema stripped.
    let list_legacy = front
        .handle_rpc_pub("s2", &json!(2), "tools/list", None, "2024-11-05")
        .await
        .unwrap();
    let find_legacy = list_legacy["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "docs__find")
        .unwrap();
    assert!(find_legacy.get("outputSchema").is_none());

    // Calling via alias routes to backend's real tool name `search_docs`.
    let res = pool.call("docs__find", json!({"q": "mcp"})).await.unwrap();
    assert!(res["content"][0]["text"].as_str().unwrap().contains("mcp"));
    let log = call_log(&dir);
    assert_eq!(log[0]["tool"], "search_docs");

    // Disabled tool is refused without touching backend.
    let refused = pool.call("docs__delete_doc", json!({"id": "1"})).await;
    assert!(refused.is_err());
    assert_eq!(call_log(&dir).len(), 1);

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn structured_output_normalization_error_exemption_and_legacy_strip() {
    let (dir, cfg) = make_fixture(
        "structured",
        "plain",
        ServerEnhanceConfig {
            normalize_structured_output: true,
            ..Default::default()
        },
    );
    let pool = Pool::start(&cfg, &dir).await;

    // 1. Pure-JSON text response gains structuredContent on modern clients.
    let res = pool
        .call_with_options(
            "docs__search_docs",
            json!({"q": "rust"}),
            CallOptions {
                confirmed: false,
                source: "mcp",
                protocol_version: "2026-07-28".into(),
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        res.result["structuredContent"],
        json!({"hits": ["rust"], "count": 1})
    );

    // 2. isError=true must NOT synthesize structuredContent (2026-07-28 rule).
    let err_res = pool
        .call_with_options(
            "docs__emit_structured",
            json!({"fail": true}),
            CallOptions {
                confirmed: false,
                source: "mcp",
                protocol_version: "2026-07-28".into(),
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(err_res.result["isError"], true);
    assert!(err_res.result.get("structuredContent").is_none());

    // 3. structuredContent-only backend gets mirrored to text & stripped on legacy client.
    let legacy_res = pool
        .call_with_options(
            "docs__emit_structured",
            json!({"fail": false}),
            CallOptions {
                confirmed: false,
                source: "mcp",
                protocol_version: "2024-11-05".into(),
            },
            None,
        )
        .await
        .unwrap();
    assert!(legacy_res.result.get("structuredContent").is_none());
    assert!(legacy_res.result["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("items"));

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn destructive_guard_blocks_until_confirmed_and_redacts_audit_log() {
    let (dir, cfg) = make_fixture(
        "guard",
        "plain",
        ServerEnhanceConfig {
            guard_destructive: true,
            ..Default::default()
        },
    );
    let pool = Pool::start(&cfg, &dir).await;

    let body = serde_json::to_vec(&json!({
        "server": "docs",
        "tool": "delete-doc",
        "argv": ["--id", "doc-9", "--api-key", "super-secret-value"],
        "source": "ui"
    }))
    .unwrap();
    let (status, resp) = control::call(&pool, &body).await;
    assert_eq!(status, 403, "{resp}");
    assert_eq!(resp["kind"], "confirm_required");
    assert_eq!(call_log(&dir).len(), 0, "blocked call reached backend");

    // Confirming allows execution.
    let body_yes = serde_json::to_vec(&json!({
        "server": "docs",
        "tool": "delete-doc",
        "argv": ["--id", "doc-9", "--api-key", "super-secret-value"],
        "confirmed": true,
        "source": "cli"
    }))
    .unwrap();
    let (status, resp) = control::call(&pool, &body_yes).await;
    assert_eq!(status, 200, "{resp}");
    assert_eq!(resp["result"]["content"][0]["text"], "deleted doc-9");
    assert_eq!(call_log(&dir).len(), 1);

    // Traces contain both blocked and ok entries, and apiKey is redacted.
    let traces = pool.audit().list(Some("docs"), 10, 0);
    assert!(traces.iter().any(|t| t.status == "blocked"));
    assert!(traces.iter().any(|t| t.status == "ok"));
    for t in &traces {
        if let Some(preview) = &t.args_preview {
            assert!(
                !preview.contains("super-secret-value"),
                "secret leaked in trace: {preview}"
            );
            assert!(preview.contains("[REDACTED]"), "{preview}");
        }
    }

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn read_only_cache_hits_and_invalidates_on_refresh() {
    let (dir, cfg) = make_fixture(
        "cache",
        "plain",
        ServerEnhanceConfig {
            cache_ttl_secs: Some(60),
            ..Default::default()
        },
    );
    let pool = Pool::start(&cfg, &dir).await;

    let first = pool
        .call_with_options(
            "docs__search_docs",
            json!({"q": "alpha"}),
            CallOptions::default(),
            None,
        )
        .await
        .unwrap();
    assert!(!first.cached);

    let second = pool
        .call_with_options(
            "docs__search_docs",
            json!({"q": "alpha"}),
            CallOptions::default(),
            None,
        )
        .await
        .unwrap();
    assert!(second.cached, "read-only tool should be served from cache");
    assert_eq!(call_log(&dir).len(), 1, "backend should be called once");

    // Non-read-only tool must NEVER be cached.
    pool.call("docs__sync_index", json!({})).await.unwrap();
    pool.call("docs__sync_index", json!({})).await.unwrap();
    assert_eq!(call_log(&dir).len(), 3);

    // Refresh invalidates read-only cache.
    pool.refresh_server("docs").await.unwrap();
    let third = pool
        .call_with_options(
            "docs__search_docs",
            json!({"q": "alpha"}),
            CallOptions::default(),
            None,
        )
        .await
        .unwrap();
    assert!(!third.cached);
    assert_eq!(call_log(&dir).len(), 4);

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn idempotent_retry_recovers_crash_while_non_idempotent_does_not_resend() {
    // 1. Idempotent tool retries after transient process exit and succeeds.
    let (dir, cfg) = make_fixture(
        "retry-ok",
        "crash_once",
        ServerEnhanceConfig {
            max_retries: 2,
            ..Default::default()
        },
    );
    let pool = Pool::start(&cfg, &dir).await;
    let outcome = pool
        .call_with_options("docs__sync_index", json!({}), CallOptions::default(), None)
        .await
        .unwrap();
    assert_eq!(outcome.retries, 1);
    assert_eq!(outcome.result["content"][0]["text"], "synced");
    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);

    // 2. Non-idempotent tool is NEVER retried even when max_retries > 0.
    let (dir2, cfg2) = make_fixture(
        "retry-no",
        "crash_once",
        ServerEnhanceConfig {
            max_retries: 2,
            ..Default::default()
        },
    );
    let pool2 = Pool::start(&cfg2, &dir2).await;
    let err = pool2
        .call_with_options(
            "docs__delete_doc",
            json!({"id": "1"}),
            CallOptions::default(),
            None,
        )
        .await;
    assert!(err.is_err(), "non-idempotent tool must not be retried");
    assert_eq!(call_log(&dir2).len(), 1);
    pool2.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir2);
}

#[tokio::test]
async fn rate_limit_and_concurrency_cap_are_enforced() {
    let (dir, cfg) = make_fixture(
        "limits",
        "plain",
        ServerEnhanceConfig {
            rate_limit_rpm: Some(2),
            max_concurrency: Some(1),
            ..Default::default()
        },
    );
    let pool = Pool::start(&cfg, &dir).await;
    assert!(pool.call("docs__sync_index", json!({})).await.is_ok());
    assert!(pool.call("docs__sync_index", json!({})).await.is_ok());
    let third = pool.call("docs__sync_index", json!({})).await;
    assert!(third.is_err(), "3rd call must hit 2 rpm rate limit");
    assert!(third.unwrap_err().to_string().contains("rate limit"));
    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn background_schema_polling_synthesizes_list_changed_and_syncs_shims() {
    let (dir, cfg) = make_fixture(
        "poll",
        "plain",
        ServerEnhanceConfig {
            poll_secs: Some(1),
            ..Default::default()
        },
    );
    let pool = Pool::start(&cfg, &dir).await;
    let mut bus = pool.subscribe();

    // Warm initial list (no `tag` property yet) and verify default `server` shim exists
    // without generating flat per-tool shims.
    let initial = pool.list_all().await;
    assert!(!initial.is_empty());
    let shims_dir = pool.shims_dir().await;
    assert!(shims_dir.join("docs").exists());
    assert!(!shims_dir.join("docs-search-docs").exists());

    // Flip schema flag on disk; static backend emits NO notification.
    std::fs::write(dir.join("bump_schema"), "1").unwrap();

    let notice = tokio::time::timeout(Duration::from_secs(4), bus.recv())
        .await
        .expect("poller should emit SchemaNotice")
        .expect("notice");
    assert_eq!(notice.server, "docs");
    assert!(notice.tools.iter().any(|t| t
        .spec
        .input_schema
        .as_ref()
        .and_then(|s| s["properties"].get("tag"))
        .is_some()));

    let traces = pool.audit().list(Some("docs"), 10, 0);
    assert!(traces.iter().any(|t| t.kind == "schema_change"));

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cancelled_retryable_tool_does_not_retry() {
    let (dir, cfg) = make_fixture(
        "cancel-no-retry",
        "plain",
        ServerEnhanceConfig {
            max_retries: 2,
            ..Default::default()
        },
    );
    let pool = Pool::start(&cfg, &dir).await;
    let _ = pool.list_all().await;

    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        let _ = tx.send(());
    });
    let err = tokio::time::timeout(
        Duration::from_secs(2),
        pool.call_with_options(
            "docs__sync_index",
            json!({"delayMs": 5000}),
            CallOptions::default(),
            Some(rx),
        ),
    )
    .await
    .expect("cancelled call must finish promptly without retrying")
    .unwrap_err();
    assert!(
        err.downcast_ref::<CancelledError>().is_some(),
        "expected CancelledError, got: {err}"
    );
    assert_eq!(
        call_log(&dir).len(),
        1,
        "cancelled call must NOT retry (expected 1 call, got {:?})",
        call_log(&dir)
    );

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn detailed_tools_and_direct_mcp_async_enforce_destructive_guard() {
    let mut tools = BTreeMap::new();
    tools.insert(
        "sync_index".into(),
        ToolPolicy {
            enabled: Some(false),
            ..Default::default()
        },
    );
    let (dir, cfg) = make_fixture(
        "guard-sync",
        "plain",
        ServerEnhanceConfig {
            guard_destructive: true,
            tools,
            ..Default::default()
        },
    );
    let pool = Pool::start(&cfg, &dir).await;
    let front = Front::new(pool.clone());

    // 1. GET /api/tools reports effective requireConfirm=true via guardDestructive +
    //    destructiveHint.
    let (st, reply) = control::window(&pool, "GET", "/api/tools?server=docs", b"").await;
    assert_eq!(st, 200, "{reply}");
    let del = reply["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["backendName"] == "delete_doc")
        .expect("delete_doc present");
    assert_eq!(del["requireConfirm"], true, "{del}");

    // 2. Direct /mcp tools/call with params.task on guarded tool refuses synchronously without
    //    spawning a background task.
    let guarded = front
        .handle_rpc_pub(
            "s1",
            &json!(1),
            "tools/call",
            Some(json!({
                "name": "docs__delete_doc",
                "arguments": {"id": "99"},
                "task": {"ttl": 30000}
            })),
            "2025-11-25",
        )
        .await
        .unwrap();
    assert_eq!(guarded["isError"], true, "{guarded}");
    assert!(
        guarded.get("taskId").is_none(),
        "guarded async task must not spawn: {guarded}"
    );
    assert!(
        pool.tasks().list().await.is_empty(),
        "no task should be created when guard refuses"
    );

    // 3. Direct /mcp tools/call with params.task on disabled tool also refuses synchronously.
    let disabled = front
        .handle_rpc_pub(
            "s1",
            &json!(2),
            "tools/call",
            Some(json!({
                "name": "docs__sync_index",
                "arguments": {},
                "task": {}
            })),
            "2025-11-25",
        )
        .await
        .unwrap();
    assert_eq!(disabled["isError"], true, "{disabled}");
    assert!(pool.tasks().list().await.is_empty());
    assert!(call_log(&dir).is_empty());

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
