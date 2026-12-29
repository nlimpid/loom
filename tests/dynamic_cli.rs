//! Tests for Capability 3 (MCP Proxy -> Dynamic CLI):
//! - `commands::bind` (`--output raw`, live schema validation & diff diagnostics)
//! - `commands::format_call_result` (`text`, `json`, `raw`) & `format_describe`
//! - Dynamic shell completion scripts (`zsh`, `bash`, `fish`) and graceful offline `__complete`
//! - `loom shims path|list|clean` (preserving unmanaged files)
//! - Offline `loom server enhance` & `loom tool enable|disable|policy` persisting `loom.json`
//! - Live daemon + dynamic CLI + thin shim execution (`tcp_*`, run unsandboxed).

use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;

use loom::commands;
use loom::commands::Bound;
use loom::commands::FlagErrorKind;
use loom::commands::OutputMode;
use loom::config;
use loom::protocol::Tool;
use loom::shims;
use loom::ExposedTool;
use serde_json::json;
use serde_json::Value;

fn loom_bin() -> &'static str {
    env!("CARGO_BIN_EXE_loom")
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("loom-dyncli-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn commands_bind_supports_output_raw_and_formats_all_output_modes() {
    let tool = ExposedTool {
        router_name: "docs__search".into(),
        server: "docs".into(),
        tool: "search".into(),
        origin_source: "docs".into(),
        spec: Tool {
            name: "search".into(),
            title: None,
            description: Some("Search docs".into()),
            input_schema: Some(json!({
                "type": "object",
                "properties": {
                    "q": {"type": "string"},
                    "limit": {"type": "integer"}
                },
                "required": ["q"]
            })),
            output_schema: None,
            annotations: None,
            meta: None,
        },
    };

    let bound = commands::bind(
        &tool,
        &["--q".into(), "rust".into(), "--output".into(), "raw".into()],
        None,
        None,
    )
    .unwrap();
    match bound {
        Bound::Call { arguments, output } => {
            assert_eq!(arguments, json!({"q": "rust"}));
            assert_eq!(output.as_deref(), Some("raw"));
        }
        Bound::Help(h) => panic!("unexpected help: {h}"),
    }

    let bad = commands::bind(
        &tool,
        &["--q".into(), "rust".into(), "--output=xml".into()],
        None,
        None,
    )
    .unwrap_err();
    assert_eq!(bad.kind, FlagErrorKind::BadValue);
    assert!(bad.message.contains("text, json, or raw"), "{bad}");

    // Structured output: `raw` unwraps structuredContent directly for piping to jq.
    let structured = json!({
        "content": [{"type": "text", "text": "{\"hits\":[\"rust\"]}"}],
        "structuredContent": {"hits": ["rust"], "count": 1},
        "isError": false
    });
    let raw_out = commands::format_call_result(&structured, OutputMode::Raw);
    let parsed: Value = serde_json::from_str(&raw_out).unwrap();
    assert_eq!(parsed, json!({"hits": ["rust"], "count": 1}));

    // Text-only output: `raw` prints pure text without non-text framing notes.
    let mixed = json!({
        "content": [
            {"type": "text", "text": "line 1"},
            {"type": "image", "mimeType": "image/png", "data": "AAAA"},
            {"type": "text", "text": "line 2"}
        ],
        "isError": false
    });
    assert_eq!(
        commands::format_call_result(&mixed, OutputMode::Raw),
        "line 1\nline 2"
    );
    let text_out = commands::format_call_result(&mixed, OutputMode::Text);
    assert!(text_out.contains("[image image/png; --output json shows it]"));

    let json_out = commands::format_call_result(&structured, OutputMode::Json);
    assert!(json_out.contains("\"structuredContent\""));

    // format_describe renders annotations, diff, cli/shim, and live help.
    let described = commands::format_describe(&json!({
        "tool": {
            "name": "docs__find",
            "title": "Find Docs",
            "description": "Search documentation",
            "backendName": "search",
            "alias": "find",
            "cliCommand": "loom call docs find",
            "shimCommand": "docs-find",
            "enabled": true,
            "requireConfirm": true
        },
        "effectiveAnnotations": {"readOnlyHint": true},
        "previousDiff": {"added": ["limit"], "removed": ["old"]},
        "changedAt": 50_520_000,
        "cliHelp": "loom call docs search\n\n  --q                  string, required"
    }));
    assert!(described.contains("docs__find — Find Docs"), "{described}");
    assert!(described.contains("loom call docs find"), "{described}");
    assert!(described.contains("docs-find"), "{described}");
    assert!(
        described.contains("read-only, confirm-required"),
        "{described}"
    );
    assert!(
        described.contains("added: limit; removed: old"),
        "{described}"
    );
    assert!(described.contains("--q"), "{described}");
}

