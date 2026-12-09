//! One tool without a name does not empty the server's list, and the
//! previous list stays on disk.

use std::io::Read;
use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::json;
use serde_json::Value;

/// `tools/list` returns `tools`, which the test replaces after the first
/// good list. The standing GET is a 405.
fn stand_in(tools: Arc<Mutex<Value>>) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let tools = tools.clone();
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
                        answer(&mut stream, &head, &body, &tools);
                        buf.drain(..start + len);
                    }
                }
            });
        }
    });
    format!("http://{addr}/mcp")
}

fn answer(stream: &mut std::net::TcpStream, head: &str, body: &str, tools: &Mutex<Value>) {
    if head.starts_with("GET") {
        let _ = stream.write_all(
            b"HTTP/1.1 405 Method Not Allowed\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        );
        return;
    }
    let msg: Value = serde_json::from_str(body).unwrap_or(json!({}));
    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let result = match method {
        "initialize" => json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fake", "version": "1"}
        }),
        "tools/list" => json!({"tools": tools.lock().unwrap().clone()}),
        "tools/call" => json!({"content": [{"type": "text", "text": "ok"}], "isError": false}),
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

fn config(url: &str) -> loom::config::Config {
    let mut server = loom::config::ServerConfig::blank();
    server.name = "docs".into();
    server.transport = loom::config::Transport::Http;
    server.url = Some(url.into());
    // revalidateSecs at 0: the call's list is not trusted, so it asks again
    // and that is where the malformed page is seen.
    loom::config::Config {
        servers: vec![server],
        revalidate_secs: 0,
        ..loom::config::Config::default()
    }
}

#[tokio::test]
async fn one_malformed_tool_does_not_empty_the_list() {
    let good = json!([{"name": "search", "inputSchema": {"type": "object", "properties": {}}}]);
    let tools = Arc::new(Mutex::new(good.clone()));
    let url = stand_in(tools.clone());
    let dir = std::env::temp_dir().join(format!("loom-bad-tool-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pool = loom::Pool::start(&config(&url), &dir).await;
    let mut bus = pool.subscribe();

    let listed = pool.list_all().await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].tool, "search");
    let saved = dir.join("schemas").join("docs.json");
    let before = std::fs::read_to_string(&saved).unwrap();

    // One tool the server listed has no name. The good one stays, and the
    // empty list is not what clients are told, or what is saved.
    *tools.lock().unwrap() = json!([
        {"name": "search", "inputSchema": {"type": "object", "properties": {}}},
        {"inputSchema": {"type": "object"}}
    ]);
    // A list answers from the cache, so the bad page is seen by the re-list
    // a call makes. That is also what would save and broadcast it.
    pool.call("docs__search", json!({})).await.ok();
    let again = pool.list_all().await;
    assert!(
        again.iter().any(|t| t.tool == "search"),
        "the good tool was dropped: {:?}",
        again.iter().map(|t| t.tool.clone()).collect::<Vec<_>>()
    );
    let failures = pool.list_failures().await;
    assert!(
        again.len() == 1 || !failures.is_empty(),
        "neither the bad tool was skipped nor the failure reported: list={again:?} failures={failures:?}"
    );
    let notice = tokio::time::timeout(Duration::from_millis(400), bus.recv()).await;
    assert!(
        notice.is_err(),
        "the malformed list was broadcast as a change: {notice:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&saved).unwrap(),
        before,
        "the saved list was overwritten"
    );
    pool.shutdown().await;
}
