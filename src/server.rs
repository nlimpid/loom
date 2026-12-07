//! The front door: Streamable HTTP MCP, plus a stdio adapter.
//!
//! One process serves every client. Each POST is one JSON-RPC message.
//! When a backend's schema changes, every session that has initialized is
//! sent `notifications/tools/list_changed` on the SSE stream it opened
//! with `GET`, and also as the response body of a POST that is still
//! open. A client that never opens the stream still learns on its next
//! `tools/list`: the pool's cache was dropped, so that list is fresh.
//!
//! `listChanged: true` is advertised at initialize, the same way magpie's
//! Claude bridge does (`internal/claudebridge/mcp.go`), so a client that
//! only refreshes tools when the server says it can still does.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, Mutex};

use crate::auth::LoginFlow;
use crate::login_page;
use crate::pool::{self, Pool, SchemaNotice};
use crate::protocol::{self, Message, RpcError};
use crate::store::Store;

const MAX_BODY: usize = 4 * 1024 * 1024;
const SESSION_HEADER: &str = "mcp-session-id";

struct Session {
    /// Outbound notifications (schema changes) for this session.
    tx: mpsc::Sender<Value>,
    initialized: bool,
}

pub struct Front {
    pool: Arc<Pool>,
    sessions: Mutex<HashMap<String, Session>>,
    next_session: AtomicU64,
    /// The browser login. Absent when the database could not be opened, in
    /// which case `/` says so and `/mcp` still serves.
    login: Option<LoginFlow>,
    store_path: std::path::PathBuf,
    /// The address [`Front::serve`] bound, once it has. The login redirect
    /// uses it so a callback reaches this process and not the port in the
    /// saved config.
    bound: tokio::sync::RwLock<Option<std::net::SocketAddr>>,
}

