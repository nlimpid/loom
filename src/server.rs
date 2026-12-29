//! The front door: dual-era Streamable HTTP MCP (`/mcp`), stdio adapter,
//! browser OAuth sign-in pages, and the token-gated `/api/*` control API.
//!
//! Speaks both stateful (`2024-11-05` .. `2025-11-25`) and stateless
//! (`2026-07-28`: `server/discover`, `MCP-Protocol-Version`, `Mcp-Method`,
//! `Mcp-Name`, `_meta` version negotiation) Streamable HTTP. Schema change
//! notices are assigned monotonic SSE event IDs and kept in a bounded ring
//! buffer so reconnecting clients resume via `Last-Event-ID`.

use std::collections::HashMap;
use std::collections::VecDeque;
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
use tokio::sync::oneshot;
use tokio::sync::Mutex;
use tokio::sync::OnceCell;

use crate::audit::NewTrace;
use crate::auth::LoginFlow;
use crate::commands::Match;
use crate::commands::{self};
use crate::config;
use crate::config::CatalogMode;
use crate::control;
use crate::enhance;
use crate::login_page;
use crate::names;
use crate::pool::CallOptions;
use crate::pool::DetailedTool;
use crate::pool::Need;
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
const PROTOCOL_VERSION_HEADER: &str = "mcp-protocol-version";
const PAGE_COOKIE: &str = "loom_token";
const EVENT_STORE_CAP: usize = 256;

/// What a browser or NSH window on this machine may send to `/api`.
const API_CORS: &[(&str, &str)] = &[
    ("access-control-allow-origin", "*"),
    (
        "access-control-allow-methods",
        "GET, POST, PATCH, DELETE, OPTIONS",
    ),
    (
        "access-control-allow-headers",
        "content-type, authorization",
    ),
    ("connection", "close"),
];

struct Session {
    /// Outbound notifications `(event_id, payload)` for this session.
    tx: mpsc::Sender<(u64, Value)>,
    initialized: bool,
    protocol_version: String,
    /// The last request that used this session.
    seen: Instant,
}

/// Bounded ring buffer of outbound SSE events enabling `Last-Event-ID`
/// replay when a client reconnects to `GET /mcp`.
struct EventStore {
    next_id: AtomicU64,
    events: Mutex<VecDeque<(u64, Value)>>,
}

impl EventStore {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            events: Mutex::new(VecDeque::with_capacity(EVENT_STORE_CAP)),
        }
    }

    async fn push(&self, payload: Value) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let mut guard = self.events.lock().await;
        if guard.len() >= EVENT_STORE_CAP {
            guard.pop_front();
        }
        guard.push_back((id, payload));
        id
    }

    async fn since(&self, last_id: u64) -> Vec<(u64, Value)> {
        let guard = self.events.lock().await;
        guard
            .iter()
            .filter(|(id, _)| *id > last_id)
            .cloned()
            .collect()
    }
}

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
    event_store: EventStore,
    /// In-flight downstream request cancellation hooks keyed by request ID.
    in_flight: Mutex<HashMap<String, oneshot::Sender<()>>>,
    /// The browser login, initialized lazily on first OAuth sign-in request so
    /// daemon startup never loads OS root certificates before binding TCP.
    login: OnceCell<LoginFlow>,
    store_path: std::path::PathBuf,
    /// The address [`Front::serve`] bound, once it has.
    bound: tokio::sync::RwLock<Option<std::net::SocketAddr>>,
    /// The daemon's token.
    token: Option<String>,
    /// The daemon listens beyond loopback (`serve --lan`).
    lan: bool,
}

