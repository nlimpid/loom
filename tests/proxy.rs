//! The proxy contract, taken from magpie's hub (`TestHubMCPListsAndRoutes`
//! and `TestHubMCPCallsAToolNoLongerListed` in
//! `internal/gateway/hub_mcp_test.go`).
//!
//! A client sees one server. Each backend tool keeps the schema the backend
//! listed, under a name of at most 64 characters. A call made with a name
//! from before the list changed still reaches the backend that owns it.

use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;

use loom::names;
use loom::test_config;
use loom::Pool;
use serde_json::json;
use serde_json::Value;

/// A backend whose listed schema is the one the proxy must hand on, and
/// whose `tools/call` answers with the name it was asked to run.
fn backend(dir: &std::path::Path, tool: &str, schema: &Value) -> std::path::PathBuf {
    let path = dir.join(format!("{tool}.py"));
    let script = format!(
        r#"
import json, sys
schema = json.loads({schema:?})
tool = {tool:?}
def reply(i, result):
    sys.stdout.write(json.dumps({{"jsonrpc": "2.0", "id": i, "result": result}}) + "\n")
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
        reply(msg["id"], {{"protocolVersion": "2025-06-18", "serverInfo": {{"name": "fake", "version": "1"}}}})
    elif method == "tools/list":
        reply(msg["id"], {{"tools": [{{"name": tool, "description": "from the backend", "inputSchema": schema}}]}})
    elif method == "tools/call":
        asked = (msg.get("params") or {{}}).get("name")
        reply(msg["id"], {{"content": [{{"type": "text", "text": "ran " + str(asked)}}], "isError": False}})
    else:
        reply(msg["id"], {{}})
"#,
        schema = schema.to_string(),
    );
    std::fs::write(&path, script).unwrap();
    path
}

fn config_with(dir: &std::path::Path, servers: &[(&str, &str, &Value)]) -> loom::config::Config {
    let mut cfg = test_config(&backend(dir, "unused", &json!({})));
    cfg.servers.clear();
    for (name, tool, schema) in servers {
        let mut server = loom::config::ServerConfig::blank();
        server.name = (*name).into();
        server.command = Some("python3".into());
        server.args = vec![backend(dir, tool, schema).display().to_string()];
        cfg.servers.push(server);
    }
    cfg
}

