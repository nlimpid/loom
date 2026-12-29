//! A client that never sends `mcp-session-id` used to leave a session, and
//! its drain task, for as long as the daemon ran. A session that has been
//! quiet is dropped, and the next request gets a new one. A session that
//! keeps listing or calling is not quiet: its clock moves on those too.

use std::io::Read;
use std::io::Write;
use std::time::Duration;

use serde_json::json;

fn post(addr: &str, session: Option<&str>) -> (u16, Option<String>) {
    post_body(
        addr,
        session,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
}

/// A request that is not `initialize` and not a notification. Those two are
/// the only ones that used to move the session clock.
fn post_call(addr: &str, session: Option<&str>) -> (u16, Option<String>) {
    post_body(
        addr,
        session,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    )
}

fn post_body(addr: &str, session: Option<&str>, body: &serde_json::Value) -> (u16, Option<String>) {
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok();
    let sid = session
        .map(|s| format!("mcp-session-id: {s}\r\n"))
        .unwrap_or_default();
    let body = serde_json::to_vec(body).unwrap();
    let head = format!(
        "POST /mcp HTTP/1.1\r\nhost: {addr}\r\n{sid}content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(&body).unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).ok();
    let text = String::from_utf8_lossy(&buf);
    let status = text
        .split_whitespace()
        .nth(1)
        .unwrap_or("0")
        .parse()
        .unwrap_or(0);
    let sid = text.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.eq_ignore_ascii_case("mcp-session-id")
            .then(|| v.trim().to_string())
    });
    (status, sid)
}

#[test]
fn a_session_that_goes_quiet_is_dropped() {
    let dir = std::env::temp_dir().join(format!("loom-session-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        port
    };
    let bin = env!("CARGO_BIN_EXE_loom");
    let mut child = std::process::Command::new(bin)
        .args([
            "--home",
            &dir.display().to_string(),
            "serve",
            "--allow-standalone",
            "--addr",
            &format!("127.0.0.1:{port}"),
        ])
        .env("LOOM_SESSION_TTL_SECS", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let addr = format!("127.0.0.1:{port}");
    assert!(
        (0..50).any(|_| std::net::TcpStream::connect(&addr).is_ok() || {
            std::thread::sleep(Duration::from_millis(50));
            false
        })
    );

    let (status, first) = post(&addr, None);
    assert_eq!(status, 202, "the daemon did not answer");
    let first = first.expect("a new session id");
    let (status, again) = post(&addr, Some(&first));
    assert_eq!(status, 202);
    assert_eq!(
        again.as_deref(),
        Some(first.as_str()),
        "a live session keeps its id"
    );

    std::thread::sleep(Duration::from_millis(1500));
    let (_, after) = post(&addr, None);
    assert_ne!(
        after.as_deref(),
        Some(first.as_str()),
        "a quiet session was kept and reused"
    );
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The response echoes the session id the client sent, so the header cannot
/// say whether the session was kept. This posts straight at a `Front` and
/// reads the map the sweep edits.
#[tokio::test]
async fn a_session_that_keeps_calling_is_not_swept() {
    let dir = std::env::temp_dir().join(format!("loom-session-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("LOOM_SESSION_TTL_SECS", "1");
    std::env::set_var(loom::config::STATE_DIR_ENV, &dir);

    let pool = loom::Pool::start(&loom::config::Config::default(), &dir).await;
    let front = loom::server::Front::new(pool);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let served = front.clone();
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
            rt.block_on(served.handle_conn_pub(socket)).ok();
        }
    });

    let (status, first) = post(&addr, None);
    assert_eq!(status, 202, "the daemon did not answer");
    let first = first.expect("a new session id");

    // Longer than the TTL, and every request in it is a tools/list. A clock
    // that only moves on initialize sweeps this session halfway through,
    // and the next list is what runs the sweep.
    for _ in 0..4 {
        std::thread::sleep(Duration::from_millis(400));
        let (status, _) = post_call(&addr, Some(&first));
        assert_eq!(status, 200, "a tools/list on a live session failed");
        assert!(
            loom::server::session_live(&front, &first).await,
            "a session that kept calling was swept"
        );
    }

    std::thread::sleep(Duration::from_millis(1500));
    let _ = post(&addr, None);
    assert!(
        !loom::server::session_live(&front, &first).await,
        "a session that then went quiet was kept"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
