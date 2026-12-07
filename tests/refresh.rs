//! A backend that rejects the bearer it was given, then accepts the one a
//! refresh minted. The daemon has to do that on its own: the caller posts
//! tools/list once and gets the tools, and both stores hold the new token.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// An MCP server that 401s anything but `good`, and a token endpoint that
/// mints `good` once and remembers which refresh token it was given.
fn stand_in() -> (String, String, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen.clone();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = format!("http://{addr}");
    std::thread::spawn(move || {
        for stream in listener.incoming().take(8) {
            let Ok(mut stream) = stream else { continue };
            stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
            // Kept open. The daemon reuses the connection, and closing
            // after the first request resets the retry that follows a refresh.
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
                    let Some(split) = buf.windows(4).position(|w| w == b"\r\n\r\n") else { break };
                    let head = String::from_utf8_lossy(&buf[..split]).into_owned();
                    let len: usize = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok())?
                        })
                        .unwrap_or(0);
                    let start = split + 4;
                    if buf.len() < start + len {
                        break;
                    }
                    let body = String::from_utf8_lossy(&buf[start..start + len]).into_owned();
                    answer(&mut stream, &head, &body, &recorded);
                    buf.drain(..start + len);
                }
            }
        }
    });
    (format!("{origin}/mcp"), format!("{origin}/token"), seen)
}

fn answer(stream: &mut std::net::TcpStream, head: &str, body: &str, recorded: &Mutex<Vec<String>>) {
            let path = head.split_whitespace().nth(1).unwrap_or("/");
            let bearer = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("authorization").then(|| v.trim().to_string())
                })
                .unwrap_or_default();
            recorded.lock().unwrap().push(format!("{path} {bearer}"));

            let (status, payload): (u16, Vec<u8>) = if path.starts_with("/token") {
                let form = body.to_string();
                recorded.lock().unwrap().push(form);
                (
                    200,
                    br#"{"access_token":"good","refresh_token":"refresh-2","expires_in":3600,"scope":"read"}"#.to_vec(),
                )
            } else if bearer == "Bearer good" {
                let id = serde_json::from_str::<serde_json::Value>(body)
                    .ok()
                    .and_then(|v| v.get("id").cloned())
                    .unwrap_or(serde_json::json!(1));
                let payload = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"tools": [{"name": "issues", "inputSchema": {"type": "object"}}]}
                });
                (200, serde_json::to_vec(&payload).unwrap())
            } else {
                (401, b"expired".to_vec())
            };
            let challenge = if status == 401 {
                "www-authenticate: Bearer error=\"invalid_token\"\r\n"
            } else {
                ""
            };
            let resp = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{challenge}connection: close\r\n\r\n",
                payload.len()
            );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.write_all(&payload);
}

#[tokio::test]
async fn a_rejected_token_is_refreshed_and_the_list_succeeds() {
    let dir = std::env::temp_dir().join(format!("loom-refresh-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var(loom::config::STATE_DIR_ENV, &dir);

    let (mcp, token, seen) = stand_in();
    let mut server = loom::config::ServerConfig::blank();
    server.name = "linear".into();
    server.url = Some(mcp);
    server.headers.insert("Authorization".into(), "Bearer stale".into());
    let cfg = loom::config::Config { servers: vec![server], ..loom::config::Config::default() };
    loom::config::save(&dir.join("loom.json"), &cfg).unwrap();

    let store = loom::store::Store::open(&dir.join("loom.db")).unwrap();
    store.added("linear", cfg.servers[0].url.as_deref().unwrap()).unwrap();
    store
        .signed_in(
            &dir.join("loom.json"),
            "linear",
            "stale",
            Some("refresh-1"),
            Some("read"),
            1,
            Some(1_700_000_000),
            &token,
            Some("client-1"),
        )
        .unwrap();

    let pool = loom::Pool::start_at(
        &loom::config::load(&dir.join("loom.json")).unwrap(),
        &dir.join("loom.db"),
    )
    .await;
    let tools = pool.list_all().await;
    let trace = seen.lock().unwrap().join("\n");
    let failures = pool.list_failures().await;
    assert_eq!(tools.len(), 1, "failures: {failures:?}\ntrace:\n{trace}");
    assert_eq!(tools[0].router_name, "linear__issues");

    let stored = loom::store::Store::open(&dir.join("loom.db")).unwrap();
    let grant = stored.refresh_grant("linear").unwrap().unwrap();
    assert_eq!(grant.refresh_token, "refresh-2");
    assert!(grant.expires_at.unwrap() > loom::store::unix_now());
    let saved = loom::config::load(&dir.join("loom.json")).unwrap();
    assert_eq!(loom::store::Store::configured_bearer(&saved, "linear").as_deref(), Some("good"));
    assert!(trace.contains("refresh_token=refresh-1"), "{trace}");

    let _ = std::fs::remove_dir_all(&dir);
}