impl Front {
    pub fn new(pool: Arc<Pool>) -> Arc<Self> {
        let store_path = crate::store::db_path();
        let login = LoginFlow::new().ok();
        let front = Arc::new(Self {
            pool,
            sessions: Mutex::new(HashMap::new()),
            next_session: AtomicU64::new(1),
            login,
            store_path,
            bound: tokio::sync::RwLock::new(None),
        });
        let fanout = front.clone();
        let mut bus = front.pool.subscribe();
        tokio::spawn(async move {
            loop {
                match bus.recv().await {
                    Ok(notice) => fanout.fanout(notice).await,
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("schema bus lagged by {n}; clients will list again");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        front
    }

    async fn fanout(&self, notice: SchemaNotice) {
        let note = json!({
            "jsonrpc": "2.0",
            "method": "notifications/tools/list_changed",
            "params": {"server": notice.server, "fingerprint": notice.fingerprint}
        });
        // A client that opened the event stream (GET) may never have POSTed,
        // and a client that only POSTs has no stream. Either way the notice
        // has to leave: send it to every session that has a reader, and to
        // every session that has initialized. `try_send` failing means that
        // session's buffer is full; it learns on its next tools/list.
        let sessions = self.sessions.lock().await;
        let mut sent = 0;
        for (id, session) in sessions.iter() {
            if session.tx.try_send(note.clone()).is_ok() {
                sent += 1;
            } else {
                tracing::debug!(session = %id, "dropped schema notice; client will see it on the next list");
            }
        }
        if sent == 0 {
            tracing::debug!("schema notice had no session to take it");
        }
    }

    pub async fn serve(self: Arc<Self>, addr: &str) -> anyhow::Result<()> {
        let listener = TcpListener::bind(addr).await?;
        *self.bound.write().await = Some(listener.local_addr()?);
        tracing::info!(%addr, "loom listening");
        loop {
            let (socket, peer) = listener.accept().await?;
            tracing::debug!(%peer, "accepted");
            let front = self.clone();
            tokio::spawn(async move {
                if let Err(e) = front.handle_conn(socket).await {
                    tracing::debug!("connection ended: {e}");
                }
            });
        }
    }

    /// Test entry. The daemon calls [`Front::serve`], which accepts and hands each socket here.
    pub async fn handle_conn_pub(&self, socket: TcpStream) -> anyhow::Result<()> {
        self.handle_conn(socket).await
    }

    async fn handle_conn(&self, mut socket: TcpStream) -> anyhow::Result<()> {
        let (mut reader, mut writer) = socket.split();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 8192];
        use tokio::io::AsyncReadExt;
        loop {
            let n = reader.read(&mut tmp).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.len() > MAX_BODY + 64 * 1024 {
                let _ = write_response(&mut writer, 413, &[], b"body too large").await;
                break;
            }
            let Some(header_end) = find_header_end(&buf) else { continue };
            let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
            let (method, request_target, headers) = parse_request(&head);
            let len = content_length(&headers);
            let total = header_end + 4 + len;
            if buf.len() < total {
                continue;
            }
            let body = buf[header_end + 4..total].to_vec();
            buf.drain(..total);
            self.dispatch(&mut writer, &method, &request_target, &headers, &body).await?;
        }
        Ok(())
    }

    async fn dispatch(
        &self,
        writer: &mut tokio::net::tcp::WriteHalf<'_>,
        method: &str,
        request_target: &str,
        headers: &HashMap<String, String>,
        body: &[u8],
    ) -> anyhow::Result<()> {
        let path = request_target.split('?').next().unwrap_or("/");
        if path != "/mcp" && path != "/mcp/" {
            if path == "/health" {
                return write_response(writer, 200, &[], b"ok").await;
            }
            if method == "GET" {
                return self.login_page(writer, path, &query_of(request_target)).await;
            }
            return write_response(writer, 404, &[], b"loom serves MCP at /mcp\n").await;
        }
        match method {
            "GET" => self.stream(writer, headers).await,
            "POST" => self.post(writer, headers, body).await,
            "DELETE" => {
                if let Some(id) = headers.get(SESSION_HEADER) {
                    self.sessions.lock().await.remove(id);
                }
                write_response(writer, 204, &[], b"").await
            }
            _ => write_response(writer, 405, &[("allow", "GET, POST, DELETE")], b"").await,
        }
    }

    /// Hold the response open as `text/event-stream` and write each schema
    /// notice as an SSE event. This is how a client that advertised nothing
    /// still receives `notifications/tools/list_changed` between calls.
    async fn stream(
        &self,
        writer: &mut tokio::net::tcp::WriteHalf<'_>,
        headers: &HashMap<String, String>,
    ) -> anyhow::Result<()> {
        let id = headers
            .get(SESSION_HEADER)
            .cloned()
            .unwrap_or_else(|| self.new_session().0);
        let (tx, mut rx) = mpsc::channel(32);
        {
            let mut sessions = self.sessions.lock().await;
            let initialized = sessions.get(&id).map(|s| s.initialized).unwrap_or(false);
            sessions.insert(id.clone(), Session { tx, initialized });
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\n{SESSION_HEADER}: {id}\r\nconnection: close\r\n\r\n"
        );
        writer.write_all(head.as_bytes()).await?;
        writer.write_all(b": loom\n\n").await?;
        while let Some(note) = rx.recv().await {
            let data = serde_json::to_string(&note).unwrap_or_default();
            writer.write_all(format!("event: message\ndata: {data}\n\n").as_bytes()).await?;
            writer.flush().await?;
        }
        Ok(())
    }

    async fn post(
        &self,
        writer: &mut tokio::net::tcp::WriteHalf<'_>,
        headers: &HashMap<String, String>,
        body: &[u8],
    ) -> anyhow::Result<()> {
        let (session_id, created) = match headers.get(SESSION_HEADER) {
            Some(id) => (id.clone(), false),
            None => self.new_session(),
        };
        let msg: Message = match serde_json::from_slice(body) {
            Ok(m) => m,
            Err(_) => {
                let payload = protocol::err(Value::Null, RpcError::parse());
                return write_json(writer, 400, &session_id, &payload).await;
            }
        };
        if msg.is_notification() {
            // `notifications/initialized` and `notifications/cancelled`.
            if msg.method.as_deref() == Some("notifications/initialized") {
                self.mark_initialized(&session_id).await;
            }
            return write_response(writer, 202, &[(SESSION_HEADER, session_id.as_str())], b"").await;
        }
        let id = msg.id.clone().unwrap_or(Value::Null);
        let method = msg.method.clone().unwrap_or_default();
        let result = self.handle(&session_id, &method, msg.params.clone()).await;
        let payload = match result {
            Ok(v) => protocol::ok(id, v),
            Err(e) => protocol::err(id, e),
        };
        if created || method == "initialize" {
            self.mark_initialized(&session_id).await;
        }
        write_json(writer, 200, &session_id, &payload).await
    }

    fn new_session(&self) -> (String, bool) {
        let n = self.next_session.fetch_add(1, Ordering::Relaxed);
        (format!("loom-{n}"), true)
    }

    async fn mark_initialized(&self, id: &str) {
        let mut sessions = self.sessions.lock().await;
        if let Some(session) = sessions.get_mut(id) {
            session.initialized = true;
        } else {
            let (tx, mut rx) = mpsc::channel(32);
            // Nobody is reading this session's stream. Drain so fanout's
            // try_send doesn't fill the buffer forever.
            tokio::spawn(async move { while rx.recv().await.is_some() {} });
            sessions.insert(id.to_string(), Session { tx, initialized: true });
        }
    }

    async fn handle(&self, _session: &str, method: &str, params: Option<Value>) -> Result<Value, RpcError> {
        match method {
            "initialize" => {
                let client_version = params
                    .as_ref()
                    .and_then(|p| p.get("protocolVersion"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(protocol::PROTOCOL_VERSION);
                let abouts = self.pool.server_abouts().await;
                Ok(protocol::initialize_result(
                    "loom",
                    env!("CARGO_PKG_VERSION"),
                    &pool::instructions(&abouts),
                    client_version,
                ))
            }
            "ping" => Ok(json!({})),
            "tools/list" => {
                let tools = self.pool.list_all().await;
                let tools: Vec<Value> = tools.iter().map(pool::tool_to_json).collect();
                Ok(json!({"tools": tools}))
            }
            "tools/call" => {
                let params = params.unwrap_or(Value::Null);
                let name = params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| RpcError::invalid_params("name is required"))?;
                let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
                match self.pool.call(name, arguments).await {
                    Ok(result) => Ok(result),
                    Err(e) => Ok(protocol::tool_result_text(&e.to_string(), true)),
                }
            }
            "resources/list" => Ok(json!({"resources": []})),
            "prompts/list" => Ok(json!({"prompts": []})),
            other => Err(RpcError::method_not_found(other)),
        }
    }

    /// `/` is the status, `/login/<name>` opens the consent page, and
    /// `/callback` is where the authorization server sends the browser.
    async fn login_page(
        &self,
        writer: &mut tokio::net::tcp::WriteHalf<'_>,
        path: &str,
        query: &HashMap<String, String>,
    ) -> anyhow::Result<()> {
        let html = self.login_html(path, query).await;
        let bytes = html.into_bytes();
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\nconnection: keep-alive\r\n\r\n",
            bytes.len()
        );
        writer.write_all(head.as_bytes()).await?;
        writer.write_all(&bytes).await?;
        writer.flush().await?;
        Ok(())
    }

    /// The origin a browser can come back to. A portal sets `PUBLIC_URL`,
    /// and a callback has to use it: the loopback address the daemon bound
    /// is not reachable from the browser that opened the page.
    fn public_origin(&self) -> Option<String> {
        let raw = std::env::var("PUBLIC_URL").ok()?;
        let url = reqwest::Url::parse(raw.trim()).ok()?;
        Some(format!("{}://{}", url.scheme(), url.authority()))
    }

    /// Where a browser comes back to. The saved config can name a port the
    /// daemon was not started on (`serve --addr` overrides it), and a
    /// redirect to that port never arrives.
    async fn redirect_host(&self) -> String {
        if let Some(addr) = self.bound.read().await.as_ref() {
            let ip = match addr.ip() {
                std::net::IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_string(),
                other => other.to_string(),
            };
            return format!("{ip}:{}", addr.port());
        }
        listen_host()
    }

    async fn login_html(&self, path: &str, query: &HashMap<String, String>) -> String {
        let store = match Store::open(&self.store_path) {
            Ok(store) => store,
            Err(e) => return login_page::error_page(&format!("the login database could not be opened: {e}")),
        };
        if path == "/" {
            return match store.statuses() {
                Ok(servers) => login_page::status_page(&servers),
                Err(e) => login_page::error_page(&e.to_string()),
            };
        }
        if let Some(name) = path.strip_prefix("/login/") {
            let flow = match &self.login {
                Some(flow) => flow,
                None => return login_page::error_page("login is not available"),
            };
            let redirect = match self.public_origin() {
                Some(origin) => format!("{origin}/callback"),
                None => format!("http://{}/callback", self.redirect_host().await),
            };
            return match flow.begin(&self.store_path, name, &redirect).await {
                Ok(login) => login_page::consent_page(&login.url),
                Err(e) => login_page::error_page(&e.to_string()),
            };
        }
        if path == "/callback" {
            let flow = match &self.login {
                Some(flow) => flow,
                None => return login_page::error_page("login is not available"),
            };
            let code = query.get("code").map(String::as_str).unwrap_or("");
            let state = query.get("state").map(String::as_str).unwrap_or("");
            let error = query.get("error").map(String::as_str);
            return match flow.complete(&self.store_path, code, state, error).await {
                Ok(name) => {
                    let tools = store.status(&name).ok().flatten().and_then(|s| s.tools).unwrap_or(0);
                    login_page::done_page(&name, tools)
                }
                Err(e) => login_page::error_page(&e.to_string()),
            };
        }
        login_page::error_page("loom serves MCP at /mcp")
    }
}

fn query_of(path_and_query: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(query) = path_and_query.split_once('?').map(|(_, q)| q) else {
        return out;
    };
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(decode(k), decode(v));
    }
    out
}

fn decode(s: &str) -> String {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                out.push(u8::from_str_radix(hex, 16).unwrap_or(b'?'));
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The host a browser uses to come back. The daemon may be bound to
/// `0.0.0.0`, which a redirect cannot target, so that becomes loopback.
fn listen_host() -> String {
    let cfg = crate::config::load(&crate::config::config_path()).unwrap_or_default();
    let host = if cfg.host == "0.0.0.0" { "127.0.0.1" } else { &cfg.host };
    format!("{host}:{}", cfg.port)
}

/// Speak MCP on stdin/stdout, one JSON object per line. Used by
/// `loom serve --stdio` so an agent that only spawns a command can still
/// sit in front of the daemon — or, with no daemon, in front of the same
/// pool in-process.
pub async fn serve_stdio(pool: Arc<Pool>) -> anyhow::Result<()> {
    let front = Front::new(pool);
    let session = front.new_session().0;
    front.mark_initialized(&session).await;
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let mut stdout = tokio::io::stdout();
    let mut notes = {
        let sessions = front.sessions.lock().await;
        // Replace the draining receiver with one we actually write.
        drop(sessions);
        let (tx, rx) = mpsc::channel(32);
        front.sessions.lock().await.insert(
            session.clone(),
            Session { tx, initialized: true },
        );
        rx
    };
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { break };
                if line.trim().is_empty() {
                    continue;
                }
                let msg: Message = match serde_json::from_str(&line) {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                if msg.is_notification() {
                    continue;
                }
                let id = msg.id.clone().unwrap_or(Value::Null);
                let method = msg.method.clone().unwrap_or_default();
                let payload = match front.handle(&session, &method, msg.params).await {
                    Ok(v) => protocol::ok(id, v),
                    Err(e) => protocol::err(id, e),
                };
                stdout.write_all(serde_json::to_vec(&payload)?.as_slice()).await?;
                stdout.write_all(b"\n").await?;
                stdout.flush().await?;
            }
            Some(note) = notes.recv() => {
                stdout.write_all(serde_json::to_vec(&note)?.as_slice()).await?;
                stdout.write_all(b"\n").await?;
                stdout.flush().await?;
            }
        }
    }
    Ok(())
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_request(head: &str) -> (String, String, HashMap<String, String>) {
    let mut lines = head.split("\r\n");
    let request = lines.next().unwrap_or("");
    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    // The query stays. `/callback?code=` is how a login finishes, and the
    // caller strips it when it only wants the path.
    let path = parts.next().unwrap_or("/").to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    (method, path, headers)
}

fn content_length(headers: &HashMap<String, String>) -> usize {
    headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0)
}

async fn write_json(
    writer: &mut tokio::net::tcp::WriteHalf<'_>,
    status: u16,
    session: &str,
    payload: &Value,
) -> anyhow::Result<()> {
    let body = serde_json::to_vec(payload)?;
    let head = format!(
        "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{SESSION_HEADER}: {session}\r\nconnection: keep-alive\r\n\r\n",
        body.len()
    );
    writer.write_all(head.as_bytes()).await?;
    writer.write_all(&body).await?;
    writer.flush().await?;
    Ok(())
}

async fn write_response(
    writer: &mut tokio::net::tcp::WriteHalf<'_>,
    status: u16,
    extra: &[(&str, &str)],
    body: &[u8],
) -> anyhow::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {status} OK\r\ncontent-length: {}\r\nconnection: keep-alive\r\n",
        body.len()
    );
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    writer.write_all(head.as_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await?;
    Ok(())
}
