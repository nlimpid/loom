//! HTTP calls to one backend run at the same time, and a call that timed
//! out is not delivered afterwards.
//!
//! The stand-in records when each request arrived. `slow` holds its answer
//! for three seconds; `hang` never answers. A later call has to reach the
//! backend while the first is still unanswered, and a POST that never
//! answers has to stop blocking the ones after it.

use std::io::Read;
use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use serde_json::json;
use serde_json::Value;

struct Hit {
    at: Duration,
    method: String,
    name: String,
}

/// An MCP server on loopback. `slow` answers after three seconds; `hang`
/// never does. Everything else answers at once. The standing GET is a 405,
/// which is how Streamable HTTP says there is no event stream.
fn stand_in() -> (String, Arc<Mutex<Vec<Hit>>>) {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let recorded = hits.clone();
    let opened = Instant::now();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let recorded = recorded.clone();
            std::thread::spawn(move || {
                let mut stream = stream.unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(8))).ok();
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
                        answer(&mut stream, &head, &body, &recorded, opened);
                        buf.drain(..start + len);
                    }
                }
            });
        }
    });
    (format!("http://{addr}/mcp"), hits)
}

fn answer(
    stream: &mut std::net::TcpStream,
    head: &str,
    body: &str,
    hits: &Mutex<Vec<Hit>>,
    opened: Instant,
) {
    if head.starts_with("GET") {
        let _ = stream.write_all(
            b"HTTP/1.1 405 Method Not Allowed\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        );
        return;
    }
    let msg: Value = serde_json::from_str(body).unwrap_or(json!({}));
    let method = msg
        .get("method")
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .to_string();
    let name = msg
        .pointer("/params/name")
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    hits.lock().unwrap().push(Hit {
        at: opened.elapsed(),
        method: method.clone(),
        name: name.clone(),
    });
    if name == "slow" {
        std::thread::sleep(Duration::from_secs(3));
    }
    if name == "hang" {
        // The caller has already given up. Holding the answer is what
        // shows whether a later call is still waiting on this POST.
        std::thread::sleep(Duration::from_secs(30));
    }
    let result = match method.as_str() {
        "initialize" => json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fake", "version": "1"}
        }),
        "tools/list" => json!({"tools": [
            {"name": "slow", "inputSchema": {"type": "object"}},
            {"name": "fast", "inputSchema": {"type": "object"}},
            {"name": "hang", "inputSchema": {"type": "object"}}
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

fn config(url: &str, call_secs: u64) -> loom::config::Config {
    let mut server = loom::config::ServerConfig::blank();
    server.name = "docs".into();
    server.transport = loom::config::Transport::Http;
    server.url = Some(url.into());
    loom::config::Config {
        servers: vec![server],
        call_secs,
        ..loom::config::Config::default()
    }
}

fn calls(hits: &Mutex<Vec<Hit>>) -> Vec<(Duration, String)> {
    hits.lock()
        .unwrap()
        .iter()
        .filter(|h| h.method == "tools/call")
        .map(|h| (h.at, h.name.clone()))
        .collect()
}

#[tokio::test]
async fn calls_to_one_http_server_run_together_and_a_timed_out_call_is_not_delivered() {
    let (url, hits) = stand_in();
    let dir = std::env::temp_dir().join(format!("loom-http-calls-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pool = loom::Pool::start(&config(&url, 5), &dir).await;

    let slow = tokio::spawn({
        let pool = pool.clone();
        async move { pool.call("docs__slow", json!({})).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = Instant::now();
    let fast = pool.call("docs__fast", json!({})).await.expect("fast");
    let fast_took = started.elapsed();
    assert_eq!(fast["content"][0]["text"], "fast");
    assert!(
        fast_took < Duration::from_secs(1),
        "fast waited behind slow: {fast_took:?}, deliveries: {:?}",
        calls(&hits)
    );
    slow.await.unwrap().unwrap();

    // The caller gives up after a second. The backend must not see the
    // call after that, and a POST that never answers must not hold the next.
    let tight = loom::Pool::start(&config(&url, 1), &dir).await;
    let before = calls(&hits).len();
    let given_up = Instant::now();
    let err = tight
        .call("docs__slow", json!({}))
        .await
        .expect_err("slow outruns callSecs");
    assert!(err.to_string().contains("did not answer in 1s"), "{err}");
    let late = calls(&hits).into_iter().skip(before).filter(|(at, name)| {
        name == "slow" && at.saturating_sub(Duration::from_millis(100)) > given_up.elapsed()
    });
    assert_eq!(
        late.count(),
        0,
        "the timed-out call was delivered: {:?}",
        calls(&hits)
    );

    let started = Instant::now();
    let fast =
        tokio::time::timeout(Duration::from_secs(2), tight.call("docs__fast", json!({}))).await;
    assert!(
        fast.is_ok(),
        "a POST that never answers blocked the next call for {:?}",
        started.elapsed()
    );
    assert_eq!(fast.unwrap().unwrap()["content"][0]["text"], "fast");
    pool.shutdown().await;
    tight.shutdown().await;
}
