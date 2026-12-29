//! Integration tests for the AI-Agent-First Control API surface:
//! - `GET /api/search` multi-token relevance ranking, alias matching, filtering & pagination
//! - `POST /api/call` with `dryRun: true` (validation & guard preview, zero backend execution)
//! - `POST /api/call` with `async: true` + `GET /api/tasks/:id`, `POST /api/tasks/:id/wait`, `POST
//!   /api/tasks/:id/cancel` (and upfront `403 confirm_required` enforcement)
//! - Self-healing structured errors on `422`, `403`, and `404` (`schema`, `suggest`, `removed`,
//!   `missingRequired`, `nextCommand`)
//! - Resources & Prompts Control API (`GET /api/resources`, `GET /api/resource-templates`, `POST
//!   /api/resources/read`, `GET /api/prompts`, `POST /api/prompts/get`)
//! - Compact Agent Skill generator (`GET /api/skill`)
//! - Upgraded `POST /api/complete` for direct `<server> <tool> --flag`, `resource`, `prompt`, and
//!   `task`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use loom::config::Config;
use loom::config::ServerConfig;
use loom::config::ServerEnhanceConfig;
use loom::config::ToolPolicy;
use loom::control;
use loom::Pool;
use serde_json::json;

const AGENT_FAKE: &str = r#"
import json, os, sys, threading, time

name = sys.argv[1]
log_dir = sys.argv[2]
log_file = os.path.join(log_dir, name + ".log")
cancelled_file = os.path.join(log_dir, name + ".cancelled")
swap_file = os.path.join(log_dir, name + ".swap")
lock = threading.Lock()

def log(entry):
    with lock:
        with open(log_file, "a") as f:
            f.write(entry + "\n")

def send(obj):
    with lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

def reply(i, result):
    send({"jsonrpc": "2.0", "id": i, "result": result})

def tools_for_server():
    if name == "github":
        return [
            {
                "name": "issue",
                "title": "Issue Lookup",
                "description": "Fetch a single issue",
                "inputSchema": {
                    "type": "object",
                    "properties": {"id": {"type": "integer", "description": "Issue number"}},
                    "required": ["id"]
                },
                "annotations": {"readOnlyHint": True}
            },
            {
                "name": "create_issue",
                "title": "Create GitHub Issue",
                "description": "Open a new issue in a repository",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "owner": {"type": "string", "description": "Repository owner"},
                        "repoName": {"type": "string", "description": "Repository name"},
                        "title": {"type": "string", "description": "Issue title"},
                        "state": {"type": "string", "enum": ["open", "closed"], "default": "open"},
                        "labels": {"type": "array", "items": {"type": "string"}}
                    },
                    "required": ["owner", "repoName", "title", "state"]
                }
            },
            {
                "name": "issue_list",
                "description": "List repository issues",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "milestone": {"type": "string", "description": "Filter by milestone slug"}
                    }
                },
                "annotations": {"readOnlyHint": True}
            },
            {
                "name": "delete_issue",
                "description": "Permanently remove an issue",
                "inputSchema": {
                    "type": "object",
                    "properties": {"issueId": {"type": "string", "description": "Target issue ID"}},
                    "required": ["issueId"]
                },
                "annotations": {"destructiveHint": True}
            },
            {
                "name": "slow_sync",
                "description": "Background repository synchronization",
                "inputSchema": {
                    "type": "object",
                    "properties": {"delayMs": {"type": "integer", "description": "Sleep duration in ms"}}
                }
            }
        ]
    else:
        props = {
            "q": {"type": "string", "description": "Search query text"},
            "mode": {"type": "string", "enum": ["fast", "deep"], "description": "Search depth"}
        }
        if os.path.exists(swap_file):
            props["cursor"] = {"type": "string", "description": "Pagination cursor"}
        else:
            props["limit"] = {"type": "integer", "description": "Maximum results"}
        return [
            {
                "name": "search_pages",
                "title": "Search Documentation",
                "description": "Find docs matching keywords or issue references",
                "inputSchema": {
                    "type": "object",
                    "properties": props,
                    "required": ["q"]
                },
                "annotations": {"readOnlyHint": True}
            }
        ]

