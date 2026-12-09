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
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use serde_json::json;
use serde_json::Value;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio::sync::Mutex;

use crate::auth::LoginFlow;
use crate::config;
use crate::control;
use crate::login_page;
use crate::pool::Pool;
use crate::pool::SchemaNotice;
use crate::pool::{self};
use crate::protocol::Message;
use crate::protocol::RpcError;
use crate::protocol::{self};
use crate::store::ServerStatus;
use crate::store::Store;
use crate::store::{self};

const MAX_BODY: usize = 4 * 1024 * 1024;
const SESSION_HEADER: &str = "mcp-session-id";
const PAGE_COOKIE: &str = "loom_token";

/// What a browser on this machine may send to `/api`. The window runs
/// here; a page from anywhere else is refused by the bind address, and
/// the token is still required.
const API_CORS: &[(&str, &str)] = &[
    ("access-control-allow-origin", "*"),
    ("access-control-allow-methods", "GET, POST, DELETE, OPTIONS"),
    (
        "access-control-allow-headers",
        "content-type, authorization",
    ),
    ("connection", "close"),
];

struct Session {
    /// Outbound notifications (schema changes) for this session.
    tx: mpsc::Sender<Value>,
    initialized: bool,
    /// The last request that used this session. A `tools/list` or
    /// `tools/call` counts: a client that is still calling is not quiet,
    /// and dropping it mid-use is what a TTL that only moves on
    /// `initialize` did. A session that only POSTed has a drain task, and
    /// nothing else removes it, so one that has been quiet is dropped.
    seen: Instant,
}

