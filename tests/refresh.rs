//! A backend that rejects the bearer it was given, then accepts the one a
//! refresh minted. The daemon has to do that on its own: the caller posts
//! tools/list once and gets the tools, and both stores hold the new token.

use std::io::Read;
use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

/// An MCP server that 401s anything but `good`, and a token endpoint that
/// mints `good` once and remembers which refresh token it was given.
/// `call_once` makes the first `tools/call` the expired one, so a list can
/// succeed with `stale` and the call is what meets the 401.
fn stand_in() -> (String, String, Arc<Mutex<Vec<String>>>) {
    stand_in_with(false)
}

fn stand_in_call_once() -> (String, String, Arc<Mutex<Vec<String>>>) {
    stand_in_with(true)
}

fn stand_in_with(call_once: bool) -> (String, String, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen.clone();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = format!("http://{addr}");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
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
                    answer(&mut stream, &head, &body, &recorded, call_once, &calls);
                    buf.drain(..start + len);
                }
            }
        }
    });
    (format!("{origin}/mcp"), format!("{origin}/token"), seen)
}

fn answer(
    stream: &mut std::net::TcpStream,
    head: &str,
    body: &str,
    recorded: &Mutex<Vec<String>>,
    call_once: bool,
    calls: &std::sync::atomic::AtomicUsize,
) {
    let path = head.split_whitespace().nth(1).unwrap_or("/");
    let bearer = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("authorization")
                .then(|| v.trim().to_string())
        })
        .unwrap_or_default();
    let method = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("method").and_then(|m| m.as_str()).map(str::to_string))
        .unwrap_or_default();
    recorded
        .lock()
        .unwrap()
        .push(format!("{path} {method} {bearer}"));

    let (status, payload): (u16, Vec<u8>) = if path.starts_with("/token") {
        let form = body.to_string();
        recorded.lock().unwrap().push(form);
        (
                    200,
                    br#"{"access_token":"good","refresh_token":"refresh-2","expires_in":3600,"scope":"read"}"#.to_vec(),
                )
    } else if call_once && method == "tools/call" {
        // The first call is the expired one, even with a bearer a list
        // just accepted. A second call, which a retry would send, is not.
        let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 0 {
            (401, b"expired".to_vec())
        } else {
            accepted(body)
        }
    } else if bearer == "Bearer good" || (call_once && method != "tools/call" && !method.is_empty())
    {
        accepted(body)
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

/// A 200 for whichever method arrived, so a list and a call are not the
/// same answer.
fn accepted(body: &str) -> (u16, Vec<u8>) {
    let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
    let id = parsed.get("id").cloned().unwrap_or(serde_json::json!(1));
    let method = parsed.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let result = if method == "tools/call" {
        serde_json::json!({"content": [{"type": "text", "text": "ok"}], "isError": false})
    } else {
        serde_json::json!({"tools": [{"name": "issues", "inputSchema": {"type": "object"}}]})
    };
    let payload = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result});
    (200, serde_json::to_vec(&payload).unwrap())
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
    server
        .headers
        .insert("Authorization".into(), "Bearer stale".into());
    let cfg = loom::config::Config {
        servers: vec![server],
        ..loom::config::Config::default()
    };
    loom::config::save(&dir.join("loom.json"), &cfg).unwrap();

    let store = loom::store::Store::open(&dir.join("loom.db")).unwrap();
    store
        .added("linear", cfg.servers[0].url.as_deref().unwrap())
        .unwrap();
    store
        .signed_in(
            &dir.join("loom.json"),
            "linear",
            cfg.servers[0].url.as_deref().unwrap(),
            "stale",
            Some("refresh-1"),
            Some("read"),
            1,
            Some(1_700_000_000),
            &token,
            Some("client-1"),
        )
        .unwrap();

    let pool = loom::Pool::start(&loom::config::load(&dir.join("loom.json")).unwrap(), &dir).await;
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
    assert_eq!(
        loom::store::Store::configured_bearer(&saved, "linear").as_deref(),
        Some("good")
    );
    assert!(trace.contains("refresh_token=refresh-1"), "{trace}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A `tools/call` that comes back as an expired token is not sent again.
/// The refresh still happens, so the next caller dials with the new bearer;
/// this one gets the refusal. Sending the call a second time would run a
/// tool that may already have run.
#[tokio::test]
async fn a_rejected_call_is_refreshed_and_not_sent_again() {
    let dir = std::env::temp_dir().join(format!("loom-refresh-call-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var(loom::config::STATE_DIR_ENV, &dir);

    let (mcp, token, seen) = stand_in_call_once();
    let mut server = loom::config::ServerConfig::blank();
    server.name = "linear".into();
    server.url = Some(mcp);
    server
        .headers
        .insert("Authorization".into(), "Bearer stale".into());
    let cfg = loom::config::Config {
        servers: vec![server],
        ..loom::config::Config::default()
    };
    loom::config::save(&dir.join("loom.json"), &cfg).unwrap();

    let store = loom::store::Store::open(&dir.join("loom.db")).unwrap();
    store
        .added("linear", cfg.servers[0].url.as_deref().unwrap())
        .unwrap();
    store
        .signed_in(
            &dir.join("loom.json"),
            "linear",
            cfg.servers[0].url.as_deref().unwrap(),
            "stale",
            Some("refresh-1"),
            Some("read"),
            1,
            None,
            &token,
            Some("client-1"),
        )
        .unwrap();

    let pool = loom::Pool::start(&loom::config::load(&dir.join("loom.json")).unwrap(), &dir).await;
    // The list goes out with `stale` and the stand-in accepts it, which
    // refreshes nothing. The call is the first thing that comes back 401.
    seen.lock().unwrap().clear();

    let outcome = pool.call("linear__issues", serde_json::json!({})).await;
    let trace = seen.lock().unwrap().join("\n");
    let Err(err) = outcome else {
        // The call went out once and came back accepted. That is the bug:
        // the 401 was refreshed and the same call was sent again.
        panic!("the 401 was swallowed and the call succeeded:\n{trace}");
    };
    let calls = trace
        .lines()
        .filter(|l| l.split_whitespace().nth(1) == Some("tools/call"))
        .count();
    assert_eq!(calls, 1, "the call was sent again:\n{trace}");
    assert!(
        err.to_string().contains("401"),
        "the caller did not see the refusal: {err}"
    );
    assert!(
        trace.contains("refresh_token=refresh-1"),
        "the refusal did not refresh the token: {err}\n{trace}"
    );

    let stored = loom::store::Store::open(&dir.join("loom.db")).unwrap();
    let grant = stored.refresh_grant("linear").unwrap().unwrap();
    assert_ne!(
        grant.refresh_token, "refresh-1",
        "the posted refresh token was kept"
    );
    let saved = loom::config::load(&dir.join("loom.json")).unwrap();
    assert_eq!(
        loom::store::Store::configured_bearer(&saved, "linear").as_deref(),
        Some("good"),
        "the refresh did not land"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