def handle(msg):
    method = msg.get("method")
    if "id" not in msg:
        if method == "notifications/cancelled":
            with lock:
                with open(cancelled_file, "a") as f:
                    f.write(json.dumps(msg.get("params") or {}) + "\n")
        return
    i = msg["id"]
    params = msg.get("params") or {}
    if method == "initialize":
        log("initialize")
        reply(i, {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {"listChanged": True}, "resources": {}, "prompts": {}},
            "serverInfo": {"name": name, "version": "1"}
        })
    elif method == "tools/list":
        log("tools/list")
        reply(i, {"tools": tools_for_server()})
    elif method == "tools/call":
        tname = params.get("name")
        args = params.get("arguments") or {}
        log("tools/call:" + str(tname))
        if tname == "slow_sync":
            delay = int(args.get("delayMs") or 120)
            time.sleep(delay / 1000.0)
            reply(i, {"content": [{"type": "text", "text": json.dumps({"synced": True, "delayMs": delay})}], "isError": False})
        else:
            reply(i, {"content": [{"type": "text", "text": f"{name}:{tname}:{json.dumps(args, sort_keys=True)}"}], "isError": False})
    elif method == "resources/list":
        log("resources/list")
        reply(i, {"resources": [{"uri": f"{name}://guide", "name": f"{name} guide", "mimeType": "text/markdown"}]})
    elif method == "resources/templates/list":
        log("resources/templates/list")
        reply(i, {"resourceTemplates": [{"uriTemplate": f"{name}://doc/{{slug}}", "name": f"{name} doc template"}]})
    elif method == "resources/read":
        uri = params.get("uri")
        log("resources/read:" + str(uri))
        reply(i, {"contents": [{"uri": uri, "mimeType": "text/markdown", "text": f"body from {name} for {uri}"}]})
    elif method == "prompts/list":
        log("prompts/list")
        reply(i, {"prompts": [{
            "name": "summarize",
            "description": f"Summarize items on {name}",
            "arguments": [{"name": "topic", "description": "Subject to summarize", "required": True}]
        }]})
    elif method == "prompts/get":
        pname = params.get("name")
        pargs = params.get("arguments") or {}
        log("prompts/get:" + str(pname))
        reply(i, {
            "description": f"{name} {pname}",
            "messages": [{"role": "user", "content": {"type": "text", "text": f"{name}:{pname}:{json.dumps(pargs, sort_keys=True)}"}}]
        })
    else:
        reply(i, {})

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if msg.get("method") == "tools/call" and (msg.get("params") or {}).get("name") == "slow_sync":
        threading.Thread(target=handle, args=(msg,), daemon=True).start()
    else:
        handle(msg)
"#;

struct Fixture {
    dir: PathBuf,
    pool: Arc<Pool>,
}

impl Fixture {
    async fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("loom-agent-api-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake.py");
        std::fs::write(&script, AGENT_FAKE).unwrap();

        let mut cfg = Config {
            call_secs: 10,
            ..Config::default()
        };
        for (name, about) in [
            ("github", "Issues, PRs, and repository sync"),
            ("docs", "Project documentation search"),
        ] {
            let mut s = ServerConfig::blank();
            s.name = name.into();
            s.command = Some("python3".into());
            s.args = vec![
                script.display().to_string(),
                name.into(),
                dir.display().to_string(),
            ];
            s.about = Some(about.into());
            cfg.servers.push(s);
        }
        let mut gh_enh = ServerEnhanceConfig {
            guard_destructive: true,
            normalize_structured_output: true,
            ..Default::default()
        };
        gh_enh.tools.insert(
            "issue_list".into(),
            ToolPolicy {
                alias: Some("find_issues".into()),
                ..Default::default()
            },
        );
        cfg.enhancements.insert("github".into(), gh_enh);
        loom::config::save(&dir.join("loom.json"), &cfg).unwrap();