#[test]
fn cli_completions_generate_dynamic_scripts_for_zsh_bash_fish() {
    for shell in ["zsh", "bash", "fish"] {
        let out = Command::new(loom_bin())
            .args(["completions", shell])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "completions {shell} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("loom __complete"),
            "{shell} script must query live daemon:\n{text}"
        );
    }

    let bad = Command::new(loom_bin())
        .args(["completions", "tcsh"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
}

#[test]
fn cli_shims_path_list_and_clean_preserve_unmanaged_files() {
    let dir = temp_dir("shims");
    let shims_dir = dir.join("shims");
    std::fs::create_dir_all(&shims_dir).unwrap();
    std::fs::write(
        shims_dir.join("docs-search"),
        format!(
            "#!/bin/sh\n{}\nexec loom call docs search \"$@\"\n",
            shims::MANAGED_MARKER
        ),
    )
    .unwrap();
    std::fs::write(shims_dir.join("my-custom"), "#!/bin/sh\necho keep\n").unwrap();

    let path_out = Command::new(loom_bin())
        .args(["--home", &dir.display().to_string(), "shims", "path"])
        .output()
        .unwrap();
    assert!(path_out.status.success());
    let path_str = String::from_utf8_lossy(&path_out.stdout);
    assert!(
        path_str.contains("export PATH=") && path_str.contains(&shims_dir.display().to_string()),
        "{path_str}"
    );

    let list_out = Command::new(loom_bin())
        .args(["--home", &dir.display().to_string(), "shims", "list"])
        .output()
        .unwrap();
    assert!(list_out.status.success());
    let list_str = String::from_utf8_lossy(&list_out.stdout);
    assert!(list_str.contains("mode  server"), "{list_str}");
    assert!(list_str.contains("docs-search"), "{list_str}");
    assert!(!list_str.contains("my-custom"), "{list_str}");

    let list_json_out = Command::new(loom_bin())
        .args([
            "--home",
            &dir.display().to_string(),
            "shims",
            "list",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(list_json_out.status.success());
    let list_json: Value = serde_json::from_slice(&list_json_out.stdout).unwrap();
    assert_eq!(list_json["shimMode"], "server");

    // Offline `loom shims mode <all|server|off>` persists atomically to `loom.json`.
    let mode_all = Command::new(loom_bin())
        .args(["--home", &dir.display().to_string(), "shims", "mode", "all"])
        .output()
        .unwrap();
    assert!(
        mode_all.status.success(),
        "{}",
        String::from_utf8_lossy(&mode_all.stderr)
    );
    let cfg_all = config::load(&dir.join("loom.json")).unwrap();
    assert_eq!(cfg_all.shim_mode, Some(config::ShimMode::All));
    assert!(cfg_all.auto_shims);

    let mode_off = Command::new(loom_bin())
        .args(["--home", &dir.display().to_string(), "shims", "mode", "off"])
        .output()
        .unwrap();
    assert!(
        mode_off.status.success(),
        "{}",
        String::from_utf8_lossy(&mode_off.stderr)
    );
    let cfg_off = config::load(&dir.join("loom.json")).unwrap();
    assert_eq!(cfg_off.shim_mode, Some(config::ShimMode::Off));
    assert!(!cfg_off.auto_shims);
    assert!(!shims_dir.join("docs-search").exists());
    assert!(shims_dir.join("my-custom").exists());

    let mode_bad = Command::new(loom_bin())
        .args([
            "--home",
            &dir.display().to_string(),
            "shims",
            "mode",
            "invalid",
        ])
        .output()
        .unwrap();
    assert!(!mode_bad.status.success());

    // Recreate a managed shim to verify `loom shims clean` independently.
    std::fs::write(
        shims_dir.join("docs-search"),
        format!(
            "#!/bin/sh\n{}\nexec loom call docs search \"$@\"\n",
            shims::MANAGED_MARKER
        ),
    )
    .unwrap();
    let clean_out = Command::new(loom_bin())
        .args(["--home", &dir.display().to_string(), "shims", "clean"])
        .output()
        .unwrap();
    assert!(clean_out.status.success());
    assert!(!shims_dir.join("docs-search").exists());
    assert!(shims_dir.join("my-custom").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_server_enhance_and_tool_policy_offline_persist_to_loom_json() {
    let dir = temp_dir("offline-policy");
    let home = dir.display().to_string();

    let add = Command::new(loom_bin())
        .args([
            "--home", &home, "server", "add", "docs", "--", "python3", "fake.py",
        ])
        .output()
        .unwrap();
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );

    let enh = Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "server",
            "enhance",
            "docs",
            "--normalize-output",
            "true",
            "--guard-destructive",
            "true",
            "--poll-secs",
            "15",
            "--cache-ttl",
            "30",
            "--max-retries",
            "2",
            "--max-concurrency",
            "4",
            "--rate-limit",
            "60",
            "--call-secs",
            "20",
        ])
        .output()
        .unwrap();
    assert!(
        enh.status.success(),
        "{}",
        String::from_utf8_lossy(&enh.stderr)
    );

    let dis = Command::new(loom_bin())
        .args(["--home", &home, "tool", "disable", "docs", "drop_all"])
        .output()
        .unwrap();
    assert!(
        dis.status.success(),
        "{}",
        String::from_utf8_lossy(&dis.stderr)
    );

    let pol = Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "tool",
            "policy",
            "docs",
            "search_docs",
            "--alias",
            "find",
            "--title",
            "Find Docs",
            "--read-only",
            "true",
            "--idempotent",
            "true",
            "--require-confirm",
            "true",
            "--cache-ttl",
            "90",
        ])
        .output()
        .unwrap();
    assert!(
        pol.status.success(),
        "{}",
        String::from_utf8_lossy(&pol.stderr)
    );

    let cfg = config::load(&dir.join("loom.json")).unwrap();
    let e = cfg.enhance_for("docs");
    assert!(e.normalize_structured_output);
    assert!(e.guard_destructive);
    assert_eq!(e.poll_secs, Some(15));
    assert_eq!(e.cache_ttl_secs, Some(30));
    assert_eq!(e.max_retries, 2);
    assert_eq!(e.max_concurrency, Some(4));
    assert_eq!(e.rate_limit_rpm, Some(60));
    assert_eq!(e.call_secs, Some(20));
    assert_eq!(e.tools["drop_all"].enabled, Some(false));
    let sp = &e.tools["search_docs"];
    assert_eq!(sp.alias.as_deref(), Some("find"));
    assert_eq!(sp.title.as_deref(), Some("Find Docs"));
    assert!(sp.require_confirm);
    assert_eq!(sp.cache_ttl_secs, Some(90));
    let ann = sp.annotations.as_ref().unwrap();
    assert_eq!(ann.read_only_hint, Some(true));
    assert_eq!(ann.idempotent_hint, Some(true));

    // Re-enable `drop_all` cleanly.
    let en = Command::new(loom_bin())
        .args(["--home", &home, "tool", "enable", "docs", "drop_all"])
        .output()
        .unwrap();
    assert!(en.status.success());
    let cfg2 = config::load(&dir.join("loom.json")).unwrap();
    assert_eq!(
        cfg2.enhance_for("docs").tools["drop_all"].enabled,
        Some(true)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_call_help_and_complete_offline_exit_gracefully() {
    let dir = temp_dir("offline-help");
    let home = dir.display().to_string();

    let help = Command::new(loom_bin())
        .args(["--home", &home, "call", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("--yes"), "{stdout}");
    assert!(stdout.contains("raw"), "{stdout}");

    // `__complete` must exit 0 silently when no daemon is running so shell Tab never errors.
    let comp = Command::new(loom_bin())
        .args(["--home", &home, "__complete", "docs"])
        .output()
        .unwrap();
    assert!(comp.status.success());
    assert!(comp.stdout.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

const LIVE_BACKEND: &str = r#"
import json, os, sys

flag_file = sys.argv[1]

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if "id" not in msg:
        continue
    i = msg["id"]
    m = msg.get("method")
    if m == "initialize":
        send({"jsonrpc": "2.0", "id": i, "result": {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {"listChanged": True}},
            "serverInfo": {"name": "live-fake", "version": "1"}
        }})
    elif m == "tools/list":
        props = {
            "q": {"type": "string", "description": "query"},
            "mode": {"type": "string", "enum": ["fast", "deep"]}
        }
        if os.path.exists(flag_file):
            props["limit"] = {"type": "integer", "description": "max items"}
        else:
            props["oldFlag"] = {"type": "string"}
        send({"jsonrpc": "2.0", "id": i, "result": {"tools": [
            {
                "name": "search",
                "description": "Search docs",
                "inputSchema": {"type": "object", "properties": props, "required": ["q"]},
                "annotations": {"readOnlyHint": True}
            },
            {
                "name": "delete_item",
                "description": "Remove an item",
                "inputSchema": {"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]},
                "annotations": {"destructiveHint": True}
            },
            {
                "name": "purge_open",
                "description": "Open-schema destructive cleanup",
                "inputSchema": {"type": "object", "additionalProperties": True},
                "annotations": {"destructiveHint": True}
            }
        ]}})
    elif m == "tools/call":
        p = msg.get("params") or {}
        name = p.get("name")
        args = p.get("arguments") or {}
        if name == "search":
            send({"jsonrpc": "2.0", "id": i, "result": {
                "content": [{"type": "text", "text": json.dumps({"query": args.get("q"), "limit": args.get("limit")})}],
                "isError": False
            }})
        elif name == "delete_item":
            send({"jsonrpc": "2.0", "id": i, "result": {
                "content": [{"type": "text", "text": "deleted:" + str(args.get("id"))}],
                "isError": False
            }})
        elif name == "purge_open":
            send({"jsonrpc": "2.0", "id": i, "result": {
                "content": [{"type": "text", "text": "purged:" + json.dumps(args, sort_keys=True)}],
                "isError": False
            }})
    else:
        send({"jsonrpc": "2.0", "id": i, "result": {}})
"#;

/// Full live daemon + dynamic CLI + thin shim test over loopback TCP.
/// Requires loopback sockets (run unsandboxed by verifier).
#[test]
fn tcp_dynamic_cli_end_to_end_live_schema_shims_guard_and_completions() {
    let dir = temp_dir("live-e2e");
    let home = dir.display().to_string();
    let script = dir.join("backend.py");
    let schema_flag = dir.join("grown");
    std::fs::write(&script, LIVE_BACKEND).unwrap();

    // Configure server & enhancements via CLI before starting daemon.
    assert!(Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "server",
            "add",
            "docs",
            "--about",
            "Project documentation",
            "--",
            "python3",
            &script.display().to_string(),
            &schema_flag.display().to_string(),
        ])
        .status()
        .unwrap()
        .success());
    assert!(Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "server",
            "enhance",
            "docs",
            "--normalize-output",
            "true",
            "--guard-destructive",
            "true",
        ])
        .status()
        .unwrap()
        .success());

    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut daemon = Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "serve",
            "--allow-standalone",
            "--addr",
            &format!("127.0.0.1:{port}"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let addr = format!("127.0.0.1:{port}");
    assert!((0..60).any(|_| {
        if std::net::TcpStream::connect(&addr).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
        false
    }));

    // 1. `loom tools`, `loom describe`, `loom inspect`, `loom shims sync`.
    let tools_out = Command::new(loom_bin())
        .args(["--home", &home, "tools"])
        .output()
        .unwrap();
    assert!(
        tools_out.status.success(),
        "{}",
        String::from_utf8_lossy(&tools_out.stderr)
    );
    let tools_txt = String::from_utf8_lossy(&tools_out.stdout);
    assert!(tools_txt.contains("docs-search"), "{tools_txt}");
    assert!(tools_txt.contains("destructive"), "{tools_txt}");

    let desc_out = Command::new(loom_bin())
        .args(["--home", &home, "describe", "docs", "search"])
        .output()
        .unwrap();
    assert!(desc_out.status.success());
    assert!(String::from_utf8_lossy(&desc_out.stdout).contains("--oldFlag"));

    let insp_out = Command::new(loom_bin())
        .args(["--home", &home, "inspect", "docs"])
        .output()
        .unwrap();
    assert!(insp_out.status.success());
    assert!(String::from_utf8_lossy(&insp_out.stdout).contains("Destructive Guard"));

    let sync_out = Command::new(loom_bin())
        .args(["--home", &home, "shims", "sync"])
        .output()
        .unwrap();
    assert!(sync_out.status.success());
    let sync_txt = String::from_utf8_lossy(&sync_out.stdout);
    assert!(sync_txt.contains("mode  server"), "{sync_txt}");
    assert!(dir.join("shims").join("docs").exists());
    assert!(
        !dir.join("shims").join("docs-search").exists(),
        "default server shim mode must not generate flat tool shims"
    );

    // Opt into `all` mode to generate and test flat `<server>-<tool>` shims.
    let mode_all_out = Command::new(loom_bin())
        .args(["--home", &home, "shims", "mode", "all"])
        .output()
        .unwrap();
    assert!(
        mode_all_out.status.success(),
        "{}",
        String::from_utf8_lossy(&mode_all_out.stderr)
    );
    assert!(String::from_utf8_lossy(&mode_all_out.stdout).contains("mode  all"));

    // 2. Server-level help (`loom call docs`) lists live tools.
    let srv_help = Command::new(loom_bin())
        .args(["--home", &home, "call", "docs"])
        .output()
        .unwrap();
    assert!(srv_help.status.success());
    assert!(String::from_utf8_lossy(&srv_help.stdout).contains("delete-item"));

    // 3. `--output raw` unwraps normalized structuredContent cleanly.
    let raw_call = Command::new(loom_bin())
        .args([
            "--home", &home, "call", "--output", "raw", "docs", "search", "--q", "mcp",
        ])
        .output()
        .unwrap();
    assert!(
        raw_call.status.success(),
        "{}",
        String::from_utf8_lossy(&raw_call.stderr)
    );
    let raw_json: Value = serde_json::from_slice(&raw_call.stdout).unwrap();
    assert_eq!(raw_json["query"], "mcp");

    // 4. Destructive guard blocks without --yes and succeeds with --yes.
    let blocked = Command::new(loom_bin())
        .args(["--home", &home, "call", "docs", "delete-item", "--id", "42"])
        .output()
        .unwrap();
    assert_eq!(blocked.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("--yes"));

    let confirmed = Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "call",
            "--yes",
            "docs",
            "delete-item",
            "--id",
            "42",
        ])
        .output()
        .unwrap();
    assert!(confirmed.status.success());
    assert_eq!(
        String::from_utf8_lossy(&confirmed.stdout).trim(),
        "deleted:42"
    );

    // 5. Dynamic `__complete` returns live enum values.
    let comp = Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "__complete",
            "docs",
            "search",
            "--mode",
            "f",
        ])
        .output()
        .unwrap();
    assert!(comp.status.success());
    assert_eq!(String::from_utf8_lossy(&comp.stdout).trim(), "fast");

    // 6. Execute thin shim BEFORE and AFTER live schema mutation without regenerating it!
    let shim = dir.join("shims").join("docs-search");
    assert!(shim.exists(), "shim missing: {}", shim.display());
    // Mutate backend schema: drops --oldFlag, gains --limit.
    std::fs::write(&schema_flag, "1").unwrap();
    let shim_ok = Command::new(&shim)
        .env(config::STATE_DIR_ENV, &home)
        .args(["--q", "live", "--limit", "5", "--output", "raw"])
        .output()
        .unwrap();
    assert!(
        shim_ok.status.success(),
        "unmodified shim failed on newly added flag: {}",
        String::from_utf8_lossy(&shim_ok.stderr)
    );
    let shim_json: Value = serde_json::from_slice(&shim_ok.stdout).unwrap();
    assert_eq!(shim_json, json!({"query": "live", "limit": 5}));

    let shim_refused = Command::new(&shim)
        .env(config::STATE_DIR_ENV, &home)
        .args(["--q", "live", "--old-flag", "x"])
        .output()
        .unwrap();
    assert_eq!(shim_refused.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&shim_refused.stderr).contains("was removed from the schema"));

    // 6b. Server thin shim handles loom options between `<server>` and `<tool>`:
    // `<server> --yes <tool> ...` and `<server> --output raw <tool> ...`.
    let server_shim = dir.join("shims").join("docs");
    assert!(server_shim.exists(), "server shim missing");
    let srv_shim_yes = Command::new(&server_shim)
        .env(config::STATE_DIR_ENV, &home)
        .args(["--yes", "delete-item", "--id", "77"])
        .output()
        .unwrap();
    assert!(
        srv_shim_yes.status.success(),
        "server shim --yes failed: {}",
        String::from_utf8_lossy(&srv_shim_yes.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&srv_shim_yes.stdout).trim(),
        "deleted:77"
    );

    let srv_shim_raw = Command::new(&server_shim)
        .env(config::STATE_DIR_ENV, &home)
        .args(["--output", "raw", "search", "--q", "via-server-shim"])
        .output()
        .unwrap();
    assert!(
        srv_shim_raw.status.success(),
        "server shim --output raw failed: {}",
        String::from_utf8_lossy(&srv_shim_raw.stderr)
    );
    let srv_raw_json: Value = serde_json::from_slice(&srv_shim_raw.stdout).unwrap();
    assert_eq!(srv_raw_json["query"], "via-server-shim");

    // 6c. Tool thin shim trailing `--yes` and `-y` work on BOTH closed-schema
    // and open-schema destructive tools (without passing bogus `yes` arg).
    let delete_shim = dir.join("shims").join("docs-delete-item");
    let del_short = Command::new(&delete_shim)
        .env(config::STATE_DIR_ENV, &home)
        .args(["--id", "88", "-y"])
        .output()
        .unwrap();
    assert!(
        del_short.status.success(),
        "tool shim trailing -y failed: {}",
        String::from_utf8_lossy(&del_short.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&del_short.stdout).trim(),
        "deleted:88"
    );

    let open_shim = dir.join("shims").join("docs-purge-open");
    assert!(open_shim.exists(), "open-schema tool shim missing");
    let open_blocked = Command::new(&open_shim)
        .env(config::STATE_DIR_ENV, &home)
        .args(["--scope", "tmp"])
        .output()
        .unwrap();
    assert_eq!(open_blocked.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&open_blocked.stderr).contains("--yes"));

    let open_yes = Command::new(&open_shim)
        .env(config::STATE_DIR_ENV, &home)
        .args(["--scope", "tmp", "--yes"])
        .output()
        .unwrap();
    assert!(
        open_yes.status.success(),
        "open-schema tool shim trailing --yes failed: {}",
        String::from_utf8_lossy(&open_yes.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&open_yes.stdout).trim(),
        r#"purged:{"scope": "tmp"}"#
    );

    let open_short = Command::new(&open_shim)
        .env(config::STATE_DIR_ENV, &home)
        .args(["--scope", "cache", "-y"])
        .output()
        .unwrap();
    assert!(
        open_short.status.success(),
        "open-schema tool shim trailing -y failed: {}",
        String::from_utf8_lossy(&open_short.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&open_short.stdout).trim(),
        r#"purged:{"scope": "cache"}"#
    );

    // 6d. Switching back to `server` mode prunes stale flat tool shims while keeping `<server>`.
    let back_srv = Command::new(loom_bin())
        .args(["--home", &home, "shims", "mode", "server"])
        .output()
        .unwrap();
    assert!(
        back_srv.status.success(),
        "{}",
        String::from_utf8_lossy(&back_srv.stderr)
    );
    assert!(dir.join("shims").join("docs").exists());
    assert!(!dir.join("shims").join("docs-search").exists());
    assert!(!dir.join("shims").join("docs-delete-item").exists());
    assert!(!dir.join("shims").join("docs-purge-open").exists());

    // 7. `loom logs` shows recent traces.
    let logs = Command::new(loom_bin())
        .args(["--home", &home, "logs", "--server", "docs", "--limit", "10"])
        .output()
        .unwrap();
    assert!(logs.status.success());
    assert!(String::from_utf8_lossy(&logs.stdout).contains("docs/search"));

    let _ = daemon.kill();
    let _ = daemon.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_skill_offline_fallback_and_json_output() {
    let dir = temp_dir("offline-skill");
    let home = dir.display().to_string();

    for (name, about) in [
        ("github", "Issues and pull requests"),
        ("docs", "Project documentation"),
    ] {
        assert!(Command::new(loom_bin())
            .args([
                "--home", &home, "server", "add", name, "--about", about, "--", "python3",
                "fake.py",
            ])
            .status()
            .unwrap()
            .success());
    }

    let md_out = Command::new(loom_bin())
        .args(["--home", &home, "skill"])
        .output()
        .unwrap();
    assert!(
        md_out.status.success(),
        "{}",
        String::from_utf8_lossy(&md_out.stderr)
    );
    let md = String::from_utf8_lossy(&md_out.stdout);
    assert!(md.contains("`github` — Issues and pull requests"), "{md}");
    assert!(md.contains("`docs` — Project documentation"), "{md}");
    assert!(md.contains("loom search"), "{md}");
    assert!(md.contains("--dry-run"), "{md}");
    assert!(md.contains("loom task wait"), "{md}");

    let json_out = Command::new(loom_bin())
        .args(["--home", &home, "skill", "--server", "docs", "--json"])
        .output()
        .unwrap();
    assert!(json_out.status.success());
    let parsed: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(parsed["servers"], 1);
    assert!(parsed["estimatedTokens"].as_u64().unwrap() >= 150);
    assert!(!parsed["markdown"].as_str().unwrap().contains("`github`"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_server_import_claude_filters_prefixes_dedups_and_redacts_secrets() {
    let dir = temp_dir("import-claude");
    let home = dir.display().to_string();
    let claude_path = dir.join("claude.json");
    let header_secret = "SUPER_SECRET_HEADER_998877";
    let env_secret = "SUPER_SECRET_ENV_665544";
    std::fs::write(
        &claude_path,
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "deployhub": {"type": "http", "url": "https://deployhub.example.com/api/v1/openapi/mcp"},
                "dbhub": {"type": "http", "url": "https://dbhub.example.com/mcp"},
                "dbhub-us-staging": {"type": "http", "url": "https://dbhub-staging.example.com/mcp"},
                "dbhub-eu-prod": {"type": "http", "url": "https://dbhub-eu.example.com/mcp"},
                "analytics": {
                    "type": "http",
                    "url": "https://analytics.example.com/mcp?token=QUERY_SECRET_1122",
                    "headers": {"x-authorization": header_secret}
                },
                "local-stdio": {
                    "type": "stdio",
                    "command": "node",
                    "args": ["server.js"],
                    "env": {"API_KEY": env_secret}
                }
            },
            "projects": {
                "/tmp/project": {
                    "mcpServers": {
                        "dbhub_eu_prod": {"type": "http", "url": "https://dbhub-eu.example.com/mcp"},
                        "apidocs": {"type": "http", "url": "https://apidocs.example.com/mcp"}
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // 1. Dry-run with prefix filter `deployhub,dbhub` writes nothing.
    let dry = Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "server",
            "import",
            "claude",
            "--path",
            &claude_path.display().to_string(),
            "--names",
            "deployhub,dbhub",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(dry_out.contains("deployhub"), "{dry_out}");
    assert!(dry_out.contains("dbhub-us-staging"), "{dry_out}");
    assert!(dry_out.contains("dbhub-eu-prod"), "{dry_out}");
    assert!(!dry_out.contains("dbhub_eu_prod"), "{dry_out}");
    assert!(!dir.join("loom.json").exists());

    // 2. Real import of `deployhub,dbhub`.
    let imp = Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "server",
            "import",
            "claude",
            "--path",
            &claude_path.display().to_string(),
            "--names",
            "deployhub,dbhub",
        ])
        .output()
        .unwrap();
    assert!(
        imp.status.success(),
        "{}",
        String::from_utf8_lossy(&imp.stderr)
    );
    let cfg = config::load(&dir.join("loom.json")).unwrap();
    let names: Vec<&str> = cfg.servers.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names.len(), 4, "{names:?}");
    assert!(names.contains(&"deployhub"));
    assert!(names.contains(&"dbhub"));
    assert!(names.contains(&"dbhub-us-staging"));
    assert!(names.contains(&"dbhub-eu-prod"));

    // 3. Import `--all` skips existing, adds `analytics`, `local-stdio`, `apidocs`, and NEVER leaks
    //    raw header/env/query secrets on stdout or stderr!
    let all = Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "server",
            "import",
            "claude",
            "--path",
            &claude_path.display().to_string(),
            "--all",
        ])
        .output()
        .unwrap();
    assert!(
        all.status.success(),
        "{}",
        String::from_utf8_lossy(&all.stderr)
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&all.stdout),
        String::from_utf8_lossy(&all.stderr)
    );
    assert!(
        !combined.contains(header_secret),
        "leaked header secret!\n{combined}"
    );
    assert!(
        !combined.contains(env_secret),
        "leaked env secret!\n{combined}"
    );
    assert!(
        !combined.contains("QUERY_SECRET_1122"),
        "leaked query secret!\n{combined}"
    );
    assert!(
        combined.contains("headers: [x-authorization]"),
        "{combined}"
    );
    assert!(combined.contains("env: [API_KEY]"), "{combined}");

    let cfg2 = config::load(&dir.join("loom.json")).unwrap();
    assert_eq!(
        cfg2.server("analytics")
            .unwrap()
            .headers
            .get("x-authorization")
            .map(String::as_str),
        Some(header_secret)
    );
    assert_eq!(
        cfg2.server("local-stdio")
            .unwrap()
            .env
            .get("API_KEY")
            .map(String::as_str),
        Some(env_secret)
    );
    assert!(cfg2.server("apidocs").is_some());
    assert!(cfg2.server("dbhub_eu_prod").is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_direct_routing_unknown_command_and_disabled_server_and_no_auto_start() {
    let dir = temp_dir("direct-errors");
    let home = dir.display().to_string();

    assert!(Command::new(loom_bin())
        .args(["--home", &home, "server", "add", "docs", "--", "python3", "fake.py",])
        .status()
        .unwrap()
        .success());
    assert!(Command::new(loom_bin())
        .args(["--home", &home, "server", "disable", "docs"])
        .status()
        .unwrap()
        .success());

    // Unknown command exits 2 with `--help` hint.
    let unknown = Command::new(loom_bin())
        .args(["--home", &home, "totally-unknown"])
        .output()
        .unwrap();
    assert_eq!(unknown.status.code(), Some(2));
    let err = String::from_utf8_lossy(&unknown.stderr);
    assert!(
        err.contains("unknown command") && err.contains("loom --help"),
        "{err}"
    );

    // Disabled server exits 2 with `loom server enable` hint.
    let disabled = Command::new(loom_bin())
        .args(["--home", &home, "docs", "search"])
        .output()
        .unwrap();
    assert_eq!(disabled.status.code(), Some(2));
    let err2 = String::from_utf8_lossy(&disabled.stderr);
    assert!(err2.contains("loom server enable docs"), "{err2}");

    // Enabled server with no daemon running NEVER auto-starts, exits 3 cleanly
    // with the Loom.app message (and structured JSON when `--output json` is passed).
    assert!(Command::new(loom_bin())
        .args(["--home", &home, "server", "enable", "docs"])
        .status()
        .unwrap()
        .success());
    let offline_text = Command::new(loom_bin())
        .args(["--home", &home, "docs", "search"])
        .output()
        .unwrap();
    assert_eq!(offline_text.status.code(), Some(3));
    let offline_err = String::from_utf8_lossy(&offline_text.stderr);
    assert_eq!(
        offline_err.trim(),
        "loom: Loom.app is not running. Open /Applications/loom.app to start the daemon."
    );
    assert!(!dir.join("daemon.pid").exists());

    let offline = Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "--no-auto-start",
            "docs",
            "search",
            "--output",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(offline.status.code(), Some(3));
    let err_json: Value = serde_json::from_slice(&offline.stderr).unwrap();
    assert_eq!(err_json["ok"], false);
    assert_eq!(err_json["exitCode"], 3);
    assert_eq!(err_json["kind"], "daemon_unreachable");
    assert_eq!(
        err_json["error"],
        "Loom.app is not running. Open /Applications/loom.app to start the daemon."
    );
    assert!(!dir.join("daemon.pid").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_completions_cover_agent_commands_and_shim_helpers() {
    for shell in ["zsh", "bash", "fish"] {
        let out = Command::new(loom_bin())
            .args(["completions", shell])
            .output()
            .unwrap();
        assert!(out.status.success());
        let text = String::from_utf8_lossy(&out.stdout);
        for needle in [
            "search",
            "skill",
            "resource",
            "prompt",
            "task",
            "auth",
            "add-cli",
            "merge",
            "unmerge",
            "login",
            "logout",
            "loom-managed-shim",
        ] {
            assert!(text.contains(needle), "{shell} missing {needle}:\n{text}");
        }
    }
}

#[test]
fn cli_server_add_cli_merge_unmerge_and_cycle_validation() {
    let dir = temp_dir("add-cli-merge");
    let home = dir.display().to_string();

    assert!(Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "server",
            "add-url",
            "dbhub",
            "https://dbhub.example.com/mcp",
        ])
        .status()
        .unwrap()
        .success());

    let add_cli = Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "server",
            "add-cli",
            "opscli",
            "--manifest-arg",
            "manifest",
            "--call-arg",
            "exec",
            "--merge-into",
            "dbhub",
            "--merge-override",
            "--about",
            "SQL approval workflow provider",
            "--env",
            "REGION=eu",
            "--",
            "opscli",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        add_cli.status.success(),
        "{}",
        String::from_utf8_lossy(&add_cli.stderr)
    );

    let cfg = config::load(&dir.join("loom.json")).unwrap();
    let ops = cfg.server("opscli").unwrap();
    assert_eq!(ops.transport, config::Transport::Cli);
    assert_eq!(ops.command.as_deref(), Some("opscli"));
    assert_eq!(ops.args, vec!["--json"]);
    assert_eq!(ops.manifest_args, vec!["manifest"]);
    assert_eq!(ops.call_args, vec!["exec"]);
    assert_eq!(ops.merge_into.as_deref(), Some("dbhub"));
    assert!(ops.merge_override);
    assert_eq!(ops.env.get("REGION").map(String::as_str), Some("eu"));

    // Unmerge detaches cleanly.
    let unmerge = Command::new(loom_bin())
        .args(["--home", &home, "server", "unmerge", "opscli"])
        .output()
        .unwrap();
    assert!(unmerge.status.success());
    let cfg2 = config::load(&dir.join("loom.json")).unwrap();
    assert!(cfg2.server("opscli").unwrap().merge_into.is_none());
    assert!(!cfg2.server("opscli").unwrap().merge_override);

    // Re-merge without override, then verify self-merge & chained merge fail.
    assert!(Command::new(loom_bin())
        .args(["--home", &home, "server", "merge", "opscli", "dbhub"])
        .status()
        .unwrap()
        .success());
    let cfg3 = config::load(&dir.join("loom.json")).unwrap();
    assert_eq!(
        cfg3.server("opscli").unwrap().merge_into.as_deref(),
        Some("dbhub")
    );
    assert!(!cfg3.server("opscli").unwrap().merge_override);

    let self_merge = Command::new(loom_bin())
        .args(["--home", &home, "server", "merge", "opscli", "opscli"])
        .output()
        .unwrap();
    assert!(!self_merge.status.success());

    let chain = Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "server",
            "add-cli",
            "extra",
            "--merge-into",
            "opscli",
            "--",
            "extra-bin",
        ])
        .output()
        .unwrap();
    assert!(!chain.status.success());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_server_enhance_shaping_and_tool_policy_args_persist_and_clear() {
    let dir = temp_dir("shaping-policy");
    let home = dir.display().to_string();

    assert!(Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "server",
            "add-url",
            "deployhub",
            "https://deployhub.example.com/api/v1/openapi/mcp",
        ])
        .status()
        .unwrap()
        .success());

    let enh = Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "server",
            "enhance",
            "deployhub",
            "--catalog-mode",
            "progressive",
            "--include-tools",
            "list_*, get_*",
            "--exclude-tools",
            "debug_*,*_deprecated",
        ])
        .output()
        .unwrap();
    assert!(
        enh.status.success(),
        "{}",
        String::from_utf8_lossy(&enh.stderr)
    );

    let pol = Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "tool",
            "policy",
            "deployhub",
            "list_apis",
            "--default-args",
            r#"{"limit":20}"#,
            "--fixed-args",
            r#"{"env":"prod"}"#,
        ])
        .output()
        .unwrap();
    assert!(
        pol.status.success(),
        "{}",
        String::from_utf8_lossy(&pol.stderr)
    );

    let cfg = config::load(&dir.join("loom.json")).unwrap();
    let e = cfg.enhance_for("deployhub");
    assert_eq!(e.catalog_mode, config::CatalogMode::Progressive);
    assert_eq!(e.include_tools, vec!["list_*", "get_*"]);
    assert_eq!(e.exclude_tools, vec!["debug_*", "*_deprecated"]);
    let tp = &e.tools["list_apis"];
    assert_eq!(tp.default_args.get("limit"), Some(&json!(20)));
    assert_eq!(tp.fixed_args.get("env"), Some(&json!("prod")));

    // Clearing globs, catalog mode, and arg maps resets cleanly.
    assert!(Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "server",
            "enhance",
            "deployhub",
            "--catalog-mode",
            "full",
            "--include-tools",
            "",
            "--exclude-tools",
            "",
        ])
        .status()
        .unwrap()
        .success());
    assert!(Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "tool",
            "policy",
            "deployhub",
            "list_apis",
            "--default-args",
            "{}",
            "--fixed-args",
            "{}",
        ])
        .status()
        .unwrap()
        .success());

    let cfg2 = config::load(&dir.join("loom.json")).unwrap();
    let e2 = cfg2.enhance_for("deployhub");
    assert_eq!(e2.catalog_mode, config::CatalogMode::Full);
    assert!(e2.include_tools.is_empty());
    assert!(e2.exclude_tools.is_empty());
    assert!(e2.tools.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_auth_status_and_logout_clear_credentials_offline() {
    let dir = temp_dir("auth-cli");
    let home = dir.display().to_string();

    assert!(Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "server",
            "add-url",
            "dbhub",
            "https://dbhub.example.com/mcp",
            "--header",
            "Authorization: Bearer tok-secret",
        ])
        .status()
        .unwrap()
        .success());

    let status_out = Command::new(loom_bin())
        .args(["--home", &home, "auth", "status"])
        .output()
        .unwrap();
    assert!(status_out.status.success());
    let txt = String::from_utf8_lossy(&status_out.stdout);
    assert!(
        txt.contains("SERVER") && txt.contains("dbhub") && txt.contains("signed-in"),
        "{txt}"
    );

    let logout = Command::new(loom_bin())
        .args(["--home", &home, "server", "logout", "dbhub"])
        .output()
        .unwrap();
    assert!(logout.status.success());

    let cfg = config::load(&dir.join("loom.json")).unwrap();
    assert!(cfg.server("dbhub").unwrap().headers.is_empty());

    let after_json = Command::new(loom_bin())
        .args(["--home", &home, "auth", "status", "--json"])
        .output()
        .unwrap();
    assert!(after_json.status.success());
    let parsed: Value = serde_json::from_slice(&after_json.stdout).unwrap();
    assert_eq!(parsed["servers"][0]["name"], "dbhub");
    assert_eq!(parsed["servers"][0]["state"], "needed");

    let _ = std::fs::remove_dir_all(&dir);
}