/// How long a session that has not been used is kept. A client that is
/// still there sends again and gets a new one. `LOOM_SESSION_TTL_SECS`
/// overrides it, so a test can watch one expire.
fn session_ttl() -> Duration {
    let secs = std::env::var("LOOM_SESSION_TTL_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30 * 60);
    Duration::from_secs(secs.max(1))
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
    /// The daemon's token. The sign-in pages require it when `PUBLIC_URL`
    /// is set; without it they refuse every request there.
    token: Option<String>,
    /// The daemon listens beyond loopback (`serve --lan`). `/mcp` then
    /// requires `Authorization: Bearer <token>`, and the Host check is off
    /// because LAN clients name the machine by its own address.
    lan: bool,
}

/// Whether `id` is still a session. A response header carrying the id the
/// client sent does not say this: the id is echoed either way. A free
/// function because a method on [`Front`] is hidden behind `Arc`.
pub async fn session_live(front: &Front, id: &str) -> bool {
    front.sessions.lock().await.contains_key(id)
}

impl Front {
    /// A loopback daemon. `/mcp` is open to local clients, and [`guard`]
    /// keeps browsers and rebound hostnames out.
    pub fn new(pool: Arc<Pool>) -> Arc<Self> {
        Self::build(pool, None, false)
    }

    /// A loopback daemon that knows its token, so the sign-in pages can
    /// be opened through `PUBLIC_URL` with it.
    pub fn local(pool: Arc<Pool>, token: String) -> Arc<Self> {
        Self::build(pool, Some(token), false)
    }

    /// A daemon reachable from the network: every `/mcp` request carries the token.
    pub fn lan(pool: Arc<Pool>, token: String) -> Arc<Self> {
        Self::build(pool, Some(token), true)
    }

    fn build(pool: Arc<Pool>, token: Option<String>, lan: bool) -> Arc<Self> {
        let store_path = store::db_path();
        let login = LoginFlow::new().ok();
        let front = Arc::new(Self {
            pool,
            sessions: Mutex::new(HashMap::new()),
            next_session: AtomicU64::new(1),
            login,
            store_path,
            bound: tokio::sync::RwLock::new(None),
            token,
            lan,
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
        let bound = listener.local_addr()?;
        *self.bound.write().await = Some(bound);
        // The CLI and the window read this. `loom.json` names the address
        // the daemon was configured with, which `--addr` and `--lan` override.
        if let Err(e) = config::write_bound_addr(bound) {
            tracing::warn!("could not record the bound address: {e}");
        }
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
        let local = socket.local_addr()?;
        let peer = socket.peer_addr()?;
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
            // The limit is the body. Headers sit in front of it, and a
            // request whose body is within the limit must not be refused
            // because its headers pushed the buffer over.
            if content_length(&headers_so_far(&buf)) > MAX_BODY {
                let _ = write_response(&mut writer, 413, &[], b"body too large").await;
                break;
            }
            let Some(header_end) = find_header_end(&buf) else {
                continue;
            };
            let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
            let (method, request_target, headers) = parse_request(&head);
            let len = content_length(&headers);
            let total = header_end + 4 + len;
            if buf.len() < total {
                continue;
            }
            let body = buf[header_end + 4..total].to_vec();
            buf.drain(..total);
            self.dispatch(
                &mut writer,
                local,
                peer.ip(),
                &method,
                &request_target,
                &headers,
                &body,
            )
            .await?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch(
        &self,
        writer: &mut tokio::net::tcp::WriteHalf<'_>,
        local: std::net::SocketAddr,
        peer: std::net::IpAddr,
        method: &str,
        request_target: &str,
        headers: &HashMap<String, String>,
        body: &[u8],
    ) -> anyhow::Result<()> {
        let path = request_target.split('?').next().unwrap_or("/");
        // Every `/api` route takes the daemon token, the same way `/api/call`
        // does. A page in a browser can reach 127.0.0.1, and these routes
        // read and write the servers.
        if path.starts_with("/api/") {
            return self.api(writer, method, path, headers, body).await;
        }
        if path == "/mcp" || path == "/mcp/" {
            let public = public_origin();
            let token = if self.lan {
                self.token.as_deref()
            } else {
                None
            };
            if let Err(status) = guard(method, headers, local.port(), token, public.as_deref()) {
                let extra: &[(&str, &str)] = if status == 401 {
                    &[("www-authenticate", "Bearer")]
                } else {
                    &[]
                };
                return write_response(writer, status, extra, refusal(status).as_bytes()).await;
            }
        } else {
            if path == "/health" {
                return write_response(writer, 200, &[], b"ok").await;
            }
            if method == "GET" {
                let query = query_of(request_target);
                // `/callback` stays open: it only finishes a flow whose
                // random state and PKCE verifier this daemon handed out.
                if path != "/callback" {
                    let public = public_origin();
                    match page_guard(
                        peer,
                        headers,
                        &query,
                        self.token.as_deref(),
                        public.as_deref(),
                    ) {
                        Err(status) => {
                            return write_response(
                                writer,
                                status,
                                &[],
                                page_refusal(status).as_bytes(),
                            )
                            .await;
                        }
                        // The token came in the address. Keep it in a cookie
                        // and send the browser to the same page without it,
                        // so it is not left in history or in later links.
                        Ok(true) => {
                            let secure =
                                if public.as_deref().is_some_and(|o| o.starts_with("https:")) {
                                    "; Secure"
                                } else {
                                    ""
                                };
                            let cookie = format!(
                                "{PAGE_COOKIE}={}; Path=/; HttpOnly; SameSite=Strict{secure}",
                                self.token.as_deref().unwrap_or("")
                            );
                            return write_response(
                                writer,
                                303,
                                &[("location", path), ("set-cookie", &cookie)],
                                b"",
                            )
                            .await;
                        }
                        Ok(false) => {}
                    }
                }
                return self.login_page(writer, path, &query).await;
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

    /// Every `/api` route. The token is checked once, the same way
    /// `/api/call` was, and then the path decides. A route the window does
    /// not call is a 404, not an open one.
    async fn api(
        &self,
        writer: &mut tokio::net::tcp::WriteHalf<'_>,
        method: &str,
        path: &str,
        headers: &HashMap<String, String>,
        body: &[u8],
    ) -> anyhow::Result<()> {
        if method == "OPTIONS" {
            return write_response(writer, 204, API_CORS, b"").await;
        }
        let sent = headers
            .get("authorization")
            .and_then(|a| a.strip_prefix("Bearer "))
            .map(str::trim);
        if !matches!((sent, self.token.as_deref()), (Some(sent), Some(token)) if same_secret(sent.as_bytes(), token.as_bytes()))
        {
            let payload = json!({"error": format!("missing or wrong token; the daemon's token is in {}", config::token_path().display())});
            return write_json_api(writer, 401, &payload).await;
        }
        let (status, payload) = if path == "/api/call" {
            if method != "POST" {
                (405, json!({"error": "POST /api/call"}))
            } else {
                control::call(&self.pool, body).await
            }
        } else {
            control::window(&self.pool, method, path, body).await
        };
        write_json_api(writer, status, &payload).await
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
            sessions.insert(
                id.clone(),
                Session {
                    tx,
                    initialized,
                    seen: Instant::now(),
                },
            );
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\n{SESSION_HEADER}: {id}\r\nconnection: close\r\n\r\n"
        );
        writer.write_all(head.as_bytes()).await?;
        writer.write_all(b": loom\n\n").await?;
        while let Some(note) = rx.recv().await {
            let data = serde_json::to_string(&note).unwrap_or_default();
            writer
                .write_all(format!("event: message\ndata: {data}\n\n").as_bytes())
                .await?;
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
        self.sweep_sessions().await;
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
            return write_response(writer, 202, &[(SESSION_HEADER, session_id.as_str())], b"")
                .await;
        }
        let id = msg.id.clone().unwrap_or(Value::Null);
        let method = msg.method.clone().unwrap_or_default();
        // Any request on this session is use. `initialize` and
        // `notifications/initialized` already move the clock through
        // `mark_initialized`; a list or a call has to as well, or an
        // active session expires at the same TTL as one that went quiet.
        self.touch_session(&session_id).await;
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

    /// Drop sessions that have not been used within [`session_ttl`]. A
    /// client that comes back without one is given a new session, which is
    /// what a POST without `mcp-session-id` already does.
    async fn sweep_sessions(&self) {
        let mut sessions = self.sessions.lock().await;
        let now = Instant::now();
        let ttl = session_ttl();
        sessions.retain(|_, session| now.duration_since(session.seen) < ttl);
    }

    fn new_session(&self) -> (String, bool) {
        let n = self.next_session.fetch_add(1, Ordering::Relaxed);
        (format!("loom-{n}"), true)
    }

    /// Move the session's clock. A session the sweep already dropped is
    /// left dropped: the response still carries the id the client sent,
    /// and its next request without one is a new session.
    async fn touch_session(&self, id: &str) {
        let mut sessions = self.sessions.lock().await;
        if let Some(session) = sessions.get_mut(id) {
            session.seen = Instant::now();
        }
    }

    async fn mark_initialized(&self, id: &str) {
        let mut sessions = self.sessions.lock().await;
        if let Some(session) = sessions.get_mut(id) {
            session.initialized = true;
            session.seen = Instant::now();
        } else {
            let (tx, mut rx) = mpsc::channel(32);
            // Nobody is reading this session's stream. Drain so fanout's
            // try_send doesn't fill the buffer forever.
            tokio::spawn(async move { while rx.recv().await.is_some() {} });
            sessions.insert(
                id.to_string(),
                Session {
                    tx,
                    initialized: true,
                    seen: Instant::now(),
                },
            );
        }
    }

    async fn handle(
        &self,
        _session: &str,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, RpcError> {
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
            Err(e) => {
                return login_page::error_page(&format!(
                    "the login database could not be opened: {e}"
                ))
            }
        };
        if path == "/" {
            // The page lists the servers in loom.json. The database is the
            // login state of each, not a second list: a server the window
            // added has no row yet, and one that was removed must not stay
            // on the page because its row does.
            let cfg = match config::load(self.pool.config_path()) {
                Ok(cfg) => cfg,
                Err(e) => return login_page::error_page(&e.to_string()),
            };
            let mut rows = Vec::new();
            for server in cfg.servers.iter().filter(|s| s.url.is_some()) {
                let mut row = store
                    .status(&server.name)
                    .ok()
                    .flatten()
                    .unwrap_or(ServerStatus {
                        name: server.name.clone(),
                        url: String::new(),
                        auth: "needed".into(),
                        scope: None,
                        tools: None,
                        error: None,
                        signed_in_at: None,
                        expires_at: None,
                    });
                row.name = server.name.clone();
                row.url = server.url.clone().unwrap_or_default();
                rows.push(row);
            }
            return login_page::status_page(&rows);
        }
        if let Some(name) = path.strip_prefix("/login/") {
            let flow = match &self.login {
                Some(flow) => flow,
                None => return login_page::error_page("login is not available"),
            };
            let redirect = match public_origin() {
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
                    let tools = store
                        .status(&name)
                        .ok()
                        .flatten()
                        .and_then(|s| s.tools)
                        .unwrap_or(0);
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

/// Who may talk to `/mcp`. A `tools/call` can run anything a backend can,
/// so a web page must not be able to send one:
///
/// - an `Origin` that is not loopback (or the `PUBLIC_URL` origin) is a browser on someone else's
///   page: 403, as the MCP transport requires;
/// - a `Host` that is not this port on loopback is a rebound DNS name: 403. Off with `--lan`, where
///   clients use the machine's own address;
/// - with `--lan`, a request without `Authorization: Bearer <token>`: 401;
/// - a POST that is not `application/json` is a form or `text/plain` post, which a browser sends
///   cross-site without asking: 415.
fn guard(
    method: &str,
    headers: &HashMap<String, String>,
    port: u16,
    token: Option<&str>,
    public_origin: Option<&str>,
) -> Result<(), u16> {
    if let Some(origin) = headers.get("origin") {
        if !is_loopback_origin(origin) && Some(origin.as_str()) != public_origin {
            return Err(403);
        }
    }
    if token.is_none() {
        if let Some(host) = headers.get("host") {
            let host = host.to_ascii_lowercase();
            let loopback = ["127.0.0.1", "localhost", "[::1]"]
                .iter()
                .any(|name| host == format!("{name}:{port}"));
            let public = public_origin
                .and_then(|o| o.split_once("://"))
                .map(|(_, authority)| authority);
            if !loopback && Some(host.as_str()) != public {
                return Err(403);
            }
        }
    }
    if let Some(token) = token {
        let sent = headers
            .get("authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or("");
        if !same_secret(sent.trim().as_bytes(), token.as_bytes()) {
            return Err(401);
        }
    }
    if method == "POST" {
        let media = headers
            .get("content-type")
            .map(|v| {
                v.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
            })
            .unwrap_or_default();
        if media != "application/json" {
            return Err(415);
        }
    }
    Ok(())
}

/// Who may open the sign-in pages (`/`, `/login/<name>`). Starting a
/// login is not harmless: someone who can, consents with their own account
/// and the daemon stores their token, so the user's agent writes into the
/// wrong account.
///
/// - Without `PUBLIC_URL`, only a loopback peer: 403 otherwise.
/// - With `PUBLIC_URL` the portal forwards from loopback, so the peer says nothing; the token is
///   required, as `?token=` or the cookie that sets: 401.
///
/// `Ok(true)` means the token came in the query and should become a cookie.
fn page_guard(
    peer: std::net::IpAddr,
    headers: &HashMap<String, String>,
    query: &HashMap<String, String>,
    token: Option<&str>,
    public_origin: Option<&str>,
) -> Result<bool, u16> {
    if public_origin.is_none() {
        let loopback = match peer {
            std::net::IpAddr::V4(ip) => ip.is_loopback(),
            std::net::IpAddr::V6(ip) => ip
                .to_ipv4_mapped()
                .map_or(ip.is_loopback(), |v4| v4.is_loopback()),
        };
        return if loopback { Ok(false) } else { Err(403) };
    }
    let Some(token) = token else { return Err(401) };
    if query
        .get("token")
        .is_some_and(|t| same_secret(t.as_bytes(), token.as_bytes()))
    {
        return Ok(true);
    }
    let cookie = headers
        .get("cookie")
        .into_iter()
        .flat_map(|c| c.split(';'))
        .filter_map(|pair| pair.trim().strip_prefix(PAGE_COOKIE)?.strip_prefix('='))
        .any(|t| same_secret(t.as_bytes(), token.as_bytes()));
    if cookie {
        Ok(false)
    } else {
        Err(401)
    }
}

fn page_refusal(status: u16) -> &'static str {
    match status {
        401 => "loom: open the address `loom server add-url` or `loom status` printed; it carries the token\n",
        _ => "loom: the sign-in page answers this machine only\n",
    }
}

fn is_loopback_origin(origin: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(origin) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
}

/// Compare without stopping at the first differing byte. The length is
/// not secret: every token is 64 hex characters.
fn same_secret(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn refusal(status: u16) -> &'static str {
    match status {
        401 => "loom: this daemon listens beyond loopback; send Authorization: Bearer <token> (loom mcp --lan prints it)\n",
        403 => "loom: /mcp answers local clients only; the Origin or Host header named another site\n",
        415 => "loom: POST /mcp takes Content-Type: application/json\n",
        _ => "loom: refused\n",
    }
}

/// The origin a browser can come back to. A portal sets `PUBLIC_URL`,
/// and a callback has to use it: the loopback address the daemon bound
/// is not reachable from the browser that opened the page.
pub fn public_origin() -> Option<String> {
    let raw = std::env::var("PUBLIC_URL").ok()?;
    let url = reqwest::Url::parse(raw.trim()).ok()?;
    Some(format!("{}://{}", url.scheme(), url.authority()))
}

/// The host a browser uses to come back. The daemon may be bound to
/// `0.0.0.0`, which a redirect cannot target, so that becomes loopback.
fn listen_host() -> String {
    let cfg = config::load(&config::config_path()).unwrap_or_default();
    let host = if cfg.host == "0.0.0.0" {
        "127.0.0.1"
    } else {
        &cfg.host
    };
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
            Session {
                tx,
                initialized: true,
                seen: Instant::now(),
            },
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
                front.touch_session(&session).await;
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

/// The headers read so far, which is the whole request until the blank
/// line and the lines before it after that. Used to refuse a body over
/// the limit before the rest of it is read.
fn headers_so_far(buf: &[u8]) -> HashMap<String, String> {
    let head = match find_header_end(buf) {
        Some(end) => &buf[..end],
        None => buf,
    };
    let text = String::from_utf8_lossy(head);
    let mut headers = HashMap::new();
    for line in text.split("\r\n").skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    headers
}

fn content_length(headers: &HashMap<String, String>) -> usize {
    headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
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

async fn write_json_api(
    writer: &mut tokio::net::tcp::WriteHalf<'_>,
    status: u16,
    payload: &Value,
) -> anyhow::Result<()> {
    let body = serde_json::to_vec(payload)?;
    let mut extra = vec![("content-type", "application/json")];
    extra.extend_from_slice(API_CORS);
    write_response(writer, status, &extra, &body).await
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_public_url_only_this_machine_opens_the_sign_in_page() {
        let none = HashMap::new();
        let allowed = |peer: &str| page_guard(peer.parse().unwrap(), &none, &none, Some("t"), None);
        assert_eq!(allowed("127.0.0.1"), Ok(false));
        assert_eq!(allowed("::1"), Ok(false));
        // A daemon bound to `[::]` sees IPv4 loopback in this form.
        assert_eq!(allowed("::ffff:127.0.0.1"), Ok(false));
        assert_eq!(allowed("192.168.1.20"), Err(403));
        assert_eq!(allowed("::ffff:192.168.1.20"), Err(403));
        // The token does not open the page to the LAN.
        let query = HashMap::from([("token".to_string(), "t".to_string())]);
        assert_eq!(
            page_guard(
                "192.168.1.20".parse().unwrap(),
                &none,
                &query,
                Some("t"),
                None
            ),
            Err(403)
        );
    }
}