        let pool = Pool::start(&cfg, &dir).await;
        Self { dir, pool }
    }

    fn call_count(&self, server: &str, tool: &str) -> usize {
        let text =
            std::fs::read_to_string(self.dir.join(format!("{server}.log"))).unwrap_or_default();
        let needle = format!("tools/call:{tool}");
        text.lines().filter(|l| *l == needle).count()
    }

    fn total_calls(&self, server: &str) -> usize {
        let text =
            std::fs::read_to_string(self.dir.join(format!("{server}.log"))).unwrap_or_default();
        text.lines()
            .filter(|l| l.starts_with("tools/call:"))
            .count()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn search_ranks_exact_prefix_substring_param_and_filters_by_server() {
    let f = Fixture::new("search").await;

    // Empty query returns enabled tools alphabetically with limit enforcement.
    let (st, all) = control::window(&f.pool, "GET", "/api/search?limit=3", b"").await;
    assert_eq!(st, 200, "{all}");
    assert_eq!(all["query"], "");
    assert_eq!(all["totalMatched"], 6);
    assert_eq!(all["results"].as_array().unwrap().len(), 3);
    assert_eq!(all["results"][0]["server"], "docs");

    // Relevance ranking for "issue": exact `issue` > prefix `issue_list` > substring
    // `create_issue`/`delete_issue` > description match `docs/search_pages`.
    let (st, ranked) = control::window(&f.pool, "GET", "/api/search?q=issue", b"").await;
    assert_eq!(st, 200, "{ranked}");
    let results = ranked["results"].as_array().unwrap();
    assert_eq!(results.len(), 5, "{ranked}");
    assert_eq!(results[0]["backendName"], "issue");
    assert_eq!(results[1]["backendName"], "issue_list");
    assert_eq!(results[1]["alias"], "find_issues");
    assert_eq!(results[4]["backendName"], "search_pages");
    assert!(results[0]["score"].as_u64().unwrap() > results[1]["score"].as_u64().unwrap());
    assert!(results[1]["score"].as_u64().unwrap() > results[2]["score"].as_u64().unwrap());
    assert!(results[2]["score"].as_u64().unwrap() > results[4]["score"].as_u64().unwrap());

    // Required flags & guard metadata are attached for immediate agent planning.
    let create = results
        .iter()
        .find(|r| r["backendName"] == "create_issue")
        .unwrap();
    assert_eq!(
        create["requiredFlags"],
        json!(["--owner", "--repo-name", "--title", "--state"])
    );
    assert_eq!(create["cliCommand"], "loom call github create-issue");
    assert_eq!(create["shimCommand"], "github-create-issue");
    let del = results
        .iter()
        .find(|r| r["backendName"] == "delete_issue")
        .unwrap();
    assert_eq!(del["requireConfirm"], true);
    assert_eq!(del["annotations"]["destructiveHint"], true);

    // Alias exact match & multi-token + server filtering.
    let (st, by_alias) = control::window(&f.pool, "GET", "/api/search?q=find-issues", b"").await;
    assert_eq!(st, 200, "{by_alias}");
    assert_eq!(by_alias["results"][0]["backendName"], "issue_list");

    let (st, by_param) = control::window(
        &f.pool,
        "GET",
        "/api/search?q=milestone+slug&server=github",
        b"",
    )
    .await;
    assert_eq!(st, 200, "{by_param}");
    assert_eq!(by_param["totalMatched"], 1);
    assert_eq!(by_param["results"][0]["backendName"], "issue_list");

    f.pool.shutdown().await;
}

#[tokio::test]
async fn call_dry_run_validates_and_evaluates_guard_without_calling_backend() {
    let f = Fixture::new("dryrun").await;

    // Valid dry-run on guarded destructive tool returns normalized args & requiresConfirm=true
    // without executing the backend!
    let body = serde_json::to_vec(&json!({
        "server": "github",
        "tool": "delete-issue",
        "argv": ["--issue-id", "42"],
        "dryRun": true
    }))
    .unwrap();
    let (st, res) = control::call(&f.pool, &body).await;
    assert_eq!(st, 200, "{res}");
    assert_eq!(res["dryRun"], true);
    assert_eq!(res["server"], "github");
    assert_eq!(res["tool"], "delete_issue");
    assert_eq!(res["backendTool"], "delete_issue");
    assert_eq!(res["arguments"], json!({"issueId": "42"}));
    assert_eq!(res["requiresConfirm"], true);
    assert_eq!(res["annotations"]["destructiveHint"], true);
    assert_eq!(res["cliCommand"], "loom call github delete-issue");
    assert_eq!(
        f.total_calls("github"),
        0,
        "dryRun must never invoke upstream tools/call"
    );

    // Dry-run on read-only tool fills defaults and reports requiresConfirm=false.
    let body2 = serde_json::to_vec(&json!({
        "server": "github",
        "tool": "create-issue",
        "argv": ["--owner", "acme", "--repo-name", "loom", "--title", "hi"],
        "dryRun": true
    }))
    .unwrap();
    let (st, res2) = control::call(&f.pool, &body2).await;
    assert_eq!(st, 200, "{res2}");
    assert_eq!(res2["requiresConfirm"], false);
    assert_eq!(res2["arguments"]["state"], "open");
    assert_eq!(f.total_calls("github"), 0);

    // Invalid flags on dry-run still return 422 with compact schema!
    let bad = serde_json::to_vec(&json!({
        "server": "github",
        "tool": "create-issue",
        "argv": ["--owner", "acme"],
        "dryRun": true
    }))
    .unwrap();
    let (st, err) = control::call(&f.pool, &bad).await;
    assert_eq!(st, 422, "{err}");
    assert_eq!(err["kind"], "missing");
    assert_eq!(err["missingRequired"], json!(["--repo-name", "--title"]));
    assert!(err["schema"].as_array().unwrap().len() >= 5);
    assert_eq!(f.total_calls("github"), 0);

    f.pool.shutdown().await;
}

#[tokio::test]
async fn self_healing_errors_on_422_403_and_404_include_schema_and_next_command() {
    let f = Fixture::new("errors").await;

    // 1. 422 unknown_flag with typo suggestion + compact schema + repaired nextCommand.
    let typo = serde_json::to_vec(&json!({
        "server": "docs",
        "tool": "search-pages",
        "argv": ["--q", "rust", "--limt", "5"]
    }))
    .unwrap();
    let (st, res) = control::call(&f.pool, &typo).await;
    assert_eq!(st, 422, "{res}");
    assert_eq!(res["kind"], "unknown_flag");
    assert_eq!(res["server"], "docs");
    assert_eq!(res["tool"], "search_pages");
    assert_eq!(res["flag"], "limt");
    assert_eq!(res["suggest"], "limit");
    assert_eq!(res["removed"], false);
    assert_eq!(
        res["nextCommand"],
        "loom call docs search-pages --q rust --limit 5"
    );
    let schema = res["schema"].as_array().unwrap();
    assert!(schema
        .iter()
        .any(|p| p["flag"] == "--limit" && p["type"] == "integer"));

    // 2. 422 removed flag after live schema mutation + refresh.
    std::fs::write(f.dir.join("docs.swap"), "1").unwrap();
    let (ref_st, refreshed) =
        control::window(&f.pool, "POST", "/api/servers/docs/refresh", b"").await;
    assert_eq!(ref_st, 200, "{refreshed}");
    assert_eq!(refreshed["changed"], true);
    let removed = serde_json::to_vec(&json!({
        "server": "docs",
        "tool": "search-pages",
        "argv": ["--q", "rust", "--limit", "5"]
    }))
    .unwrap();
    let (st, res) = control::call(&f.pool, &removed).await;
    assert_eq!(st, 422, "{res}");
    assert_eq!(res["kind"], "unknown_flag");
    assert_eq!(res["flag"], "limit");
    assert_eq!(res["removed"], true);
    assert!(res["schema"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["flag"] == "--cursor"));
    assert_eq!(res["nextCommand"], "loom describe docs search-pages");

    // 3. 422 missing multiple required flags lists all of them + copyable nextCommand.
    let missing = serde_json::to_vec(&json!({
        "server": "github",
        "tool": "create-issue",
        "argv": ["--owner", "acme"]
    }))
    .unwrap();
    let (st, res) = control::call(&f.pool, &missing).await;
    assert_eq!(st, 422, "{res}");
    assert_eq!(res["kind"], "missing");
    assert_eq!(res["missingRequired"], json!(["--repo-name", "--title"]));
    let next = res["nextCommand"].as_str().unwrap();
    assert!(
        next.contains("--repo-name <repo-name>") && next.contains("--title <title>"),
        "{next}"
    );

    // 4. 403 confirm_required carries actionable `--yes` nextCommand.
    let unconfirmed = serde_json::to_vec(&json!({
        "server": "github",
        "tool": "delete-issue",
        "argv": ["--issue-id", "99"]
    }))
    .unwrap();
    let (st, res) = control::call(&f.pool, &unconfirmed).await;
    assert_eq!(st, 403, "{res}");
    assert_eq!(res["kind"], "confirm_required");
    assert_eq!(res["server"], "github");
    assert_eq!(res["tool"], "delete_issue");
    assert_eq!(
        res["nextCommand"],
        "loom call --yes github delete-issue --issue-id 99"
    );
    assert_eq!(f.call_count("github", "delete_issue"), 0);

    // 5. 404 unknown server & unknown tool include `kind`, `suggest`, `nextCommand`.
    let bad_srv = serde_json::to_vec(&json!({"server": "githb", "tool": "issue"})).unwrap();
    let (st, res) = control::call(&f.pool, &bad_srv).await;
    assert_eq!(st, 404, "{res}");
    assert_eq!(res["kind"], "unknown_server");
    assert_eq!(res["suggest"], "github");
    assert_eq!(res["nextCommand"], "loom call github");

    let bad_tool = serde_json::to_vec(&json!({"server": "github", "tool": "issu"})).unwrap();
    let (st, res) = control::call(&f.pool, &bad_tool).await;
    assert_eq!(st, 404, "{res}");
    assert_eq!(res["kind"], "unknown_tool");
    assert_eq!(res["suggest"], "issue");
    assert_eq!(res["nextCommand"], "loom describe github issue");

    f.pool.shutdown().await;
}

#[tokio::test]
async fn async_call_wait_timeout_completion_cancel_and_guard_enforcement() {
    let f = Fixture::new("async").await;

    // 1. Guarded tool with `async: true` and `confirmed: false` returns 403 BEFORE spawning!
    let blocked = serde_json::to_vec(&json!({
        "server": "github",
        "tool": "delete-issue",
        "argv": ["--issue-id", "7"],
        "async": true
    }))
    .unwrap();
    let (st, res) = control::call(&f.pool, &blocked).await;
    assert_eq!(st, 403, "{res}");
    assert_eq!(res["kind"], "confirm_required");
    assert_eq!(
        res["nextCommand"],
        "loom call --yes --async github delete-issue --issue-id 7"
    );
    let (_, tasks_empty) = control::window(&f.pool, "GET", "/api/tasks", b"").await;
    assert!(tasks_empty["tasks"].as_array().unwrap().is_empty());

    // 2. Spawn async task -> wait times out -> wait finishes -> GET /api/tasks/:id has result.
    let spawn = serde_json::to_vec(&json!({
        "server": "github",
        "tool": "slow-sync",
        "argv": ["--delay-ms", "150"],
        "async": true
    }))
    .unwrap();
    let (st, created) = control::call(&f.pool, &spawn).await;
    assert_eq!(st, 200, "{created}");
    assert_eq!(created["async"], true);
    assert_eq!(created["task"]["status"], "working");
    let task_id = created["task"]["taskId"].as_str().unwrap().to_string();

    let (st, timed) = control::window(
        &f.pool,
        "POST",
        &format!("/api/tasks/{task_id}/wait"),
        &serde_json::to_vec(&json!({"timeoutSecs": 0.02})).unwrap(),
    )
    .await;
    assert_eq!(st, 200, "{timed}");
    assert_eq!(timed["timedOut"], true);
    assert_eq!(timed["task"]["status"], "working");

    let (st, waited) = control::window(
        &f.pool,
        "POST",
        &format!("/api/tasks/{task_id}/wait"),
        &serde_json::to_vec(&json!({"timeoutSecs": 5})).unwrap(),
    )
    .await;
    assert_eq!(st, 200, "{waited}");
    assert_eq!(waited["timedOut"], false);
    assert_eq!(waited["task"]["status"], "completed");
    assert_eq!(waited["result"]["structuredContent"]["synced"], true);

    let (st, detail) = control::window(&f.pool, "GET", &format!("/api/tasks/{task_id}"), b"").await;
    assert_eq!(st, 200, "{detail}");
    assert_eq!(detail["task"]["status"], "completed");
    assert_eq!(detail["result"]["structuredContent"]["synced"], true);

    // 3. Cancel a long-running async task via POST /api/tasks/:id/cancel.
    let slow = serde_json::to_vec(&json!({
        "server": "github",
        "tool": "slow-sync",
        "argv": ["--delay-ms", "5000"],
        "async": true
    }))
    .unwrap();
    let (st, created2) = control::call(&f.pool, &slow).await;
    assert_eq!(st, 200, "{created2}");
    let cancel_id = created2["task"]["taskId"].as_str().unwrap().to_string();
    tokio::time::sleep(Duration::from_millis(60)).await;

    let (st, cancelled) = control::window(
        &f.pool,
        "POST",
        &format!("/api/tasks/{cancel_id}/cancel"),
        b"",
    )
    .await;
    assert_eq!(st, 200, "{cancelled}");
    assert_eq!(cancelled["task"]["status"], "cancelled");

    let mut upstream_cancelled = false;
    for _ in 0..20 {
        let text = std::fs::read_to_string(f.dir.join("github.cancelled")).unwrap_or_default();
        if !text.trim().is_empty() {
            upstream_cancelled = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        upstream_cancelled,
        "POST /api/tasks/:id/cancel must forward notifications/cancelled upstream"
    );

    // Unknown task IDs return 404 cleanly.
    let (st, _) = control::window(&f.pool, "GET", "/api/tasks/task-999", b"").await;
    assert_eq!(st, 404);
    let (st, _) = control::window(&f.pool, "POST", "/api/tasks/task-999/wait", b"{}").await;
    assert_eq!(st, 404);
    let (st, _) = control::window(&f.pool, "POST", "/api/tasks/task-999/cancel", b"").await;
    assert_eq!(st, 404);

    f.pool.shutdown().await;
}

#[tokio::test]
async fn resources_prompts_skill_and_completions_control_routes() {
    let f = Fixture::new("primitives").await;

    // 1. Resources list, templates, and read (auto-routed & server-pinned).
    let (st, all_res) = control::window(&f.pool, "GET", "/api/resources", b"").await;
    assert_eq!(st, 200, "{all_res}");
    let resources = all_res["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 2);
    assert!(resources
        .iter()
        .any(|r| r["uri"] == "github://guide" && r["server"] == "github"));

    let (st, docs_res) = control::window(&f.pool, "GET", "/api/resources?server=docs", b"").await;
    assert_eq!(st, 200, "{docs_res}");
    assert_eq!(docs_res["resources"].as_array().unwrap().len(), 1);
    assert_eq!(docs_res["resources"][0]["uri"], "docs://guide");

    let (st, tpls) =
        control::window(&f.pool, "GET", "/api/resource-templates?server=github", b"").await;
    assert_eq!(st, 200, "{tpls}");
    assert_eq!(tpls["resourceTemplates"].as_array().unwrap().len(), 1);
    assert_eq!(
        tpls["resourceTemplates"][0]["uriTemplate"],
        "github://doc/{slug}"
    );

    let (st, read_res) = control::window(
        &f.pool,
        "POST",
        "/api/resources/read",
        &serde_json::to_vec(&json!({
            "uri": "docs://guide",
            "source": "agent"
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(st, 200, "{read_res}");
    assert_eq!(
        read_res["result"]["contents"][0]["text"],
        "body from docs for docs://guide"
    );

    let (st, read_pinned) = control::window(
        &f.pool,
        "POST",
        "/api/resources/read",
        &serde_json::to_vec(&json!({
            "uri": "github://doc/intro",
            "server": "github",
            "source": "cli"
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(st, 200, "{read_pinned}");
    assert_eq!(
        read_pinned["result"]["contents"][0]["text"],
        "body from github for github://doc/intro"
    );

    // 2. Prompts list & get.
    let (st, all_prompts) = control::window(&f.pool, "GET", "/api/prompts", b"").await;
    assert_eq!(st, 200, "{all_prompts}");
    let prompts = all_prompts["prompts"].as_array().unwrap();
    assert_eq!(prompts.len(), 2);
    assert!(prompts.iter().any(|p| {
        p["server"] == "github"
            && p["name"] == "summarize"
            && p["routerName"] == "github__summarize"
    }));

    let (st, got_prompt) = control::window(
        &f.pool,
        "POST",
        "/api/prompts/get",
        &serde_json::to_vec(&json!({
            "server": "github",
            "name": "summarize",
            "arguments": {"topic": "v2 release"},
            "source": "cli"
        }))
        .unwrap(),
    )
    .await;
    assert_eq!(st, 200, "{got_prompt}");
    assert!(got_prompt["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap()
        .contains("v2 release"));

    // Verify traces recorded the resource_read & prompt_get sources.
    let traces = f.pool.audit().list(None, 20, 0);
    assert!(traces
        .iter()
        .any(|t| t.kind == "resource_read" && t.source == "agent"));
    assert!(traces
        .iter()
        .any(|t| t.kind == "prompt_get" && t.source == "cli"));

    // 3. GET /api/skill returns concise ready-to-paste markdown within target token budget.
    let (st, skill_all) = control::window(&f.pool, "GET", "/api/skill", b"").await;
    assert_eq!(st, 200, "{skill_all}");
    assert_eq!(skill_all["servers"], 2);
    assert_eq!(skill_all["tools"], 6);
    let tokens = skill_all["estimatedTokens"].as_u64().unwrap();
    assert!(
        (150..=450).contains(&tokens),
        "skill markdown should stay concise (~200-400 tokens), got {tokens}"
    );
    let md = skill_all["markdown"].as_str().unwrap();
    for needle in [
        "`github` (5 tools)",
        "`docs` (1 tool)",
        "loom search",
        "loom describe",
        "--dry-run",
        "--output json",
        "loom resource",
        "loom prompt",
        "loom task",
    ] {
        assert!(md.contains(needle), "skill missing {needle}:\n{md}");
    }

    let (st, skill_one) = control::window(&f.pool, "GET", "/api/skill?server=docs", b"").await;
    assert_eq!(st, 200, "{skill_one}");
    assert_eq!(skill_one["servers"], 1);
    assert_eq!(skill_one["tools"], 1);
    assert!(!skill_one["markdown"].as_str().unwrap().contains("`github`"));

    // 4. Upgraded POST /api/complete supports direct `<server> <tool> --flag`, `resource`, and
    //    `prompt` subcommands.
    let (st, c_direct) = control::window(
        &f.pool,
        "POST",
        "/api/complete",
        &serde_json::to_vec(&json!({"words": ["docs", "search-pages", "--m"]})).unwrap(),
    )
    .await;
    assert_eq!(st, 200, "{c_direct}");
    assert_eq!(c_direct["candidates"][0]["value"], "--mode");

    let (st, c_res_sub) = control::window(
        &f.pool,
        "POST",
        "/api/complete",
        &serde_json::to_vec(&json!({"words": ["resource", "r"]})).unwrap(),
    )
    .await;
    assert_eq!(st, 200, "{c_res_sub}");
    assert_eq!(c_res_sub["candidates"][0]["value"], "read");

    let (st, c_res_uri) = control::window(
        &f.pool,
        "POST",
        "/api/complete",
        &serde_json::to_vec(&json!({"words": ["resource", "read", "docs://"]})).unwrap(),
    )
    .await;
    assert_eq!(st, 200, "{c_res_uri}");
    assert_eq!(c_res_uri["candidates"][0]["value"], "docs://guide");

    let (st, c_res_flags) = control::window(
        &f.pool,
        "POST",
        "/api/complete",
        &serde_json::to_vec(&json!({"words": ["resource", "read", "docs://guide", "--"]})).unwrap(),
    )
    .await;
    assert_eq!(st, 200, "{c_res_flags}");
    let res_flag_vals: Vec<&str> = c_res_flags["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["value"].as_str())
        .collect();
    assert!(res_flag_vals.contains(&"--output"), "{res_flag_vals:?}");
    assert!(res_flag_vals.contains(&"--max-chars"), "{res_flag_vals:?}");
    assert!(
        res_flag_vals.contains(&"--no-truncate"),
        "{res_flag_vals:?}"
    );
    assert!(
        !res_flag_vals.contains(&"--json"),
        "resource read must not suggest rejected --json flag: {res_flag_vals:?}"
    );

    let (st, c_prompt) = control::window(
        &f.pool,
        "POST",
        "/api/complete",
        &serde_json::to_vec(&json!({"words": ["prompt", "get", "github", "sum"]})).unwrap(),
    )
    .await;
    assert_eq!(st, 200, "{c_prompt}");
    assert_eq!(c_prompt["candidates"][0]["value"], "summarize");

    let (st, c_prompt_arg) = control::window(
        &f.pool,
        "POST",
        "/api/complete",
        &serde_json::to_vec(&json!({"words": ["prompt", "get", "github", "summarize", "--a"]}))
            .unwrap(),
    )
    .await;
    assert_eq!(st, 200, "{c_prompt_arg}");
    assert_eq!(c_prompt_arg["candidates"][0]["value"], "--arg=topic=");

    let (st, c_prompt_arg_val) = control::window(
        &f.pool,
        "POST",
        "/api/complete",
        &serde_json::to_vec(
            &json!({"words": ["prompt", "get", "github", "summarize", "--arg", "t"]}),
        )
        .unwrap(),
    )
    .await;
    assert_eq!(st, 200, "{c_prompt_arg_val}");
    assert_eq!(c_prompt_arg_val["candidates"][0]["value"], "topic=");

    let (st, c_prompt_flags) = control::window(
        &f.pool,
        "POST",
        "/api/complete",
        &serde_json::to_vec(&json!({"words": ["prompt", "get", "github", "summarize", "--"]}))
            .unwrap(),
    )
    .await;
    assert_eq!(st, 200, "{c_prompt_flags}");
    let prompt_flag_vals: Vec<&str> = c_prompt_flags["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["value"].as_str())
        .collect();
    assert!(
        prompt_flag_vals.contains(&"--arg=topic="),
        "{prompt_flag_vals:?}"
    );
    assert!(
        prompt_flag_vals.contains(&"--json-args"),
        "{prompt_flag_vals:?}"
    );
    assert!(
        prompt_flag_vals.contains(&"--output"),
        "{prompt_flag_vals:?}"
    );
    assert!(
        prompt_flag_vals.contains(&"--max-chars"),
        "{prompt_flag_vals:?}"
    );
    assert!(
        prompt_flag_vals.contains(&"--no-truncate"),
        "{prompt_flag_vals:?}"
    );
    assert!(
        !prompt_flag_vals.contains(&"--json") && !prompt_flag_vals.contains(&"--topic"),
        "prompt get must not suggest rejected flags: {prompt_flag_vals:?}"
    );

    f.pool.shutdown().await;
}
