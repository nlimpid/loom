//! A backend changes a tool's input schema after the client has listed.
//! The daemon must notice, drop its cache, and tell the client with
//! `notifications/tools/list_changed`. The next `tools/list` carries the
//! new schema. A call made with the new name still reaches the backend.

use std::time::Duration;

use serde_json::json;

/// Drive the pool in-process rather than through HTTP, so the assertion is
/// about schema propagation and not about the framing.
#[tokio::test]
async fn a_backend_schema_change_reaches_the_client() {
    let dir = std::env::temp_dir().join(format!("loom-schema-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // The fake speaks on its own stdin. The daemon starts it as a command,
    // so the fake has to be a program. Write it out.
    let fake = dir.join("fake.py");
    std::fs::write(
        &fake,
        r#"
import json, sys
schema = {"type": "object", "properties": {"q": {"type": "string"}}, "required": ["q"]}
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
        reply(msg["id"], {"protocolVersion": "2025-06-18", "capabilities": {"tools": {"listChanged": True}}, "serverInfo": {"name": "fake", "version": "1"}})
    elif method == "tools/list":
        reply(msg["id"], {"tools": [{"name": "search", "description": "find", "inputSchema": schema}]})
    elif method == "tools/call":
        name = (msg.get("params") or {}).get("name")
        if name == "bump":
            schema["properties"]["limit"] = {"type": "integer"}
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}) + "\n")
            sys.stdout.flush()
            reply(msg["id"], {"content": [{"type": "text", "text": "bumped"}], "isError": False})
        else:
            reply(msg["id"], {"content": [{"type": "text", "text": "ok"}], "isError": False})
    else:
        reply(msg["id"], {})
"#,
    )
    .unwrap();

    let cfg = loom::test_config(&fake);
    let pool = loom::Pool::start(&cfg, &dir).await;
    let mut bus = pool.subscribe();

    let first = pool.list_all().await;
    assert_eq!(first.len(), 1, "the fake lists one tool");
    assert_eq!(first[0].router_name, "docs__search");
    let before = first[0].spec.input_schema.clone().unwrap();
    assert!(before["properties"].get("limit").is_none());

    let bumped = pool.call("docs__search", json!({})).await;
    // The tool is `search`, not `bump`. Call the backend's bump by its
    // router name once the fake grows the schema on any call? The fake
    // only bumps on `bump`, which isn't listed. Call it by split name.
    let _ = bumped;
    let changed = pool.call("docs__bump", json!({})).await.expect("bump call");
    assert_eq!(changed["content"][0]["text"], "bumped");

    let notice = tokio::time::timeout(Duration::from_secs(5), bus.recv())
        .await
        .expect("schema notice in time")
        .expect("schema notice");
    assert_eq!(notice.server, "docs");
    assert!(
        notice.tools.iter().any(|t| t
            .spec
            .input_schema
            .as_ref()
            .and_then(|s| s["properties"].get("limit"))
            .is_some()),
        "the notice carries the grown schema, not the one the client already has"
    );

    let second = pool.list_all().await;
    let after = second[0].spec.input_schema.clone().unwrap();
    assert!(
        after["properties"].get("limit").is_some(),
        "tools/list after the notice is the new schema"
    );
    assert_ne!(before, after);

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A Streamable HTTP backend that tells loom about a change only on the
/// GET stream it holds open, never in a POST reply. Without the standing
/// GET the notice never comes; loom would learn at the next `tools/list`.
#[tokio::test]
async fn a_change_pushed_on_the_standing_get_reaches_the_client() {
    let dir = std::env::temp_dir().join(format!("loom-get-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("fake.py");
    std::fs::write(
        &fake,
        r#"
import json, queue, sys, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
schema = {"type": "object", "properties": {"q": {"type": "string"}}}
streams = []
class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def answer(self, status, body=b"", ctype="application/json", extra=()):
        self.send_response(status)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        for k, v in extra:
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(body)
    def do_POST(self):
        msg = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if "id" not in msg:
            return self.answer(202)
        method = msg.get("method")
        extra = ()
        if method == "initialize":
            result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {"listChanged": True}}, "serverInfo": {"name": "fake", "version": "1"}}
            extra = (("Mcp-Session-Id", "s1"),)
        elif self.headers.get("Mcp-Session-Id") != "s1":
            return self.answer(400, b"no session")
        elif method == "tools/list":
            result = {"tools": [{"name": "search", "inputSchema": schema}]}
        elif method == "tools/call":
            # loom opens the GET after initialize, on its own task. Under
            # load the call can get here first, and a notice pushed to no
            # stream is lost, so wait for one.
            deadline = time.time() + 5
            while not streams and time.time() < deadline:
                time.sleep(0.01)
            schema["properties"]["limit"] = {"type": "integer"}
            for q in streams:
                q.put({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
            result = {"content": [{"type": "text", "text": "bumped"}], "isError": False}
        else:
            result = {}
        self.answer(200, json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}).encode(), extra=extra)
    def do_GET(self):
        if self.headers.get("Mcp-Session-Id") != "s1":
            return self.answer(400, b"no session")
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        q = queue.Queue()
        streams.append(q)
        while True:
            self.wfile.write(("data: " + json.dumps(q.get()) + "\n\n").encode())
            self.wfile.flush()
server = ThreadingHTTPServer(("127.0.0.1", 0), H)
print(server.server_address[1], flush=True)
server.serve_forever()
"#,
    )
    .unwrap();
    let mut child = tokio::process::Command::new("python3")
        .arg(&fake)
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    use tokio::io::AsyncBufReadExt;
    let mut port = String::new();
    tokio::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut port)
        .await
        .unwrap();

    let mut cfg = loom::test_config(&fake);
    let server = &mut cfg.servers[0];
    server.command = None;
    server.args.clear();
    server.transport = loom::config::Transport::Http;
    server.url = Some(format!("http://127.0.0.1:{}/mcp", port.trim()));
    let pool = loom::Pool::start(&cfg, &dir).await;
    let mut bus = pool.subscribe();

    let first = pool.list_all().await;
    assert_eq!(first.len(), 1, "the fake lists one tool");
    let changed = pool.call("docs__bump", json!({})).await.expect("bump call");
    assert_eq!(changed["content"][0]["text"], "bumped");

    let notice = tokio::time::timeout(Duration::from_secs(5), bus.recv())
        .await
        .expect("the notice pushed on the GET stream arrives")
        .expect("schema notice");
    assert_eq!(notice.server, "docs");
    assert!(notice.tools.iter().any(|t| t
        .spec
        .input_schema
        .as_ref()
        .and_then(|s| s["properties"].get("limit"))
        .is_some()));

    pool.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}
