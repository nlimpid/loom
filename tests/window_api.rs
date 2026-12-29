//! The window's control routes, and the token every `/api` route takes.
//!
//! The window lists, adds, enables and removes servers. A request without
//! the daemon token is refused, on these routes and on `/api/call`.

use std::io::Read;
use std::io::Write;
use std::time::Duration;

use serde_json::json;
use serde_json::Value;

fn serve(dir: &std::path::Path) -> (String, String, std::process::Child) {
    let token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    std::fs::write(dir.join("token"), token).unwrap();
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        port
    };
    let bin = env!("CARGO_BIN_EXE_loom");
    let child = std::process::Command::new(bin)
        .args([
            "--home",
            &dir.display().to_string(),
            "serve",
            "--allow-standalone",
            "--addr",
            &format!("127.0.0.1:{port}"),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let addr = format!("127.0.0.1:{port}");
    let up = (0..50).any(|_| {
        if std::net::TcpStream::connect(&addr).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
        false
    });
    assert!(up, "the daemon did not bind {addr}");
    (addr, token.to_string(), child)
}

fn request(
    addr: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&[u8]>,
) -> (u16, Value) {
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok();
    let auth = token
        .map(|t| format!("authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let len = body.map(|b| b.len()).unwrap_or(0);
    let head = format!(
        "{method} {path} HTTP/1.1\r\nhost: {addr}\r\n{auth}content-type: application/json\r\ncontent-length: {len}\r\nconnection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).unwrap();
    if let Some(body) = body {
        stream.write_all(body).unwrap();
    }
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).ok();
    let text = String::from_utf8_lossy(&buf);
    let status: u16 = text
        .split_whitespace()
        .nth(1)
        .unwrap_or("0")
        .parse()
        .unwrap_or(0);
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("");
    (status, serde_json::from_str(body).unwrap_or(json!({})))
}

#[test]
fn the_window_routes_need_the_token_and_edit_the_servers() {
    let dir = std::env::temp_dir().join(format!("loom-window-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (addr, token, mut child) = serve(&dir);

    let (status, _) = request(&addr, "GET", "/api/servers", None, None);
    assert_eq!(status, 401, "an /api route without the token is open");
    let (status, _) = request(&addr, "POST", "/api/call", None, Some(b"{}"));
    assert_eq!(status, 401, "/api/call without the token is open");

    let (status, body) = request(&addr, "GET", "/api/status", Some(&token), None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["running"], true);
    assert_eq!(body["servers"], 0);

    let add = serde_json::to_vec(&json!({
        "name": "docs",
        "command": "python3",
        "args": ["fake.py"],
        "about": "notes"
    }))
    .unwrap();
    let (status, body) = request(&addr, "POST", "/api/servers", Some(&token), Some(&add));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["servers"][0]["name"], "docs");
    assert_eq!(body["servers"][0]["about"], "notes");
    // A header the window sent would be a token. It is not in the answer.
    assert!(body["servers"][0].get("headers").is_none(), "{body}");

    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("loom.json")).unwrap()).unwrap();
    assert_eq!(
        saved["servers"][0]["name"], "docs",
        "the window writes loom.json"
    );

    let off = serde_json::to_vec(&json!({"enabled": false})).unwrap();
    let (status, body) = request(
        &addr,
        "POST",
        "/api/servers/docs/enabled",
        Some(&token),
        Some(&off),
    );
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["servers"][0]["enabled"], false);

    let (status, body) = request(&addr, "DELETE", "/api/servers/docs", Some(&token), None);
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["servers"].as_array().unwrap().len(), 0);

    let (status, body) = request(&addr, "GET", "/api/nope", Some(&token), None);
    assert_eq!(status, 404, "an unknown /api route: {body}");
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The sign-in page lists the servers in loom.json. One the window added
/// has no database row until now, so the page used to leave it out, and
/// one the window removed stayed because its row did.
#[test]
fn a_server_the_window_added_is_on_the_sign_in_page() {
    let dir = std::env::temp_dir().join(format!("loom-window-login-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (addr, token, mut child) = serve(&dir);

    let add = serde_json::to_vec(&json!({
        "name": "viawindow",
        "url": "https://example.test/mcp"
    }))
    .unwrap();
    let (status, body) = request(&addr, "POST", "/api/servers", Some(&token), Some(&add));
    assert_eq!(status, 200, "{body}");

    let (status, page) = sign_in_page(&addr, "/");
    assert_eq!(status, 200, "{page}");
    assert!(
        page.contains("viawindow"),
        "a server the window added is not on the sign-in page: {page}"
    );
    assert!(
        page.contains("https://example.test/mcp"),
        "the page did not name the server's url: {page}"
    );

    let (status, _) = request(
        &addr,
        "DELETE",
        "/api/servers/viawindow",
        Some(&token),
        None,
    );
    assert_eq!(status, 200);
    let (status, page) = sign_in_page(&addr, "/");
    assert_eq!(status, 200, "{page}");
    assert!(
        !page.contains("viawindow"),
        "a server the window removed is still on the sign-in page: {page}"
    );
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
}

fn sign_in_page(addr: &str, path: &str) -> (u16, String) {
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok();
    let head = format!("GET {path} HTTP/1.1\r\nhost: {addr}\r\nconnection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).ok();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .unwrap_or("0")
        .parse()
        .unwrap_or(0);
    (status, text)
}