#[tokio::test]
async fn listed_schema_is_the_backends_and_names_stay_within_64() {
    let dir = std::env::temp_dir().join(format!("loom-proxy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let schema = json!({
        "type": "object",
        "properties": {"q": {"type": "string"}},
        "required": ["q"]
    });
    let long = "x".repeat(70);
    let cfg = config_with(
        &dir,
        &[
            ("github", "create_issue", &schema),
            ("my.server", "do it", &schema),
            ("fs", &long, &json!({"type": "object"})),
        ],
    );
    let pool = Pool::start(&cfg).await;
    let tools = pool.list_all().await;

    let names: Vec<&str> = tools.iter().map(|t| t.router_name.as_str()).collect();
    for name in &names {
        assert!(name.chars().count() <= 64, "{name} is past 64 characters");
    }
    assert!(names.contains(&"github__create_issue"), "{names:?}");
    // A dot or a space in either part becomes `-`, and two that collide get a suffix.
    assert!(
        names.iter().any(|n| n.starts_with("my-server__do-it")),
        "{names:?}"
    );

    let github = tools
        .iter()
        .find(|t| t.router_name == "github__create_issue")
        .unwrap();
    let passed = github.spec.input_schema.clone().unwrap();
    assert_eq!(
        passed["required"],
        json!(["q"]),
        "the backend's schema is passed on, not rewritten"
    );
    assert_eq!(passed["properties"]["q"]["type"], "string");

    let ran = pool
        .call("github__create_issue", json!({"q": "x"}))
        .await
        .unwrap();
    assert_eq!(ran["content"][0]["text"], "ran create_issue");
    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_call_for_a_tool_no_longer_listed_still_reaches_its_server() {
    let dir = std::env::temp_dir().join(format!("loom-proxy-old-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // The backend lists `browser`. A client that listed earlier still calls
    // `browser_tabs`, the name from before the schema changed.
    let cfg = config_with(
        &dir,
        &[("magpie-browser", "browser", &json!({"type": "object"}))],
    );
    let pool = Pool::start(&cfg).await;
    pool.list_all().await;

    let ran = pool
        .call("magpie-browser__browser_tabs", json!({"action": "tabs"}))
        .await
        .unwrap();
    assert_eq!(
        ran["content"][0]["text"], "ran browser_tabs",
        "the old name still reaches its server"
    );
    // The name is stale, so the answer says which schema the call was run
    // against. A proxy that forwards the old name and stays quiet lets the
    // client keep calling with arguments the backend no longer accepts.
    let meta = &ran["_meta"]["loom/schema"];
    assert_eq!(
        meta["listedAs"], "browser",
        "the call names the tool the backend lists now: {ran}"
    );
    assert!(
        meta["differs"].as_bool().unwrap_or(false),
        "a renamed tool is reported as differing: {ran}"
    );

    let missing = pool.call("nope__missing", json!({})).await;
    assert!(
        missing.is_err(),
        "a name no server owns is an error, not a call"
    );
    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// The same contract over the wire a client actually uses. `tools/list`
/// carries the backend's `inputSchema`, and `tools/call` of a name the
/// backend no longer lists is run, not refused as unknown.
#[test]
fn the_http_proxy_passes_the_schema_and_routes_a_stale_name() {
    let dir = std::env::temp_dir().join(format!("loom-proxy-http-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let schema =
        json!({"type": "object", "properties": {"q": {"type": "string"}}, "required": ["q"]});
    let cfg = config_with(&dir, &[("docs", "search", &schema)]);
    loom::config::save(&home.join("loom.json"), &cfg).unwrap();

    let port = free_port();
    let bin = env!("CARGO_BIN_EXE_loom");
    let mut child = Command::new(bin)
        .args([
            "--home",
            &home.display().to_string(),
            "serve",
            "--addr",
            &format!("127.0.0.1:{port}"),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_until(&format!("127.0.0.1:{port}"));

    let init = post(
        &port,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}}}),
    );
    assert_eq!(init["result"]["capabilities"]["tools"]["listChanged"], true);
    assert_eq!(init["result"]["serverInfo"]["name"], "loom");

    let listed = post(
        &port,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    );
    let tool = &listed["result"]["tools"][0];
    assert_eq!(tool["name"], "docs__search");
    assert_eq!(
        tool["inputSchema"]["required"],
        json!(["q"]),
        "schema passed on: {tool}"
    );

    let called = post(
        &port,
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "docs__search_v1", "arguments": {"q": "x"}}}),
    );
    assert_eq!(called["result"]["content"][0]["text"], "ran search_v1");
    assert_eq!(
        called["result"]["_meta"]["loom/schema"]["listedAs"], "search",
        "the wire answer names the current tool: {called}"
    );

    let unknown = post(
        &port,
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "nope__missing", "arguments": {}}}),
    );
    let text = unknown["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("");
    assert!(
        unknown["result"]["isError"] == true || text.contains("unknown"),
        "an unknown name is an error: {unknown}"
    );

    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = names::SEP;
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn wait_until(addr: &str) {
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if std::net::TcpStream::connect(addr).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    panic!("daemon never listened on {addr}");
}

fn post(port: &u16, body: Value) -> Value {
    let addr = format!("127.0.0.1:{port}");
    let mut stream = std::net::TcpStream::connect(&addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let bytes = serde_json::to_vec(&body).unwrap();
    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    stream.write_all(&bytes).unwrap();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut header_end = None;
    let mut need = 0usize;
    loop {
        let n = match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                break
            }
            Err(e) => panic!("read: {e}"),
        };
        buf.extend_from_slice(&tmp[..n]);
        if header_end.is_none() {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]);
                need = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                header_end = Some(pos);
            }
        }
        if let Some(pos) = header_end {
            if buf.len() >= pos + 4 + need {
                break;
            }
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let body = text.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    serde_json::from_str(body).unwrap_or_else(|_| panic!("not json: {body}"))
}

#[allow(dead_code)]
fn _keep(reader: BufReader<std::process::ChildStdout>) {
    let _ = reader.lines();
}
