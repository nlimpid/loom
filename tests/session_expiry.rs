//! A client that never sends `mcp-session-id` used to leave a session, and
//! its drain task, for as long as the daemon ran. A session that has been
//! quiet is dropped, and the next request gets a new one.

use std::io::{Read, Write};
use std::time::Duration;

use serde_json::json;

fn post(addr: &str, session: Option<&str>) -> (u16, Option<String>) {
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok();
    let sid = session
        .map(|s| format!("mcp-session-id: {s}\r\n"))
        .unwrap_or_default();
    let body =
        serde_json::to_vec(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .unwrap();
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
