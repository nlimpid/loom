//! Who may reach `/mcp`. A `tools/call` runs whatever the backend does, so
//! a refused request must never get as far as the backend: the fake here
//! records every call it receives, and each refusal is checked against
//! that record as well as against the status.

use std::io::Read;
use std::io::Write;
use std::net::TcpStream;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::json;

const FAKE: &str = r#"
import json, os, sys
calls = os.path.join(os.path.dirname(os.path.abspath(__file__)), "calls")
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
        reply(msg["id"], {"tools": [{"name": "run", "description": "has side effects", "inputSchema": {"type": "object"}}]})
    elif method == "tools/call":
        with open(calls, "a") as f:
            f.write("call\n")
        reply(msg["id"], {"content": [{"type": "text", "text": "ran"}], "isError": False})
    else:
        reply(msg["id"], {})
"#;

/// A daemon on loopback, or with `token` the one `serve --lan` runs.
async fn daemon(name: &str, token: Option<&str>) -> (String, PathBuf) {
    let dir = std::env::temp_dir().join(format!("loom-guard-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = dir.join("fake.py");
    std::fs::write(&fake, FAKE).unwrap();
    let pool = loom::Pool::start(&loom::test_config(&fake), &dir).await;
    let front = match token {
        Some(token) => loom::server::Front::lan(pool, token.to_string()),
        None => loom::server::Front::new(pool),
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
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
            rt.block_on(front.handle_conn_pub(socket)).ok();
        }
    });
    (addr, dir)
}

/// POST a `tools/call` with exactly these headers (plus Content-Length)
/// and return the status.
fn call(addr: &str, headers: &[(&str, &str)]) -> u16 {
    let body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "docs__run", "arguments": {}}
    }))
    .unwrap();
    let mut req = String::from("POST /mcp HTTP/1.1\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(req.as_bytes()).unwrap();
    stream.write_all(&body).unwrap();
    let mut buf = [0u8; 64];
    let n = stream.read(&mut buf).unwrap();
    let head = String::from_utf8_lossy(&buf[..n]);
    head.split_whitespace()
        .nth(1)
        .unwrap_or("0")
        .parse()
        .unwrap_or(0)
}

fn calls(dir: &Path) -> usize {
    std::fs::read_to_string(dir.join("calls"))
        .map(|t| t.lines().count())
        .unwrap_or(0)
}

#[tokio::test]
async fn a_foreign_origin_on_mcp_is_refused() {
    let (addr, dir) = daemon("origin", None).await;
    let json = ("Content-Type", "application/json");
    let host = ("Host", addr.as_str());

    assert_eq!(
        call(&addr, &[host, json, ("Origin", "https://evil.example")]),
        403
    );
    assert_eq!(call(&addr, &[host, json, ("Origin", "null")]), 403);
    assert_eq!(calls(&dir), 0, "a refused call reached the backend");

    // The local page and a client that sends no Origin still get through.
    assert_eq!(
        call(&addr, &[host, json, ("Origin", "http://localhost:5173")]),
        200
    );
    assert_eq!(call(&addr, &[host, json]), 200);
    assert_eq!(calls(&dir), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_text_plain_post_is_refused() {
    let (addr, dir) = daemon("content-type", None).await;
    let host = ("Host", addr.as_str());

    // What a cross-site `fetch` with `mode: "no-cors"` or a form sends.
    assert_eq!(call(&addr, &[host, ("Content-Type", "text/plain")]), 415);
    assert_eq!(call(&addr, &[host]), 415);
    assert_eq!(calls(&dir), 0, "a refused call reached the backend");

    assert_eq!(
        call(
            &addr,
            &[host, ("Content-Type", "application/json; charset=utf-8")]
        ),
        200
    );
    assert_eq!(calls(&dir), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_rebound_host_is_refused() {
    let (addr, dir) = daemon("host", None).await;
    let port = addr.rsplit_once(':').unwrap().1;
    let json = ("Content-Type", "application/json");

    // DNS rebinding: the browser thinks it is talking to attacker.example.
    let rebound = format!("attacker.example:{port}");
    assert_eq!(call(&addr, &[("Host", rebound.as_str()), json]), 403);
    // Loopback, but another port: a page served from there named this one.
    assert_eq!(call(&addr, &[("Host", "127.0.0.1:1"), json]), 403);
    assert_eq!(calls(&dir), 0, "a refused call reached the backend");

    let localhost = format!("localhost:{port}");
    assert_eq!(call(&addr, &[("Host", localhost.as_str()), json]), 200);
    assert_eq!(calls(&dir), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_request_without_the_token_is_refused() {
    let token = "a".repeat(64);
    let (addr, dir) = daemon("token", Some(&token)).await;
    let json = ("Content-Type", "application/json");
    // With --lan the Host is the machine's LAN address, which is fine.
    let host = ("Host", "192.168.1.20:3427");

    assert_eq!(call(&addr, &[host, json]), 401);
    let wrong = format!("Bearer {}b", "a".repeat(63));
    assert_eq!(
        call(&addr, &[host, json, ("Authorization", wrong.as_str())]),
        401
    );
    let short = "Bearer aaaa";
    assert_eq!(call(&addr, &[host, json, ("Authorization", short)]), 401);
    assert_eq!(calls(&dir), 0, "a refused call reached the backend");

    let right = format!("Bearer {token}");
    assert_eq!(
        call(&addr, &[host, json, ("Authorization", right.as_str())]),
        200
    );
    // The token does not excuse a foreign Origin.
    assert_eq!(
        call(
            &addr,
            &[
                host,
                json,
                ("Authorization", right.as_str()),
                ("Origin", "https://evil.example")
            ]
        ),
        403
    );
    assert_eq!(calls(&dir), 1);
    let _ = std::fs::remove_dir_all(&dir);
}
