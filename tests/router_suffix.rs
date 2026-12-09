//! A router name that got a `_2` suffix is still the tool it was given to.
//!
//! `a.b` and `a-b` both sanitize to `a-b`, so the second is listed as
//! `docs__a-b_2`. Calling that name has to reach the backend as `a-b`.

use std::io::Read;
use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::json;
use serde_json::Value;

fn stand_in(seen: Arc<Mutex<Vec<String>>>) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let seen = seen.clone();
            std::thread::spawn(move || {
                let mut stream = stream.unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(4))).ok();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                loop {
                    let n = match stream.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    loop {
                        let Some(split) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                            break;
                        };
                        let head = String::from_utf8_lossy(&buf[..split]).into_owned();
                        let len: usize = head
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse().ok())?
                            })
                            .unwrap_or(0);
                        let start = split + 4;
                        if buf.len() < start + len {
                            break;
                        }
                        let body = String::from_utf8_lossy(&buf[start..start + len]).into_owned();
                        answer(&mut stream, &head, &body, &seen);
                        buf.drain(..start + len);
                    }
                }
            });
        }
    });
    format!("http://{addr}/mcp")
}

fn answer(stream: &mut std::net::TcpStream, head: &str, body: &str, seen: &Mutex<Vec<String>>) {
    if head.starts_with("GET") {
        let _ = stream.write_all(
            b"HTTP/1.1 405 Method Not Allowed\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        );
        return;
    }
    let msg: Value = serde_json::from_str(body).unwrap_or(json!({}));
    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let name = msg
        .pointer("/params/name")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    if method == "tools/call" {
        seen.lock().unwrap().push(name.clone());
    }
    let result = match method {
        "initialize" => json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fake", "version": "1"}
        }),
        "tools/list" => json!({"tools": [
            {"name": "a.b", "inputSchema": {"type": "object"}},
            {"name": "a-b", "inputSchema": {"type": "object"}}
        ]}),
        "tools/call" => json!({"content": [{"type": "text", "text": name}], "isError": false}),
        _ => json!({}),
    };
    let id = msg.get("id").cloned().unwrap_or(Value::Null);
    let payload =
        serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": id, "result": result})).unwrap();
    let resp = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: keep-alive\r\n\r\n",
        payload.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.write_all(&payload);
}

#[tokio::test]
async fn a_suffixed_router_name_calls_the_tool_it_was_given_to() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let url = stand_in(seen.clone());
    let dir = std::env::temp_dir().join(format!("loom-suffix-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut server = loom::config::ServerConfig::blank();
    server.name = "docs".into();
    server.transport = loom::config::Transport::Http;
    server.url = Some(url);
    let cfg = loom::config::Config {
        servers: vec![server],
        ..loom::config::Config::default()
    };
    let pool = loom::Pool::start(&cfg, &dir).await;

    let listed = pool.list_all().await;
    let names: Vec<_> = listed.iter().map(|t| t.router_name.clone()).collect();
    assert_eq!(
        names,
        vec!["docs__a-b".to_string(), "docs__a-b_2".to_string()],
        "{listed:?}"
    );

    let out = pool
        .call("docs__a-b_2", json!({}))
        .await
        .expect("the suffixed name is callable");
    assert_eq!(
        out["content"][0]["text"], "a-b",
        "the backend was called as {out}"
    );
    assert_eq!(seen.lock().unwrap().as_slice(), ["a-b"]);
    pool.shutdown().await;
}