const AGENT_E2E_BACKEND: &str = r##"
import json, os, sys, threading, time

log_file = sys.argv[1]
lock = threading.Lock()

def log(entry):
    with lock:
        with open(log_file, "a") as f:
            f.write(entry + "\n")

def send(obj):
    with lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

def handle(msg):
    if "id" not in msg:
        return
    i = msg["id"]
    m = msg.get("method")
    p = msg.get("params") or {}
    if m == "initialize":
        send({"jsonrpc": "2.0", "id": i, "result": {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {"listChanged": True}, "resources": {}, "prompts": {}},
            "serverInfo": {"name": "agent-fake", "version": "1"}
        }})
    elif m == "tools/list":
        send({"jsonrpc": "2.0", "id": i, "result": {"tools": [
            {
                "name": "search",
                "description": "Search project docs",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "q": {"type": "string", "description": "Search query"},
                        "limit": {"type": "integer", "description": "Max hits"}
                    },
                    "required": ["q"]
                },
                "annotations": {"readOnlyHint": True}
            },
            {
                "name": "delete_item",
                "description": "Delete a record permanently",
                "inputSchema": {
                    "type": "object",
                    "properties": {"id": {"type": "string"}},
                    "required": ["id"]
                },
                "annotations": {"destructiveHint": True}
            },
            {
                "name": "big_dump",
                "description": "Return a large payload",
                "inputSchema": {"type": "object", "properties": {}}
            },
            {
                "name": "slow_job",
                "description": "Sleep then answer",
                "inputSchema": {"type": "object", "properties": {"delayMs": {"type": "integer"}}}
            }
        ]}})
    elif m == "tools/call":
        name = p.get("name")
        args = p.get("arguments") or {}
        log("call:" + str(name))
        if name == "search":
            send({"jsonrpc": "2.0", "id": i, "result": {
                "content": [{"type": "text", "text": json.dumps({"query": args.get("q"), "limit": args.get("limit")})}],
                "isError": False
            }})
        elif name == "delete_item":
            send({"jsonrpc": "2.0", "id": i, "result": {
                "content": [{"type": "text", "text": "deleted:" + str(args.get("id"))}],
                "isError": False
            }})
        elif name == "big_dump":
            send({"jsonrpc": "2.0", "id": i, "result": {
                "content": [{"type": "text", "text": "A" * 1200}],
                "isError": False
            }})
        elif name == "slow_job":
            delay = int(args.get("delayMs") or 100)
            time.sleep(delay / 1000.0)
            send({"jsonrpc": "2.0", "id": i, "result": {
                "content": [{"type": "text", "text": f"done:{delay}"}],
                "isError": False
            }})
    elif m == "resources/list":
        send({"jsonrpc": "2.0", "id": i, "result": {
            "resources": [{"uri": "docs://guide", "name": "Guide", "mimeType": "text/markdown"}]
        }})
    elif m == "resources/templates/list":
        send({"jsonrpc": "2.0", "id": i, "result": {
            "resourceTemplates": [{"uriTemplate": "docs://page/{slug}", "name": "Page"}]
        }})
    elif m == "resources/read":
        uri = p.get("uri")
        send({"jsonrpc": "2.0", "id": i, "result": {
            "contents": [{"uri": uri, "mimeType": "text/markdown", "text": f"# Guide for {uri}"}]
        }})
    elif m == "prompts/list":
        send({"jsonrpc": "2.0", "id": i, "result": {
            "prompts": [{
                "name": "summarize",
                "description": "Summarize a topic",
                "arguments": [{"name": "topic", "required": True}]
            }]
        }})
    elif m == "prompts/get":
        args = p.get("arguments") or {}
        send({"jsonrpc": "2.0", "id": i, "result": {
            "description": "summarize",
            "messages": [{"role": "user", "content": {"type": "text", "text": "Summary of " + str(args.get("topic"))}}]
        }})
    else:
        send({"jsonrpc": "2.0", "id": i, "result": {}})

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if msg.get("method") == "tools/call" and (msg.get("params") or {}).get("name") == "slow_job":
        threading.Thread(target=handle, args=(msg,), daemon=True).start()
    else:
        handle(msg)
