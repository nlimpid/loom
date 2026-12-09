//! The path a client actually takes: Streamable HTTP to `/mcp`.
//!
//! initialize advertises `listChanged`, tools/list names the backend tool
//! `<server>__<tool>` with the backend's own input schema, and tools/call
//! returns what the backend returned.

use std::io::Read;
use std::io::Write;
use std::net::TcpStream;
use std::time::Duration;

use serde_json::json;

fn post(addr: &str, body: &serde_json::Value) -> (u16, String, String) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let bytes = serde_json::to_vec(body).unwrap();
    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    stream.write_all(&bytes).unwrap();
    // The daemon keeps the connection open, so read until Content-Length
    // bytes of body have arrived rather than until the socket closes.
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let mut header_end = None;
    let mut need = 0usize;
    loop {
        let n = match stream.read(&mut tmp) {
            Ok(n) => n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                break;
            }
            Err(e) => panic!("read: {e}"),
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if header_end.is_none() {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]);
                need = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())?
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
    let text = String::from_utf8_lossy(&buf).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or(("", &text));
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .unwrap_or("0")
        .parse()
        .unwrap_or(0);
    let session = head
        .lines()
        .find_map(|l| {
            l.split_once(':').and_then(|(k, v)| {
                k.eq_ignore_ascii_case("mcp-session-id")
                    .then(|| v.trim().to_string())
            })
        })
        .unwrap_or_default();
    (status, session, body.to_string())
}

#[tokio::test]
async fn http_lists_and_calls_through_the_proxy() {
    let dir = std::env::temp_dir().join(format!("loom-http-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("fake.py");
    std::fs::write(
        &fake,
        r#"
import json, sys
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
        reply(msg["id"], {"protocolVersion": "2025-06-18", "serverInfo": {"name": "fake", "version": "1"}})
    elif method == "tools/list":
        reply(msg["id"], {"tools": [{"name": "echo", "description": "says it back", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}]})
    elif method == "tools/call":
        args = (msg.get("params") or {}).get("arguments") or {}
        reply(msg["id"], {"content": [{"type": "text", "text": "echo:" + str(args.get("text", ""))}], "isError": False})
    else:
        reply(msg["id"], {})
"#,
    )
    .unwrap();

    let cfg = loom::test_config(&fake);
    let pool = loom::Pool::start(&cfg, &dir).await;
    let front = loom::server::Front::new(pool);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    listener.set_nonblocking(false).unwrap();
    let front2 = front.clone();
    // Accept on a plain thread. A spawned tokio task in this test was not
    // polled before the client gave up, so the request never arrived.
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for _ in 0..8 {
            let Ok((socket, _)) = listener.accept() else {
                break;
            };
            socket.set_nonblocking(true).ok();
            let socket = rt
                .block_on(async { tokio::net::TcpStream::from_std(socket) })
                .expect("from_std");
            let front = front2.clone();
            rt.block_on(front.handle_conn_pub(socket)).ok();
        }
    });
    let (status, _, body) = post(
        &addr,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}}),
    );
    assert_eq!(status, 200, "body={body:?}");
    let init: serde_json::Value = serde_json::from_str(body.trim()).unwrap();
    assert_eq!(init["result"]["capabilities"]["tools"]["listChanged"], true);
    assert!(init["result"]["instructions"]
        .as_str()
        .unwrap()
        .contains("docs"));

    let (status, _, body) = post(
        &addr,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    );
    assert_eq!(status, 200, "{body}");
    let list: serde_json::Value = serde_json::from_str(body.trim()).unwrap();
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "docs__echo");
    assert_eq!(
        tools[0]["inputSchema"]["properties"]["text"]["type"],
        "string"
    );

    let (status, _, body) = post(
        &addr,
        &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "docs__echo", "arguments": {"text": "hi"}}}),
    );
    assert_eq!(status, 200, "{body}");
    let call: serde_json::Value = serde_json::from_str(body.trim()).unwrap();
    assert_eq!(call["result"]["content"][0]["text"], "echo:hi");

    let _ = std::fs::remove_dir_all(&dir);
}
