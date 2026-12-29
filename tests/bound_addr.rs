//! `loom serve --addr` listens somewhere other than the port in loom.json.
//! `loom call` and `loom mcp` used to read the file, so both pointed at a
//! port nothing had open. The daemon writes the address it bound, and both
//! read that.

use std::io::Read;
use std::io::Write;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    port
}

#[test]
fn the_cli_uses_the_address_the_daemon_bound() {
    let dir = std::env::temp_dir().join(format!("loom-bound-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bin = env!("CARGO_BIN_EXE_loom");

    // The file names a port nothing will open.
    let saved = serde_json::json!({"host": "127.0.0.1", "port": 1, "servers": []});
    std::fs::write(dir.join("loom.json"), serde_json::to_vec(&saved).unwrap()).unwrap();

    let port = free_port();
    let mut child = Command::new(bin)
        .args([
            "--home",
            &dir.display().to_string(),
            "serve",
            "--allow-standalone",
            "--addr",
            &format!("127.0.0.1:{port}"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let up = (0..50).any(|_| {
        if std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
        false
    });
    assert!(up, "the daemon did not bind");

    let written = std::fs::read_to_string(dir.join("listen")).unwrap();
    assert_eq!(written.trim(), format!("127.0.0.1:{port}"));

    let mcp = Command::new(bin)
        .args([
            "--home",
            &dir.display().to_string(),
            "mcp",
            "--format",
            "url",
        ])
        .output()
        .unwrap();
    let printed = String::from_utf8_lossy(&mcp.stdout);
    assert!(
        printed.contains(&format!("127.0.0.1:{port}/mcp")),
        "mcp printed the port in the file, not the one the daemon bound: {printed}"
    );
    assert!(!printed.contains(":1/"), "{printed}");

    // The call reaches the daemon. A wrong port is a connection error, exit 3.
    let call = Command::new(bin)
        .args(["--home", &dir.display().to_string(), "call", "nope", "nope"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&call.stderr);
    assert_ne!(
        call.status.code(),
        Some(3),
        "the call did not reach the daemon: {err}"
    );
    assert!(
        err.contains("no server"),
        "the daemon did not answer the call: {err}"
    );

    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unspecified_host_is_recorded_as_loopback() {
    let dir = std::env::temp_dir().join(format!("loom-bound-lan-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bin = env!("CARGO_BIN_EXE_loom");
    let port = free_port();
    let mut child = Command::new(bin)
        .args([
            "--home",
            &dir.display().to_string(),
            "serve",
            "--allow-standalone",
            "--addr",
            &format!("0.0.0.0:{port}"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let up = (0..50).any(|_| {
        if std::net::TcpStream::connect(format!("127.0.0.1:{port}")).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
        false
    });
    assert!(up, "the daemon did not bind");
    let written = std::fs::read_to_string(dir.join("listen")).unwrap();
    assert_eq!(
        written.trim(),
        format!("127.0.0.1:{port}"),
        "an unspecified host was recorded as itself: {written}"
    );
    // The recorded address is one a client can open.
    let mut stream = std::net::TcpStream::connect(written.trim()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok();
    stream
        .write_all(b"GET /health HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
        .unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).ok();
    assert!(
        String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 200"),
        "the recorded address did not answer"
    );
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}