"##;

/// Live E2E test for Agent-First CLI features (search, tools --compact,
/// direct routing, --dry-run, self-healing JSON/text errors, spill-to-file,
/// async tasks, resources, prompts, and skill). Requires loopback TCP.
#[test]
fn tcp_agent_cli_end_to_end_search_dry_run_async_errors_spill_and_primitives() {
    let dir = temp_dir("agent-e2e");
    let home = dir.display().to_string();
    let script = dir.join("backend.py");
    let call_log = dir.join("calls.log");
    std::fs::write(&script, AGENT_E2E_BACKEND).unwrap();

    assert!(Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "server",
            "add",
            "docs",
            "--about",
            "Documentation tools",
            "--",
            "python3",
            &script.display().to_string(),
            &call_log.display().to_string(),
        ])
        .status()
        .unwrap()
        .success());
    assert!(Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "server",
            "enhance",
            "docs",
            "--normalize-output",
            "true",
            "--guard-destructive",
            "true",
        ])
        .status()
        .unwrap()
        .success());

    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut daemon = Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "serve",
            "--allow-standalone",
            "--addr",
            &format!("127.0.0.1:{port}"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let addr = format!("127.0.0.1:{port}");
    assert!((0..60).any(|_| {
        if std::net::TcpStream::connect(&addr).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
        false
    }));

    // 1. `loom search` & `loom tools --compact` & `loom skill`.
    let srch = Command::new(loom_bin())
        .args(["--home", &home, "search", "search"])
        .output()
        .unwrap();
    assert!(srch.status.success());
    let srch_txt = String::from_utf8_lossy(&srch.stdout);
    assert!(srch_txt.contains("docs/search  [ro]"), "{srch_txt}");
    assert!(srch_txt.contains("(req: --q)"), "{srch_txt}");

    let compact = Command::new(loom_bin())
        .args(["--home", &home, "tools", "--compact"])
        .output()
        .unwrap();
    assert!(compact.status.success());
    assert!(String::from_utf8_lossy(&compact.stdout).contains("docs/delete-item"));

    let skill = Command::new(loom_bin())
        .args(["--home", &home, "skill"])
        .output()
        .unwrap();
    assert!(skill.status.success());
    assert!(String::from_utf8_lossy(&skill.stdout).contains("`docs` (4 tools)"));

    // 2. Direct routing + `--dry-run` (must NOT execute backend).
    let dry = Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "docs",
            "delete-item",
            "--id",
            "42",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_txt = String::from_utf8_lossy(&dry.stdout);
    assert!(
        dry_txt.contains("[not executed]") && dry_txt.contains("required"),
        "{dry_txt}"
    );
    assert!(!std::fs::read_to_string(&call_log)
        .unwrap_or_default()
        .contains("call:delete_item"));

    // 3. Self-healing 422 in text mode (inline schema + next) & JSON mode.
    let err_txt = Command::new(loom_bin())
        .args(["--home", &home, "docs", "search", "--q", "a", "--limt", "3"])
        .output()
        .unwrap();
    assert_eq!(err_txt.status.code(), Some(2));
    let stderr_txt = String::from_utf8_lossy(&err_txt.stderr);
    assert!(
        stderr_txt.contains("flags:") && stderr_txt.contains("--limit"),
        "{stderr_txt}"
    );
    assert!(stderr_txt.contains("next:"), "{stderr_txt}");

    let err_json_out = Command::new(loom_bin())
        .args([
            "--home", &home, "docs", "search", "--q", "a", "--limt", "3", "--output", "json",
        ])
        .output()
        .unwrap();
    assert_eq!(err_json_out.status.code(), Some(2));
    let err_json: Value = serde_json::from_slice(&err_json_out.stderr).unwrap();
    assert_eq!(err_json["ok"], false);
    assert_eq!(err_json["suggest"], "limit");
    assert!(err_json["schema"].as_array().unwrap().len() >= 2);

    // 4. Spill-to-file truncation (text + explicit json) & raw unlimited default.
    let spill = Command::new(loom_bin())
        .args(["--home", &home, "docs", "big-dump", "--max-chars", "80"])
        .output()
        .unwrap();
    assert!(spill.status.success());
    let spill_txt = String::from_utf8_lossy(&spill.stdout);
    assert!(
        spill_txt.contains("output truncated (1200 -> 80 chars)"),
        "{spill_txt}"
    );
    assert!(spill_txt.contains("Full output saved to:"), "{spill_txt}");

    let raw_full = Command::new(loom_bin())
        .args(["--home", &home, "docs", "big-dump", "--output", "raw"])
        .output()
        .unwrap();
    assert!(raw_full.status.success());
    assert_eq!(String::from_utf8_lossy(&raw_full.stdout).trim().len(), 1200);

    // 5. Async task spawn -> wait -> cancel.
    let async_spawn = Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "docs",
            "slow-job",
            "--delay-ms",
            "100",
            "--async",
            "--output",
            "raw",
        ])
        .output()
        .unwrap();
    assert!(async_spawn.status.success());
    let task_id = String::from_utf8_lossy(&async_spawn.stdout)
        .trim()
        .to_string();
    assert!(task_id.starts_with("task-"), "{task_id}");

    let waited = Command::new(loom_bin())
        .args(["--home", &home, "task", "wait", &task_id, "--timeout", "5"])
        .output()
        .unwrap();
    assert!(
        waited.status.success(),
        "{}",
        String::from_utf8_lossy(&waited.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&waited.stdout).trim(), "done:100");

    let slow2 = Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "docs",
            "slow-job",
            "--delay-ms",
            "5000",
            "--async",
            "--output",
            "raw",
        ])
        .output()
        .unwrap();
    let cancel_id = String::from_utf8_lossy(&slow2.stdout).trim().to_string();
    let cancelled = Command::new(loom_bin())
        .args(["--home", &home, "task", "cancel", &cancel_id])
        .output()
        .unwrap();
    assert!(cancelled.status.success());
    assert!(String::from_utf8_lossy(&cancelled.stdout).contains("cancelled"));

    // 6. Resources & Prompts CLI.
    let res_list = Command::new(loom_bin())
        .args(["--home", &home, "resource", "list"])
        .output()
        .unwrap();
    assert!(res_list.status.success());
    assert!(String::from_utf8_lossy(&res_list.stdout).contains("docs://guide"));

    let res_read = Command::new(loom_bin())
        .args(["--home", &home, "resource", "read", "docs://guide"])
        .output()
        .unwrap();
    assert!(res_read.status.success());
    assert!(String::from_utf8_lossy(&res_read.stdout).contains("# Guide for docs://guide"));

    let prm_list = Command::new(loom_bin())
        .args(["--home", &home, "prompt", "list"])
        .output()
        .unwrap();
    assert!(prm_list.status.success());
    assert!(String::from_utf8_lossy(&prm_list.stdout).contains("docs/summarize"));

    let prm_get = Command::new(loom_bin())
        .args([
            "--home",
            &home,
            "prompt",
            "get",
            "docs",
            "summarize",
            "--arg",
            "topic=agents",
        ])
        .output()
        .unwrap();
    assert!(prm_get.status.success());
    assert!(String::from_utf8_lossy(&prm_get.stdout).contains("Summary of agents"));

    let _ = daemon.kill();
    let _ = daemon.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

