//! Who may open the sign-in pages. Starting a login is the attack: someone
//! who can, consents with their own account, and the daemon then sends the
//! user's calls with that account's token. Its own test binary, because it
//! sets `PUBLIC_URL` and `LOOM_HOME` for the whole process.

use std::io::Read;
use std::io::Write;
use std::net::TcpStream;
use std::time::Duration;

/// GET `target` with these extra headers; the status and the raw head.
fn get(addr: &str, target: &str, headers: &[(&str, &str)]) -> (u16, String) {
    let mut req = format!("GET {target} HTTP/1.1\r\nHost: {addr}\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("Connection: close\r\n\r\n");
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(req.as_bytes()).unwrap();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut tmp).unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let head = String::from_utf8_lossy(&buf)
        .split("\r\n\r\n")
        .next()
        .unwrap_or("")
        .to_string();
    let status = head
        .split_whitespace()
        .nth(1)
        .unwrap_or("0")
        .parse()
        .unwrap_or(0);
    (status, head)
}

#[tokio::test]
async fn the_sign_in_pages_need_the_token_behind_a_public_url() {
    let dir = std::env::temp_dir().join(format!("loom-sign-in-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var(loom::config::STATE_DIR_ENV, &dir);
    std::env::remove_var("PUBLIC_URL");

    let token = "c".repeat(64);
    let pool = loom::Pool::start(&loom::config::Config::default(), &dir).await;
    let front = loom::server::Front::local(pool, token.clone());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for _ in 0..16 {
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

    // No public URL: this machine opens the page without the token.
    assert_eq!(get(&addr, "/", &[]).0, 200);

    std::env::set_var("PUBLIC_URL", "https://portal.example/");
    // The portal forwards from loopback, so being local proves nothing.
    assert_eq!(get(&addr, "/", &[]).0, 401);
    assert_eq!(get(&addr, "/login/linear", &[]).0, 401);
    let wrong = format!("/?token={}d", "c".repeat(63));
    assert_eq!(get(&addr, &wrong, &[]).0, 401);
    let wrong_cookie = format!("loom_token={}", "d".repeat(64));
    assert_eq!(get(&addr, "/", &[("Cookie", wrong_cookie.as_str())]).0, 401);

    // The address `loom server add-url` prints: the token moves into a
    // cookie and the browser goes back to the page without it.
    let (status, head) = get(&addr, &format!("/login/linear?token={token}"), &[]);
    assert_eq!(status, 303, "{head}");
    let head = head.to_ascii_lowercase();
    assert!(head.contains("\r\nlocation: /login/linear\r\n"), "{head}");
    assert!(
        head.contains(&format!("set-cookie: loom_token={token};")),
        "{head}"
    );
    assert!(
        head.contains("httponly") && head.contains("secure"),
        "{head}"
    );

    let cookie = format!("theme=dark; loom_token={token}");
    assert_eq!(get(&addr, "/", &[("Cookie", cookie.as_str())]).0, 200);

    // The callback carries no token: it finishes only a flow this daemon began.
    assert_eq!(get(&addr, "/callback?code=x&state=y", &[]).0, 200);

    std::env::remove_var("PUBLIC_URL");
    let _ = std::fs::remove_dir_all(&dir);
}
