//! A token refresh rewrites the Authorization header. That is the same
//! server: the cached list, the list before it, and the saved file stay,
//! and a schema change that spans the refresh is still announced.

use std::io::Read;
use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::json;

/// Answers `tools/list` from a file, so the test can change the schema
/// between the refresh and the next list. The standing GET is a 405.
fn stand_in(schema: Arc<Mutex<Vec<&'static str>>>) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let schema = schema.clone();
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
                        answer(&mut stream, &head, &body, &schema);
                        buf.drain(..start + len);
                    }
                }
            });
        }
    });
    format!("http://{addr}/mcp")
}

fn answer(stream: &mut std::net::TcpStream, head: &str, body: &str, schema: &Mutex<Vec<&str>>) {
    if head.starts_with("GET") {
        let _ = stream.write_all(
            b"HTTP/1.1 405 Method Not Allowed\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        );
        return;
    }
    let msg: serde_json::Value = serde_json::from_str(body).unwrap_or(json!({}));
    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let required = schema.lock().unwrap().clone();
    let properties: serde_json::Map<_, _> = required
        .iter()
        .map(|k| (k.to_string(), json!({"type": "string"})))
        .collect();
    let result = match method {
        "initialize" => json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fake", "version": "1"}
        }),
        "tools/list" => json!({"tools": [{
            "name": "search",
            "inputSchema": {"type": "object", "properties": properties, "required": required}
        }]}),
        _ => json!({}),
    };
    let id = msg.get("id").cloned().unwrap_or(serde_json::Value::Null);
    let payload =
        serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": id, "result": result})).unwrap();
    let resp = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: keep-alive\r\n\r\n",
        payload.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.write_all(&payload);
}

fn required_of(tools: &[loom::ExposedTool]) -> serde_json::Value {
    tools[0].spec.input_schema.as_ref().unwrap()["required"].clone()
}

#[tokio::test]
async fn a_header_or_env_change_keeps_the_list_and_a_change_across_it_is_announced() {
    let schema = Arc::new(Mutex::new(vec!["q"]));
    let url = stand_in(schema.clone());
    let dir = std::env::temp_dir().join(format!("loom-refresh-list-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let mut server = loom::config::ServerConfig::blank();
    server.name = "docs".into();
    server.transport = loom::config::Transport::Http;
    server.url = Some(url);
    server
        .headers
        .insert("Authorization".into(), "Bearer old".into());
    server.env.insert("TOKEN".into(), "old".into());
    let mut cfg = loom::config::Config {
        servers: vec![server],
        ..loom::config::Config::default()
    };
    let pool = loom::Pool::start(&cfg, &dir).await;
    let mut bus = pool.subscribe();
    assert_eq!(required_of(&pool.list_all().await), json!(["q"]));
    let saved = dir.join("schemas").join("docs.json");
    assert!(saved.exists(), "the list is saved");
    let before = std::fs::read_to_string(&saved).unwrap();

    // What a refresh writes: a new bearer, and nothing else about the server.
    cfg.servers[0]
        .headers
        .insert("Authorization".into(), "Bearer new".into());
    pool.apply_config(&cfg).await;
    assert!(
        saved.exists(),
        "a header-only change deleted the saved list"
    );
    assert_eq!(
        std::fs::read_to_string(&saved).unwrap(),
        before,
        "the saved list was rewritten"
    );
    assert_eq!(
        required_of(&pool.list_all().await),
        json!(["q"]),
        "the cached list was dropped"
    );

    // The same for an env-only change, which a token can also ride in.
    cfg.servers[0].env.insert("TOKEN".into(), "new".into());
    pool.apply_config(&cfg).await;
    assert!(saved.exists(), "an env-only change deleted the saved list");

    // The schema moved while the old connection was up. The next list,
    // which a call makes, still announces that.
    *schema.lock().unwrap() = vec!["q", "limit"];
    pool.call("docs__search", json!({"q": "x"})).await.unwrap();
    let notice = tokio::time::timeout(Duration::from_secs(5), bus.recv())
        .await
        .expect("no notice")
        .unwrap();
    assert_eq!(required_of(&notice.tools), json!(["q", "limit"]));
    pool.shutdown().await;
}