/// Verifies Application-only daemon ownership without binding TCP:
/// (a) direct `loom serve` is refused with exit 2 and the Loom.app message;
/// (b) `loom serve --stdio` stays unaffected;
/// (c) live CLI commands never spawn a daemon when offline and exit 3.
#[test]
fn cli_serve_refused_without_app_env_and_offline_commands_never_auto_start() {
    use std::io::Write;

    let dir = temp_dir("app-ownership");
    let home = dir.display().to_string();

    let mut srv = config::ServerConfig::blank();
    srv.name = "docs".into();
    srv.command = Some("python3".into());
    srv.args = vec!["fake.py".into()];
    let mut http_srv = config::ServerConfig::blank();
    http_srv.name = "remote".into();
    http_srv.transport = config::Transport::Http;
    http_srv.url = Some("https://example.test/mcp".into());
    let cfg = config::Config {
        host: "127.0.0.1".into(),
        port: 1,
        servers: vec![srv, http_srv],
        ..config::Config::default()
    };
    config::save(&dir.join("loom.json"), &cfg).unwrap();

    // (a) Direct `loom serve` without `LOOM_MANAGED_BY_APP=1` or `--allow-standalone` exits 2.
    let expected_managed = "loom: the daemon is managed by Loom.app and cannot be started directly from the terminal. Open /Applications/loom.app instead.";
    for (extra_env, extra_args) in [
        (None, vec!["serve"]),
        (Some(("LOOM_MANAGED_BY_APP", "0")), vec!["serve"]),
        (None, vec!["serve", "--addr", "127.0.0.1:0"]),
    ] {
        let mut cmd = Command::new(loom_bin());
        cmd.args(["--home", &home])
            .args(&extra_args)
            .env_remove("LOOM_MANAGED_BY_APP");
        if let Some((k, v)) = extra_env {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{extra_args:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stderr).trim(),
            expected_managed
        );
        assert!(!dir.join("listen").exists());
    }

    // (b) `loom serve --stdio` works without `LOOM_MANAGED_BY_APP` or `--allow-standalone`.
    let mut stdio_child = Command::new(loom_bin())
        .args(["--home", &home, "serve", "--stdio"])
        .env_remove("LOOM_MANAGED_BY_APP")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    {
        let mut stdin = stdio_child.stdin.take().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-06-18","capabilities":{{}}}}}}"#
        )
        .unwrap();
    }
    let stdio_out = stdio_child.wait_with_output().unwrap();
    assert!(stdio_out.status.success());
    let stdio_reply: Value = serde_json::from_slice(&stdio_out.stdout).unwrap();
    assert_eq!(stdio_reply["result"]["serverInfo"]["name"], "loom");

    // (c) Live CLI commands do NOT spawn a daemon when offline (both with no token
    //     and with a token pointing at an offline port) and exit 3 with the Loom.app message.
    let expected_offline =
        "loom: Loom.app is not running. Open /Applications/loom.app to start the daemon.";
    let offline_cmds: &[&[&str]] = &[
        &["call", "docs", "search"],
        &["docs", "search"],
        &["search", "query"],
        &["tools"],
        &["describe", "docs", "search"],
        &["inspect", "docs"],
        &["server", "login", "remote", "--no-open"],
        &["resource", "list"],
        &["prompt", "list"],
        &["task", "list"],
        &["logs"],
        &["shims", "sync"],
    ];
    for phase in ["no-token", "connection-refused"] {
        if phase == "connection-refused" {
            std::fs::write(dir.join("token"), "0123456789abcdef\n").unwrap();
        }
        for args in offline_cmds {
            let out = Command::new(loom_bin())
                .args(["--home", &home])
                .args(*args)
                .output()
                .unwrap();
            assert_eq!(
                out.status.code(),
                Some(3),
                "{phase} {args:?}: stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stderr).trim(),
                expected_offline,
                "{phase} {args:?}"
            );
            assert!(!dir.join("daemon.pid").exists(), "{phase} {args:?}");
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Verifies `Pool::cached_all_detailed`, `GET /api/tools?cachedOnly=true`, and
/// lazy `Front` construction return cached tools immediately without dialing
/// unreachable remote backends.
#[tokio::test]
async fn cached_all_detailed_and_api_tools_cached_only_never_dial_unreachable_backends() {
    use std::time::Instant;

    use loom::backend::ListedTools;
    use loom::control;
    use loom::saved;
    use loom::server::Front;
    use loom::Pool;

    let dir = temp_dir("cached-only");
    let schemas_dir = dir.join("schemas");

    let mut cached_srv = config::ServerConfig::blank();
    cached_srv.name = "docs".into();
    cached_srv.command = Some("python3".into());
    cached_srv.args = vec!["nonexistent-script.py".into()];

    let mut merged_cli = config::ServerConfig::blank();
    merged_cli.name = "docs-cli".into();
    merged_cli.transport = config::Transport::Cli;
    merged_cli.command = Some("nonexistent-cli".into());
    merged_cli.merge_into = Some("docs".into());

    let mut unreachable = config::ServerConfig::blank();
    unreachable.name = "corp-remote".into();
    unreachable.transport = config::Transport::Http;
    unreachable.url = Some("https://127.0.0.1:1/mcp".into());

    let mut cfg = config::Config {
        servers: vec![cached_srv.clone(), merged_cli.clone(), unreachable],
        ..config::Config::default()
    };
    cfg.enhance_for_mut("docs").tools.insert(
        "secret_admin".into(),
        config::ToolPolicy {
            enabled: Some(false),
            ..Default::default()
        },
    );

    saved::save(
        &schemas_dir,
        &cached_srv,
        &saved::Saved {
            tools: ListedTools::from_tools(vec![
                Tool {
                    name: "search".into(),
                    title: None,
                    description: Some("Search cached docs".into()),
                    input_schema: Some(json!({"type": "object"})),
                    output_schema: None,
                    annotations: None,
                    meta: None,
                },
                Tool {
                    name: "secret_admin".into(),
                    title: None,
                    description: Some("Disabled tool".into()),
                    input_schema: Some(json!({"type": "object"})),
                    output_schema: None,
                    annotations: None,
                    meta: None,
                },
            ]),
            previous: None,
            changed_at: None,
        },
    )
    .unwrap();
    saved::save(
        &schemas_dir,
        &merged_cli,
        &saved::Saved {
            tools: ListedTools::from_tools(vec![Tool {
                name: "extra_helper".into(),
                title: None,
                description: Some("From merged CLI".into()),
                input_schema: Some(json!({"type": "object"})),
                output_schema: None,
                annotations: None,
                meta: None,
            }]),
            previous: None,
            changed_at: None,
        },
    )
    .unwrap();
    config::save(&dir.join("loom.json"), &cfg).unwrap();

    let start_build = Instant::now();
    let pool = Pool::start(&cfg, &dir).await;
    let _front = Front::local(pool.clone(), "t".repeat(64));
    assert!(
        start_build.elapsed() < Duration::from_millis(200),
        "Pool::start + Front::local took {:?}",
        start_build.elapsed()
    );

    // Zero-network cachedOnly list returns enabled cached + merged tools immediately.
    let started = Instant::now();
    let (status, body) = control::window(&pool, "GET", "/api/tools?cachedOnly=true", b"").await;
    assert_eq!(status, 200);
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "cachedOnly took {:?}",
        started.elapsed()
    );
    let enabled_names: Vec<&str> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["backendName"].as_str())
        .collect();
    assert_eq!(enabled_names, vec!["search", "extra_helper"]);
    assert_eq!(body["tools"][1]["originSource"], "docs-cli");

    // `includeDisabled=true&cachedOnly=true` includes disabled cached tools too.
    let (status, body_all) = control::window(
        &pool,
        "GET",
        "/api/tools?includeDisabled=true&cachedOnly=true",
        b"",
    )
    .await;
    assert_eq!(status, 200);
    let all_names: Vec<&str> = body_all["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["backendName"].as_str())
        .collect();
    assert_eq!(all_names, vec!["search", "secret_admin", "extra_helper"]);

    // Filtering explicitly by merged provider returns only that provider's cached tools.
    let provider_only = pool.cached_all_detailed(Some("docs-cli"), true).await;
    assert_eq!(provider_only.len(), 1);
    assert_eq!(provider_only[0].exposed.tool, "extra_helper");
    assert_eq!(provider_only[0].origin_source, "docs-cli");

    // `corp-remote` was never dialed (no error, still idle).
    let snaps = pool.server_snapshots(&cfg).await;
    let remote_snap = snaps.iter().find(|s| s.name == "corp-remote").unwrap();
    assert_eq!(remote_snap.status, "idle");
    assert!(remote_snap.last_error.is_none());

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Verifies `LOOM_MANAGED_BY_APP=1` allows starting `loom serve` without
/// `--allow-standalone`, binds TCP quickly, stays alive while stdin is open,
/// and exits cleanly with code 0 (releasing the port) as soon as the managing
/// app closes its stdin pipe.
#[test]
fn app_managed_serve_binds_and_exits_cleanly_on_stdin_eof() {
    let dir = temp_dir("app-managed");
    let home = dir.display().to_string();
    let listen_file = dir.join("listen");

    let mut child = Command::new(loom_bin())
        .args(["--home", &home, "serve", "--addr", "127.0.0.1:0"])
        .env("LOOM_MANAGED_BY_APP", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let bound_addr = loop {
        if let Ok(text) = std::fs::read_to_string(&listen_file) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                break trimmed.to_string();
            }
        }
        assert!(
            child.try_wait().unwrap().is_none(),
            "app-managed daemon exited prematurely before binding"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "app-managed daemon did not bind and write listen file"
        );
        std::thread::sleep(Duration::from_millis(10));
    };

    // Stays running while the parent holds stdin open.
    std::thread::sleep(Duration::from_millis(40));
    assert!(
        child.try_wait().unwrap().is_none(),
        "app-managed daemon exited while stdin was still open"
    );

    // Closing the stdin pipe simulates Loom.app quitting or crashing.
    drop(child.stdin.take());

    let exit_deadline = std::time::Instant::now() + Duration::from_secs(3);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        assert!(
            std::time::Instant::now() < exit_deadline,
            "app-managed daemon did not exit on stdin EOF"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(0), "expected clean exit 0 on stdin EOF");

    // Bound TCP port is released and immediately bindable again.
    let rebound = std::net::TcpListener::bind(&bound_addr);
    assert!(
        rebound.is_ok(),
        "port {bound_addr} still held after stdin EOF shutdown: {rebound:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn loom_reload_preserves_inline_server_enhancements() {
    let dir = temp_dir("reload-inline");
    let cfg_path = dir.join("loom.json");
    std::fs::write(
        &cfg_path,
        r#"{
  "servers": [
    {
      "name": "docs",
      "command": "echo",
      "callSecs": 12,
      "pollSecs": 7,
      "enhance": {
        "guardDestructive": true,
        "cacheTtlSecs": 60
      }
    }
  ]
}
"#,
    )
    .unwrap();

    let out = Command::new(loom_bin())
        .args(["--home", &dir.display().to_string(), "reload"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "loom reload failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let reloaded = loom::config::load(&cfg_path).unwrap();
    let enh = reloaded.enhance_for("docs");
    assert_eq!(enh.call_secs, Some(12));
    assert_eq!(enh.poll_secs, Some(7));
    assert!(enh.guard_destructive);
    assert_eq!(enh.cache_ttl_secs, Some(60));

    let _ = std::fs::remove_dir_all(&dir);
}