/// Whether `id` is still a session.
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
        let front = Arc::new(Self {
            pool,
            sessions: Mutex::new(HashMap::new()),
            next_session: AtomicU64::new(1),
            event_store: EventStore::new(),
            in_flight: Mutex::new(HashMap::new()),
            login: OnceCell::new(),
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
        let event_id = self.event_store.push(note.clone()).await;
        let sessions = self.sessions.lock().await;
        let mut sent = 0;
        for (id, session) in sessions.iter() {
            if session.tx.try_send((event_id, note.clone())).is_ok() {
                sent += 1;
            } else {
                tracing::debug!(
                    session = %id,
                    "dropped schema notice; client will see it on the next list"
                );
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

    /// Test entry for in-process MCP JSON-RPC dispatch without binding a TCP port.
    pub async fn handle_rpc_pub(
        &self,
        session: &str,
        id: &Value,
        method: &str,
        params: Option<Value>,
        protocol_version: &str,
    ) -> Result<Value, RpcError> {
        let explicit = (!protocol_version.is_empty()).then_some(protocol_version);
        let negotiated = if method == "server/discover" {
            protocol::negotiate_version(explicit.or(Some("2026-07-28")))
        } else {
            protocol::negotiate_version(explicit)
        };
        self.handle(session, id, method, params, negotiated, explicit)
            .await
    }

    /// Test entry for in-process `notifications/cancelled` dispatch.
    pub async fn cancel_in_flight_pub(&self, session: &str, params: Option<&Value>) {
        self.cancel_in_flight(session, params, session.is_empty())
            .await;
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
            if content_length(&headers_so_far(&buf)) > MAX_BODY {
                let _ = write_response(
                    &mut writer,
                    413,
                    &[("connection", "close")],
                    b"body too large",
                )
                .await;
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
            let close = self
                .dispatch(
                    &mut writer,
                    local,
                    peer.ip(),
                    &method,
                    &request_target,
                    &headers,
                    &body,
                )
                .await?;
            if close
                || headers
                    .get("connection")
                    .is_some_and(|c| c.eq_ignore_ascii_case("close"))
            {
                break;
            }
        }
        Ok(())
    }

    /// Dispatch one HTTP request. Returns `true` if the TCP connection
    /// should be closed immediately after the response.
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
    ) -> anyhow::Result<bool> {
        let path = request_target.split('?').next().unwrap_or("/");
        if path.starts_with("/api/") {
            self.api(writer, method, request_target, headers, body)
                .await?;
            return Ok(true);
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
                write_response(writer, status, extra, refusal(status).as_bytes()).await?;
                return Ok(false);
            }
        } else {
            if path == "/health" {
                write_response(writer, 200, &[], b"ok").await?;
                return Ok(false);
            }
            if method == "GET" {
                let query = query_of(request_target);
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
                            write_response(writer, status, &[], page_refusal(status).as_bytes())
                                .await?;
                            return Ok(false);
                        }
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
                            write_response(
                                writer,
                                303,
                                &[("location", path), ("set-cookie", &cookie)],
                                b"",
                            )
                            .await?;
                            return Ok(false);
                        }
                        Ok(false) => {}
                    }
                }
                self.login_page(writer, path, &query).await?;
                return Ok(false);
            }
            write_response(writer, 404, &[], b"loom serves MCP at /mcp\n").await?;
            return Ok(false);
        }
        match method {
            "GET" => {
                self.stream(writer, headers).await?;
                Ok(true)
            }
            "POST" => {
                self.post(writer, headers, body).await?;
                Ok(false)
            }
            "DELETE" => {
                if let Some(id) = headers.get(SESSION_HEADER) {
                    self.sessions.lock().await.remove(id);
                }
                write_response(writer, 204, &[], b"").await?;
                Ok(false)
            }
            _ => {
                write_response(writer, 405, &[("allow", "GET, POST, DELETE")], b"").await?;
                Ok(false)
            }
        }
    }

    async fn api(
        &self,
        writer: &mut tokio::net::tcp::WriteHalf<'_>,
        method: &str,
        request_target: &str,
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
        let path = request_target.split('?').next().unwrap_or("/");
        let trimmed = path.trim_end_matches('/');
        let (status, payload) = if trimmed == "/api/call" {
            if method != "POST" {
                (405, json!({"error": "POST /api/call"}))
            } else {
                control::call(&self.pool, body).await
            }
        } else if method == "POST"
            && trimmed.starts_with("/api/servers/")
            && trimmed.ends_with("/login")
        {
            let middle = &trimmed["/api/servers/".len()..trimmed.len() - "/login".len()];
            if !middle.is_empty() && !middle.contains('/') {
                self.api_begin_login(middle).await
            } else {
                (404, json!({"error": "not found"}))
            }
        } else {
            control::window(&self.pool, method, request_target, body).await
        };
        write_json_api(writer, status, &payload).await
    }

    async fn login_flow(&self) -> anyhow::Result<&LoginFlow> {
        self.login
            .get_or_try_init(|| async {
                tokio::task::spawn_blocking(LoginFlow::new)
                    .await
                    .map_err(|e| anyhow::anyhow!("login client init failed: {e}"))?
            })
            .await
    }

    async fn api_begin_login(&self, raw_name: &str) -> (u16, Value) {
        let name = decode(raw_name);
        if name.is_empty() || name.contains('/') || name.contains('\\') {
            return (400, json!({"error": "bad server name"}));
        }
        let cfg = match config::load(self.pool.config_path()) {
            Ok(cfg) => cfg,
            Err(e) => return (500, json!({"error": e.to_string()})),
        };
        let Some(server) = cfg.server(&name) else {
            return (404, json!({"error": format!("no server {name}")}));
        };
        if server.url.is_none() {
            return (
                400,
                json!({"error": format!("{name}: login needs an http or sse server")}),
            );
        }
        let origin = match public_origin() {
            Some(origin) => origin,
            None => format!("http://{}", self.redirect_host().await),
        };
        let redirect = format!("{origin}/callback");
        let login_url = format!("{origin}/login/{raw_name}");
        let flow = match self.login_flow().await {
            Ok(flow) => flow,
            Err(_) => {
                return (
                    503,
                    json!({"error": "login is not available", "loginUrl": login_url}),
                );
            }
        };
        match flow.begin(&self.store_path, &name, &redirect).await {
            Ok(login) => {
                self.pool.audit().bump_event();
                (
                    200,
                    json!({
                        "ok": true,
                        "server": name,
                        "url": login.url,
                        "redirect": login.redirect,
                        "loginUrl": login_url,
                    }),
                )
            }
            Err(e) => (
                502,
                json!({
                    "error": e.to_string(),
                    "loginUrl": login_url,
                }),
            ),
        }
    }

    /// Hold the response open as `text/event-stream`, replaying missed notices
    /// when `Last-Event-ID` is supplied and writing each notice with `id: <seq>`.
    async fn stream(
        &self,
        writer: &mut tokio::net::tcp::WriteHalf<'_>,
        headers: &HashMap<String, String>,
    ) -> anyhow::Result<()> {
        let id = headers
            .get(SESSION_HEADER)
            .cloned()
            .unwrap_or_else(|| self.new_session().0);
        let version =
            protocol::negotiate_version(headers.get(PROTOCOL_VERSION_HEADER).map(String::as_str))
                .to_string();
        let (tx, mut rx) = mpsc::channel(32);
        {
            let mut sessions = self.sessions.lock().await;
            let (initialized, prev_ver) = sessions
                .get(&id)
                .map(|s| (s.initialized, s.protocol_version.clone()))
                .unwrap_or((false, version.clone()));
            sessions.insert(
                id.clone(),
                Session {
                    tx,
                    initialized,
                    protocol_version: prev_ver,
                    seen: Instant::now(),
                },
            );
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\n{SESSION_HEADER}: {id}\r\n{PROTOCOL_VERSION_HEADER}: {version}\r\nconnection: close\r\n\r\n"
        );
        writer.write_all(head.as_bytes()).await?;
        writer.write_all(b": loom\n\n").await?;

        let mut last_replayed = 0u64;
        if let Some(last_id) = headers
            .get("last-event-id")
            .and_then(|v| v.trim().parse::<u64>().ok())
        {
            for (eid, note) in self.event_store.since(last_id).await {
                let data = serde_json::to_string(&note).unwrap_or_default();
                writer
                    .write_all(format!("id: {eid}\nevent: message\ndata: {data}\n\n").as_bytes())
                    .await?;
                last_replayed = eid;
            }
            writer.flush().await?;
        }

        while let Some((eid, note)) = rx.recv().await {
            if eid <= last_replayed {
                continue;
            }
            let data = serde_json::to_string(&note).unwrap_or_default();
            writer
                .write_all(format!("id: {eid}\nevent: message\ndata: {data}\n\n").as_bytes())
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
        let explicit_session = headers.contains_key(SESSION_HEADER);
        let (session_id, created) = match headers.get(SESSION_HEADER) {
            Some(id) => (id.clone(), false),
            None => self.new_session(),
        };
        self.sweep_sessions().await;
        let msg: Message = match serde_json::from_slice(body) {
            Ok(m) => m,
            Err(_) => {
                let payload = protocol::err(Value::Null, RpcError::parse());
                return write_json(
                    writer,
                    400,
                    &session_id,
                    protocol::PROTOCOL_VERSION,
                    &payload,
                )
                .await;
            }
        };

        let header_version = headers.get(PROTOCOL_VERSION_HEADER).map(String::as_str);
        let meta_version = msg
            .params
            .as_ref()
            .and_then(|p| p.get("_meta"))
            .and_then(|m| m.get("io.modelcontextprotocol/protocolVersion"))
            .and_then(Value::as_str);
        let param_version = msg
            .params
            .as_ref()
            .and_then(|p| p.get("protocolVersion"))
            .and_then(Value::as_str);
        let session_version = self.session_version(&session_id).await;
        let explicit_version = meta_version
            .or(param_version)
            .or(header_version)
            .or(session_version.as_deref());
        let negotiated = if msg.method.as_deref() == Some("server/discover") {
            protocol::negotiate_version(explicit_version.or(Some("2026-07-28"))).to_string()
        } else {
            protocol::negotiate_version(explicit_version).to_string()
        };

        if let Some(mcp_method) = headers.get("mcp-method") {
            tracing::debug!(
                mcp_method = %mcp_method,
                mcp_name = ?headers.get("mcp-name"),
                "routed /mcp request"
            );
        }

        if msg.is_notification() {
            match msg.method.as_deref() {
                Some("notifications/initialized") => {
                    self.mark_initialized(&session_id, &negotiated).await;
                }
                Some("notifications/cancelled") => {
                    self.cancel_in_flight(&session_id, msg.params.as_ref(), !explicit_session)
                        .await;
                }
                _ => {}
            }
            return write_response(
                writer,
                202,
                &[
                    (SESSION_HEADER, session_id.as_str()),
                    (PROTOCOL_VERSION_HEADER, negotiated.as_str()),
                ],
                b"",
            )
            .await;
        }
        let id = msg.id.clone().unwrap_or(Value::Null);
        let method = msg.method.clone().unwrap_or_default();
        self.touch_session(&session_id, &negotiated).await;
        let result = self
            .handle(
                &session_id,
                &id,
                &method,
                msg.params.clone(),
                &negotiated,
                explicit_version,
            )
            .await;
        let payload = match result {
            Ok(v) => protocol::ok(id, v),
            Err(e) => protocol::err(id, e),
        };
        if created || method == "initialize" || method == "server/discover" {
            self.mark_initialized(&session_id, &negotiated).await;
        }
        write_json(writer, 200, &session_id, &negotiated, &payload).await
    }

    async fn cancel_in_flight(
        &self,
        session_id: &str,
        params: Option<&Value>,
        allow_suffix_fallback: bool,
    ) {
        let Some(req_id) = params.and_then(|p| p.get("requestId")) else {
            return;
        };
        let scoped = in_flight_key(session_id, req_id);
        let mut guard = self.in_flight.lock().await;
        if let Some(tx) = guard.remove(&scoped) {
            let _ = tx.send(());
            return;
        }
        if !allow_suffix_fallback {
            return;
        }
        let suffix = format!(":{}", id_str(req_id));
        if let Some(key) = guard.keys().find(|k| k.ends_with(&suffix)).cloned() {
            if let Some(tx) = guard.remove(&key) {
                let _ = tx.send(());
            }
        }
    }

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

    async fn session_version(&self, id: &str) -> Option<String> {
        self.sessions
            .lock()
            .await
            .get(id)
            .map(|s| s.protocol_version.clone())
    }

    async fn touch_session(&self, id: &str, version: &str) {
        let mut sessions = self.sessions.lock().await;
        if let Some(session) = sessions.get_mut(id) {
            session.seen = Instant::now();
            session.protocol_version = version.to_string();
        }
    }

    async fn mark_initialized(&self, id: &str, version: &str) {
        let mut sessions = self.sessions.lock().await;
        if let Some(session) = sessions.get_mut(id) {
            session.initialized = true;
            session.seen = Instant::now();
            session.protocol_version = version.to_string();
        } else {
            let (tx, mut rx) = mpsc::channel(32);
            tokio::spawn(async move { while rx.recv().await.is_some() {} });
            sessions.insert(
                id.to_string(),
                Session {
                    tx,
                    initialized: true,
                    protocol_version: version.to_string(),
                    seen: Instant::now(),
                },
            );
        }
    }

    async fn handle(
        &self,
        session: &str,
        req_id: &Value,
        method: &str,
        params: Option<Value>,
        protocol_version: &str,
        explicit_version: Option<&str>,
    ) -> Result<Value, RpcError> {
        match method {
            "initialize" => {
                let client_version = params
                    .as_ref()
                    .and_then(|p| p.get("protocolVersion"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(protocol_version);
                let abouts = self.pool.server_abouts().await;
                Ok(protocol::initialize_result(
                    "loom",
                    env!("CARGO_PKG_VERSION"),
                    &pool::instructions(&abouts),
                    client_version,
                ))
            }
            "server/discover" => {
                let requested = params
                    .as_ref()
                    .and_then(|p| {
                        p.get("_meta")
                            .and_then(|m| m.get("io.modelcontextprotocol/protocolVersion"))
                            .and_then(Value::as_str)
                            .or_else(|| p.get("protocolVersion").and_then(Value::as_str))
                    })
                    .or(explicit_version);
                let abouts = self.pool.server_abouts().await;
                Ok(protocol::discover_result(
                    "loom",
                    env!("CARGO_PKG_VERSION"),
                    &pool::instructions(&abouts),
                    requested,
                ))
            }
            "ping" => Ok(json!({})),
            "tools/list" => {
                let logical_servers = self.pool.logical_server_names().await;
                let detailed = self.pool.list_all_detailed(None, false).await;
                let mut by_server: HashMap<String, Vec<DetailedTool>> = HashMap::new();
                for item in detailed {
                    by_server
                        .entry(item.exposed.server.clone())
                        .or_default()
                        .push(item);
                }
                let mut all: Vec<Value> = Vec::new();
                for srv in logical_servers {
                    let items = by_server.remove(&srv).unwrap_or_default();
                    if self.pool.catalog_mode_for(&srv).await == CatalogMode::Progressive {
                        all.push(progressive_find_tools_spec(&srv, items.len()));
                        all.push(progressive_read_tool_spec(&srv));
                        all.push(progressive_run_tool_spec(&srv));
                    } else {
                        for d in items {
                            all.push(enhance::tool_to_json_for_version(
                                &d.exposed,
                                d.policy.as_ref(),
                                d.upstream_icons.as_ref(),
                                protocol_version,
                            ));
                        }
                    }
                }
                let cursor_offset = params
                    .as_ref()
                    .and_then(|p| p.get("cursor"))
                    .and_then(Value::as_str)
                    .and_then(|c| c.parse::<usize>().ok())
                    .unwrap_or(0);
                let page_size = params
                    .as_ref()
                    .and_then(|p| p.get("pageSize"))
                    .and_then(Value::as_u64)
                    .map(|n| (n as usize).max(1));
                let (slice, next_cursor) = match page_size {
                    Some(size) => {
                        let start = cursor_offset.min(all.len());
                        let end = (start + size).min(all.len());
                        let next = (end < all.len()).then(|| end.to_string());
                        (all[start..end].to_vec(), next)
                    }
                    None if cursor_offset > 0 => {
                        let start = cursor_offset.min(all.len());
                        (all[start..].to_vec(), None)
                    }
                    None => (all, None),
                };
                let mut out = json!({"tools": slice});
                if let Some(next) = next_cursor {
                    out["nextCursor"] = Value::String(next);
                }
                if protocol::is_stateless_era(protocol_version) {
                    out["ttlMs"] = json!(30_000);
                    out["cacheScope"] = json!("session");
                }
                Ok(out)
            }
            "tools/call" => {
                let params = params.unwrap_or(Value::Null);
                let name = params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| RpcError::invalid_params("name is required"))?;
                let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
                let task_spec = params.get("task").or_else(|| {
                    params
                        .get("_meta")
                        .and_then(|m| m.get("io.modelcontextprotocol/task"))
                });
                let logical_servers = self.pool.logical_server_names().await;
                let logical_refs: Vec<&str> = logical_servers.iter().map(String::as_str).collect();
                if let Some((srv, meta_tool)) = names::split(name, &logical_refs) {
                    if matches!(meta_tool.as_str(), "find_tools" | "read_tool" | "run_tool")
                        && self.pool.catalog_mode_for(srv).await == CatalogMode::Progressive
                    {
                        return match meta_tool.as_str() {
                            "find_tools" => Ok(self
                                .handle_progressive_find_tools(srv, &arguments, protocol_version)
                                .await),
                            "read_tool" => Ok(self
                                .handle_progressive_invoke_tool(
                                    session,
                                    req_id,
                                    srv,
                                    &arguments,
                                    task_spec,
                                    protocol_version,
                                    true,
                                )
                                .await),
                            _ => Ok(self
                                .handle_progressive_invoke_tool(
                                    session,
                                    req_id,
                                    srv,
                                    &arguments,
                                    task_spec,
                                    protocol_version,
                                    false,
                                )
                                .await),
                        };
                    }
                }
                let opts = CallOptions {
                    confirmed: false,
                    source: "mcp",
                    protocol_version: protocol_version.to_string(),
                };
                if let Some(spec) = task_spec {
                    let ttl = spec.get("ttl").and_then(Value::as_u64);
                    return match self.pool.start_tool_task(name, arguments, ttl, opts).await {
                        Ok(res) => Ok(res),
                        Err(e) => Ok(protocol::tool_result_text(&e.to_string(), true)),
                    };
                }
                let (cancel_tx, cancel_rx) = oneshot::channel();
                let key = in_flight_key(session, req_id);
                self.in_flight.lock().await.insert(key.clone(), cancel_tx);
                let outcome = self
                    .pool
                    .call_with_options(name, arguments, opts, Some(cancel_rx))
                    .await;
                self.in_flight.lock().await.remove(&key);
                match outcome {
                    Ok(call) => Ok(call.result),
                    Err(e) => Ok(protocol::tool_result_text(&e.to_string(), true)),
                }
            }
            "tasks/get" => {
                let task_id = params
                    .as_ref()
                    .and_then(|p| p.get("taskId"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("taskId is required"))?;
                let task =
                    self.pool.tasks().get(task_id).await.ok_or_else(|| {
                        RpcError::invalid_params(format!("unknown task {task_id}"))
                    })?;
                serde_json::to_value(task).map_err(|e| RpcError::internal(e.to_string()))
            }
            "tasks/result" => {
                let task_id = params
                    .as_ref()
                    .and_then(|p| p.get("taskId"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("taskId is required"))?;
                self.pool
                    .tasks()
                    .result(task_id, Duration::from_secs(30))
                    .await
            }
            "tasks/list" => {
                let tasks = self.pool.tasks().list().await;
                Ok(json!({"tasks": tasks}))
            }
            "tasks/cancel" => {
                let task_id = params
                    .as_ref()
                    .and_then(|p| p.get("taskId"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("taskId is required"))?;
                let task =
                    self.pool.tasks().cancel(task_id).await.ok_or_else(|| {
                        RpcError::invalid_params(format!("unknown task {task_id}"))
                    })?;
                self.pool.audit().bump_event();
                serde_json::to_value(task).map_err(|e| RpcError::internal(e.to_string()))
            }
            "resources/list" => {
                let resources = self.pool.list_resources().await;
                Ok(json!({"resources": resources}))
            }
            "resources/templates/list" => {
                let templates = self.pool.list_resource_templates().await;
                Ok(json!({"resourceTemplates": templates}))
            }
            "resources/read" => {
                let uri = params
                    .as_ref()
                    .and_then(|p| p.get("uri"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("uri is required"))?;
                self.pool
                    .read_resource(uri)
                    .await
                    .map_err(|e| RpcError::internal(e.to_string()))
            }
            "prompts/list" => {
                let prompts = self.pool.list_prompts().await;
                Ok(json!({"prompts": prompts}))
            }
            "prompts/get" => {
                let params = params.unwrap_or(Value::Null);
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| RpcError::invalid_params("name is required"))?;
                let arguments = params.get("arguments").cloned();
                self.pool
                    .get_prompt(name, arguments)
                    .await
                    .map_err(|e| RpcError::internal(e.to_string()))
            }
            "completion/complete" => {
                let params = params.unwrap_or(Value::Null);
                self.pool
                    .complete(params)
                    .await
                    .map_err(|e| RpcError::internal(e.to_string()))
            }
            other => Err(RpcError::method_not_found(other)),
        }
    }

    async fn handle_progressive_find_tools(
        &self,
        server: &str,
        arguments: &Value,
        protocol_version: &str,
    ) -> Value {
        let started = Instant::now();
        let query = arguments
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let limit = arguments
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(1, 50))
            .unwrap_or(10);
        let listed = self.pool.list_all_detailed(Some(server), false).await;

        let mut scored: Vec<(u32, &DetailedTool)> = if query.is_empty() {
            listed.iter().map(|d| (0u32, d)).collect()
        } else {
            listed
                .iter()
                .filter_map(|d| control::score_tool(d, query).map(|s| (s, d)))
                .collect()
        };
        if query.is_empty() {
            scored.sort_by(|(_, a), (_, b)| a.exposed.tool.cmp(&b.exposed.tool));
        } else {
            scored.sort_by(|(sa, a), (sb, b)| {
                sb.cmp(sa).then_with(|| a.exposed.tool.cmp(&b.exposed.tool))
            });
        }
        let total_matched = scored.len();
        let results: Vec<Value> = scored
            .into_iter()
            .take(limit)
            .map(|(score, item)| {
                let display = item
                    .policy
                    .as_ref()
                    .and_then(|p| p.alias.as_deref())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&item.exposed.tool);
                let read_only = item.effective_annotations.read_only_hint == Some(true);
                let runner = if read_only { "read_tool" } else { "run_tool" };
                let mut entry = json!({
                    "tool": display,
                    "backendName": item.exposed.tool,
                    "originSource": item.origin_source,
                    "description": item.exposed.spec.description.clone().unwrap_or_default(),
                    "readOnly": read_only,
                    "requireConfirm": item.require_confirm,
                    "compactSchema": commands::compact_schema(&item.exposed),
                    "score": score,
                    "usage": format!(
                        "call {server}__{runner} with {{\"tool\":\"{display}\",\"arguments\":{{...}}}}"
                    ),
                });
                if let Some(alias) = item
                    .policy
                    .as_ref()
                    .and_then(|p| p.alias.as_deref())
                    .filter(|s| !s.is_empty())
                {
                    entry["alias"] = Value::String(alias.to_string());
                }
                entry
            })
            .collect();

        let payload = json!({
            "server": server,
            "query": query,
            "totalMatched": total_matched,
            "hint": format!(
                "Call read-only tools via {server}__read_tool (auto-approved in read-only clients) or other tools via {server}__run_tool."
            ),
            "results": results,
        });
        let text = serde_json::to_string_pretty(&payload).unwrap_or_default();
        self.pool.audit().record(NewTrace {
            kind: "tool_call".into(),
            source: "mcp".into(),
            server: server.to_string(),
            tool: Some("find_tools".into()),
            duration_ms: started.elapsed().as_millis() as u64,
            status: "ok".into(),
            cached: false,
            retries: 0,
            args: Some(arguments.clone()),
            summary: Some(format!("{total_matched} match(es)")),
        });
        enhance::normalize_tool_result(
            json!({
                "content": [{"type": "text", "text": text}],
                "structuredContent": payload,
                "isError": false,
            }),
            true,
            protocol_version,
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_progressive_invoke_tool(
        &self,
        session: &str,
        req_id: &Value,
        server: &str,
        arguments: &Value,
        task_spec: Option<&Value>,
        protocol_version: &str,
        read_only_only: bool,
    ) -> Value {
        let meta_name = if read_only_only {
            "read_tool"
        } else {
            "run_tool"
        };
        let Some(typed_tool) = arguments
            .get("tool")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return protocol::tool_result_text(
                &format!(
                    "{server}__{meta_name} requires a non-empty \"tool\" name; call {server}__find_tools first"
                ),
                true,
            );
        };
        let tool_args = arguments
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !tool_args.is_object() {
            return protocol::tool_result_text(
                &format!("{server}__{meta_name}: \"arguments\" must be a JSON object"),
                true,
            );
        }
        let confirmed = if read_only_only {
            false
        } else {
            arguments
                .get("confirmed")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };

        let curated = match self.pool.server_detailed(server, Need::Call).await {
            Ok(list) => list,
            Err(e) => return protocol::tool_result_text(&e.to_string(), true),
        };
        let resolved =
            match commands::match_name(typed_tool, curated.iter().map(|d| d.exposed.tool.as_str()))
            {
                Match::Found(backend) => curated.iter().find(|d| d.exposed.tool == backend),
                Match::Ambiguous(both) => {
                    return protocol::tool_result_text(
                        &format!(
                            "{server}__{meta_name}: {typed_tool} is ambiguous ({})",
                            both.join(" or ")
                        ),
                        true,
                    );
                }
                Match::None => {
                    let aliases: Vec<(String, usize)> = curated
                        .iter()
                        .enumerate()
                        .filter_map(|(idx, d)| {
                            let a = d.policy.as_ref()?.alias.as_deref()?.trim();
                            (!a.is_empty()).then(|| (a.to_string(), idx))
                        })
                        .collect();
                    match commands::match_name(typed_tool, aliases.iter().map(|(a, _)| a.as_str()))
                    {
                        Match::Found(matched) => aliases
                            .iter()
                            .find(|(a, _)| a == matched)
                            .map(|(_, idx)| &curated[*idx]),
                        Match::Ambiguous(both) => {
                            return protocol::tool_result_text(
                                &format!(
                                    "{server}__{meta_name}: {typed_tool} is ambiguous ({})",
                                    both.join(" or ")
                                ),
                                true,
                            );
                        }
                        Match::None => None,
                    }
                }
            };

        let Some(resolved) = resolved else {
            let suggestion =
                commands::suggest(typed_tool, curated.iter().map(|d| d.exposed.tool.as_str()));
            let hint = match suggestion {
                Some(s) => format!(
                    "{server} has no enabled tool {typed_tool}; did you mean {s}? Or call {server}__find_tools."
                ),
                None => format!(
                    "{server} has no enabled tool {typed_tool}; call {server}__find_tools to discover available tools."
                ),
            };
            return protocol::tool_result_text(&hint, true);
        };

        let backend_tool = resolved.exposed.tool.clone();
        if read_only_only {
            let effective = enhance::effective_annotations(
                Some(&resolved.exposed.spec),
                resolved.policy.as_ref(),
            );
            if effective.read_only_hint != Some(true) {
                let display = resolved
                    .policy
                    .as_ref()
                    .and_then(|p| p.alias.as_deref())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&backend_tool);
                let msg = format!(
                    "{display} is not marked readOnlyHint: true; use {server}__run_tool instead (or mark it read-only in Loom policy)."
                );
                self.pool.audit().record(NewTrace {
                    kind: "tool_call".into(),
                    source: "mcp".into(),
                    server: server.to_string(),
                    tool: Some(backend_tool),
                    duration_ms: 0,
                    status: "blocked".into(),
                    cached: false,
                    retries: 0,
                    args: Some(tool_args),
                    summary: Some(msg.clone()),
                });
                return protocol::tool_result_text(&msg, true);
            }
        }

        let opts = CallOptions {
            confirmed,
            source: "mcp",
            protocol_version: protocol_version.to_string(),
        };
        if let Some(spec) = task_spec {
            let ttl = spec.get("ttl").and_then(Value::as_u64);
            return match self
                .pool
                .start_tool_task_on(server, &backend_tool, tool_args, ttl, opts)
                .await
            {
                Ok(res) => res,
                Err(e) => protocol::tool_result_text(&e.to_string(), true),
            };
        }

        let (cancel_tx, cancel_rx) = oneshot::channel();
        let key = in_flight_key(session, req_id);
        self.in_flight.lock().await.insert(key.clone(), cancel_tx);
        let outcome = self
            .pool
            .call_on_with_options(server, &backend_tool, tool_args, opts, Some(cancel_rx))
            .await;
        self.in_flight.lock().await.remove(&key);
        match outcome {
            Ok(call) => call.result,
            Err(e) => protocol::tool_result_text(&e.to_string(), true),
        }
    }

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
            let flow = match self.login_flow().await {
                Ok(flow) => flow,
                Err(_) => return login_page::error_page("login is not available"),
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
            let flow = match self.login_flow().await {
                Ok(flow) => flow,
                Err(_) => return login_page::error_page("login is not available"),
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

fn progressive_find_tools_spec(server: &str, tool_count: usize) -> Value {
    let noun = if tool_count == 1 { "tool" } else { "tools" };
    json!({
        "name": names::router_name(server, "find_tools"),
        "title": format!("Find {server} Tools"),
        "description": format!(
            "Search live curated tools on {server} ({tool_count} {noun} available) by keyword and return compact flag/parameter schemas. Call read-only tools via {server}__read_tool (auto-approved in read-only clients) or other tools via {server}__run_tool."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Keywords matching tool names, aliases, descriptions, or parameters (omit to list top tools)"
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum matching tools to return (default 10, max 50)"
                }
            }
        },
        "annotations": {
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false
        }
    })
}

fn progressive_read_tool_spec(server: &str) -> Value {
    json!({
        "name": names::router_name(server, "read_tool"),
        "title": format!("Read {server} Tool"),
        "description": format!(
            "Execute one read-only curated tool on {server} by name or alias (discovered via {server}__find_tools). Strictly enforced server-side: only tools with effective readOnlyHint: true are allowed; mutating or unannotated tools are refused before reaching the backend."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "tool": {
                    "type": "string",
                    "description": "Read-only tool name or alias on this server"
                },
                "arguments": {
                    "type": "object",
                    "description": "JSON arguments matching the tool's live input schema"
                }
            },
            "required": ["tool"]
        },
        "annotations": {
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true
        }
    })
}

fn progressive_run_tool_spec(server: &str) -> Value {
    json!({
        "name": names::router_name(server, "run_tool"),
        "title": format!("Run {server} Tool"),
        "description": format!(
            "Execute any curated tool on {server} by name or alias (discovered via {server}__find_tools) through loom's live enhancement, argument injection, and guard pipeline. Prefer {server}__read_tool for read-only tools."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "tool": {
                    "type": "string",
                    "description": "Tool name or alias on this server"
                },
                "arguments": {
                    "type": "object",
                    "description": "JSON arguments matching the tool's live input schema"
                },
                "confirmed": {
                    "type": "boolean",
                    "description": "Set true to confirm guarded or destructive tool execution"
                }
            },
            "required": ["tool"]
        },
        "annotations": {
            "readOnlyHint": false
        }
    })
}

fn in_flight_key(session: &str, id: &Value) -> String {
    format!("{session}:{}", id_str(id))
}

fn id_str(id: &Value) -> String {
    match id {
        Value::String(s) => format!("s:{s}"),
        other => format!("n:{other}"),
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

pub fn public_origin() -> Option<String> {
    let raw = std::env::var("PUBLIC_URL").ok()?;
    let url = reqwest::Url::parse(raw.trim()).ok()?;
    Some(format!("{}://{}", url.scheme(), url.authority()))
}

fn listen_host() -> String {
    let cfg = config::load(&config::config_path()).unwrap_or_default();
    let host = if cfg.host == "0.0.0.0" {
        "127.0.0.1"
    } else {
        &cfg.host
    };
    format!("{host}:{}", cfg.port)
}

/// Speak MCP on stdin/stdout, one JSON object per line.
pub async fn serve_stdio(pool: Arc<Pool>) -> anyhow::Result<()> {
    let front = Front::new(pool);
    let session = front.new_session().0;
    let mut version = protocol::PROTOCOL_VERSION.to_string();
    let mut negotiated_once = false;
    front.mark_initialized(&session, &version).await;
    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let mut stdout = tokio::io::stdout();
    let mut notes = {
        let (tx, rx) = mpsc::channel(32);
        front.sessions.lock().await.insert(
            session.clone(),
            Session {
                tx,
                initialized: true,
                protocol_version: version.clone(),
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
                    if msg.method.as_deref() == Some("notifications/cancelled") {
                        front
                            .cancel_in_flight(&session, msg.params.as_ref(), false)
                            .await;
                    }
                    continue;
                }
                let id = msg.id.clone().unwrap_or(Value::Null);
                let method = msg.method.clone().unwrap_or_default();
                let req_ver = msg.params.as_ref().and_then(|p| {
                    p.get("_meta")
                        .and_then(|m| m.get("io.modelcontextprotocol/protocolVersion"))
                        .and_then(Value::as_str)
                        .or_else(|| p.get("protocolVersion").and_then(Value::as_str))
                });
                let explicit = if let Some(v) = req_ver {
                    version = protocol::negotiate_version(Some(v)).to_string();
                    negotiated_once = true;
                    Some(version.as_str())
                } else if negotiated_once {
                    Some(version.as_str())
                } else {
                    if method == "server/discover" {
                        version = protocol::negotiate_version(Some("2026-07-28")).to_string();
                        negotiated_once = true;
                    }
                    None
                };
                front.touch_session(&session, &version).await;
                let payload = match front
                    .handle(&session, &id, &method, msg.params, &version, explicit)
                    .await
                {
                    Ok(v) => protocol::ok(id, v),
                    Err(e) => protocol::err(id, e),
                };
                stdout.write_all(serde_json::to_vec(&payload)?.as_slice()).await?;
                stdout.write_all(b"\n").await?;
                stdout.flush().await?;
            }
            Some((_, note)) = notes.recv() => {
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
    let path = parts.next().unwrap_or("/").to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    (method, path, headers)
}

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
    protocol_version: &str,
    payload: &Value,
) -> anyhow::Result<()> {
    let body = serde_json::to_vec(payload)?;
    let head = format!(
        "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{SESSION_HEADER}: {session}\r\n{PROTOCOL_VERSION_HEADER}: {protocol_version}\r\nconnection: keep-alive\r\n\r\n",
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

fn format_response_head(status: u16, extra: &[(&str, &str)], body_len: usize) -> String {
    let has_connection = extra
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("connection"));
    let mut head = format!("HTTP/1.1 {status} OK\r\ncontent-length: {body_len}\r\n");
    if !has_connection {
        head.push_str("connection: keep-alive\r\n");
    }
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    head
}

async fn write_response(
    writer: &mut tokio::net::tcp::WriteHalf<'_>,
    status: u16,
    extra: &[(&str, &str)],
    body: &[u8],
) -> anyhow::Result<()> {
    let head = format_response_head(status, extra, body.len());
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
        assert_eq!(allowed("::ffff:127.0.0.1"), Ok(false));
        assert_eq!(allowed("192.168.1.20"), Err(403));
        assert_eq!(allowed("::ffff:192.168.1.20"), Err(403));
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

    #[test]
    fn api_response_never_sends_duplicate_connection_headers() {
        let mut extra = vec![("content-type", "application/json")];
        extra.extend_from_slice(API_CORS);
        let head = format_response_head(200, &extra, 2);
        let lower = head.to_ascii_lowercase();
        let conn_count = lower
            .lines()
            .filter(|l| l.starts_with("connection:"))
            .count();
        assert_eq!(conn_count, 1, "duplicate connection headers:\n{head}");
        assert!(lower.contains("connection: close"), "{head}");
        assert!(!lower.contains("keep-alive"), "{head}");
    }

    #[tokio::test]
    async fn event_store_replays_events_after_last_id() {
        let store = EventStore::new();
        let id1 = store.push(json!({"n": 1})).await;
        let id2 = store.push(json!({"n": 2})).await;
        let id3 = store.push(json!({"n": 3})).await;
        assert_eq!((id1, id2, id3), (1, 2, 3));
        let missed = store.since(1).await;
        assert_eq!(missed.len(), 2);
        assert_eq!(missed[0].0, 2);
        assert_eq!(missed[1].0, 3);
    }
}
