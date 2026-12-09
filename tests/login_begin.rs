//! `/login/<name>` after `loom server add-url`.
//!
//! `add-url` leaves a row whose `client_id` is NULL. Reading that column as
//! a string is what stopped the browser step: the page came back as the
//! database error instead of the consent address. This stands in for the
//! authorization server and drives the page the button opens.

use std::io::Read;
use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use loom::config::ServerConfig;
use loom::store::Store;

/// The authorization server `begin` talks to: resource metadata, server
/// metadata, and the registration endpoint. Each answer is one request.
fn auth_server() -> String {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let recorded = hits.clone();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(8) {
            let Ok(mut stream) = stream else { continue };
            stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]);
            let path = head.split_whitespace().nth(1).unwrap_or("/");
            recorded.lock().unwrap().push(path.to_string());
            let origin = format!("http://{addr}");
            let body = if path.contains("oauth-protected-resource") {
                format!(r#"{{"authorization_servers":["{origin}"],"scopes_supported":["read"]}}"#)
            } else if path.contains("oauth-authorization-server") {
                format!(
                    r#"{{"authorization_endpoint":"{origin}/authorize","token_endpoint":"{origin}/token","registration_endpoint":"{origin}/register"}}"#
                )
            } else if path.contains("/register") {
                r#"{"client_id":"client-1"}"#.to_string()
            } else {
                r#"{"error":"not found"}"#.to_string()
            };
            let bytes = body.into_bytes();
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                bytes.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.write_all(&bytes);
        }
    });
    format!("http://{addr}")
}

fn get(addr: &str, path: &str) -> (u16, String) {
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).unwrap();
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

#[tokio::test]
async fn a_server_added_without_a_client_can_start_the_browser_step() {
    let dir = std::env::temp_dir().join(format!("loom-login-begin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var(loom::config::STATE_DIR_ENV, &dir);
    std::env::remove_var("PUBLIC_URL");

    let origin = auth_server();
    let mcp = format!("{origin}/mcp");
    let mut server = ServerConfig::blank();
    server.name = "linear".into();
    server.url = Some(mcp.clone());
    let cfg = loom::config::Config {
        servers: vec![server],
        ..loom::config::Config::default()
    };
    loom::config::save(&dir.join("loom.json"), &cfg).unwrap();
    // The row `loom server add-url` writes: present, and no client yet.
    Store::open(&dir.join("loom.db"))
        .unwrap()
        .added("linear", &mcp)
        .unwrap();

    let pool = loom::Pool::start(&cfg, &dir).await;
    let front = loom::server::Front::local(pool, "t".repeat(64));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for _ in 0..4 {
            let Ok((socket, _)) = listener.accept() else {
                break;
            };
            socket.set_nonblocking(true).ok();
            let socket = rt
                .block_on(async { tokio::net::TcpStream::from_std(socket) })
                .expect("from_std");
            rt.block_on(front.handle_conn_pub(socket)).ok();
        }
    });

    let (status, page) = get(&addr, "/login/linear");
    assert_eq!(status, 200, "{page}");
    assert!(
        !page.contains("Invalid column type"),
        "the NULL client_id stopped the login: {page}"
    );
    assert!(
        page.contains("/authorize"),
        "the consent address was not on the page: {page}"
    );
    assert!(
        page.contains("client_id=client-1"),
        "the registered client was not in the consent address: {page}"
    );
    assert!(
        page.contains("redirect_uri="),
        "the consent address named no redirect: {page}"
    );

    let stored = Store::open(&dir.join("loom.db")).unwrap();
    let (client_id, redirect) = stored
        .client("linear")
        .unwrap()
        .expect("a registered client");
    assert_eq!(client_id, "client-1");
    let redirect = redirect.expect("the redirect the client was registered with");
    assert!(
        redirect.ends_with("/callback"),
        "the stored redirect is not the callback: {redirect}"
    );
    // The page escapes the address, so the redirect's `:` and `/` are
    // percent-encoded inside `redirect_uri`.
    let encoded = redirect.replace(':', "%3A").replace('/', "%2F");
    assert!(
        page.contains(&encoded),
        "the consent address was not registered for {redirect}: {page}"
    );
    assert_eq!(stored.status("linear").unwrap().unwrap().auth, "pending");

    let _ = std::fs::remove_dir_all(&dir);
}
