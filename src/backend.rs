//! One connection to one MCP server.
//!
//! Stdio is a child process speaking newline-delimited JSON-RPC, the same
//! shape magpie's hub uses (`dialStdio` in `internal/library/mcp_hub.go`).
//! HTTP is Streamable HTTP: POST a JSON-RPC message, read either a single
//! JSON body or an SSE stream of `data:` events. SSE is the older
//! transport: GET the event stream, POST each request to the endpoint the
//! server names.
//!
//! A `notifications/tools/list_changed` from the server, or a `tools/list`
//! whose fingerprint differs from the one we cached, is reported upward so
//! every connected client can be told.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, Mutex};

use crate::config::{ServerConfig, Transport};
use crate::protocol::{Message, Tool, ToolList};

const MAX_TOOL_PAGES: usize = 32;

static NEXT_ID: AtomicI64 = AtomicI64::new(1);

fn next_id() -> Value {
    Value::from(NEXT_ID.fetch_add(1, Ordering::Relaxed))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaEvent {
    /// The backend sent `notifications/tools/list_changed`.
    Changed { server: String, generation: u64 },
    /// The backend's process exited. The pool drops the connection when
    /// `generation` is still the one it holds, so the next call dials again.
    Closed { server: String, generation: u64 },
}

/// What a backend listed, plus a fingerprint of the sorted per-tool keys,
/// so the order a server lists its tools in is not a change.
#[derive(Debug, Clone)]
pub struct ListedTools {
    pub tools: Vec<Tool>,
    pub fingerprint: String,
}

impl ListedTools {
    pub fn from_tools(tools: Vec<Tool>) -> Self {
        let fingerprint = fingerprint_of(&tools);
        Self { tools, fingerprint }
    }
}

pub fn fingerprint_of(tools: &[Tool]) -> String {
    use sha2::{Digest, Sha256};
    let mut keys: Vec<String> = tools.iter().map(Tool::key).collect();
    keys.sort();
    crate::protocol::hex(&Sha256::digest(keys.join("\n").as_bytes()))
}

enum Pending {
    Wait(oneshot::Sender<Result<Message>>),
}

struct ConnInner {
    send: mpsc::Sender<Vec<u8>>,
    pending: Mutex<HashMap<String, Pending>>,
    child: Mutex<Option<Child>>,
    /// Set when the stdio process exits, before its pending requests are
    /// failed, so a request sent after that fails at once instead of
    /// waiting out its timeout.
    closed: AtomicBool,
}

/// A live session with one backend. `generation` tells a connection apart
/// from the one that replaced it: the reader tasks tag their events with
/// it, and the pool ignores an event from a connection it no longer holds.
pub struct Connection {
    server: String,
    inner: Arc<ConnInner>,
    generation: u64,
}

impl Connection {
    pub async fn dial(
        cfg: &ServerConfig,
        changed: mpsc::Sender<SchemaEvent>,
        generation: u64,
    ) -> Result<Self> {
        match cfg.resolved_transport() {
            Transport::Stdio => dial_stdio(cfg, changed, generation).await,
            Transport::Http => dial_http(cfg, changed, generation).await,
            Transport::Sse => dial_sse(cfg, changed, generation).await,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The process behind this connection has exited.
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    pub async fn request(&self, method: &str, params: Option<Value>, timeout: Duration) -> Result<Value> {
        let id = next_id();
        let msg = Message::request(id.clone(), method, params);
        let raw = serde_json::to_vec(&msg)?;
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.inner.pending.lock().await;
            pending.insert(id_key(&id), Pending::Wait(tx));
            if self.is_closed() {
                pending.remove(&id_key(&id));
                return Err(anyhow!("{}: process exited", self.server));
            }
        }
        self.inner
            .send
            .send(raw)
            .await
            .map_err(|_| anyhow!("{}: connection closed", self.server))?;
        let reply = tokio::time::timeout(timeout, rx)
            .await
            .map_err(|_| anyhow!("{}: {method} did not answer in {}s", self.server, timeout.as_secs()))?
            .map_err(|_| anyhow!("{}: connection closed while waiting for {method}", self.server))?;
        // The worker reports its own failure, a 401 included, through the
        // same channel. That is the error the caller should see: wrapping
        // it as a closed connection would hide the status the refresh
        // decision is made on.
        let reply = reply.map_err(|e| anyhow!(e.to_string()))?;
        // The backend's own error, kept as an `RpcError` so the pool can
        // read its code. The text is the same as before: server, method,
        // message, code.
        if let Some(mut err) = reply.error {
            err.message = format!("{}: {method}: {}", self.server, err.message);
            return Err(err.into());
        }
        Ok(reply.result.unwrap_or(Value::Null))
    }

    pub async fn notify(&self, method: &str, params: Option<Value>) -> Result<()> {
        let msg = Message::notification(method, params);
        let raw = serde_json::to_vec(&msg)?;
        self.inner
            .send
            .send(raw)
            .await
            .map_err(|_| anyhow!("{}: connection closed", self.server))
    }

    pub async fn initialize(&self, timeout: Duration) -> Result<Value> {
        let result = self
            .request(
                "initialize",
                Some(json!({
                    "protocolVersion": crate::protocol::PROTOCOL_VERSION,
                    "capabilities": {"tools": {"listChanged": true}},
                    "clientInfo": {"name": "loom", "version": env!("CARGO_PKG_VERSION")}
                })),
                timeout,
            )
            .await?;
        // Best-effort. A server that doesn't want the notification still works.
        let _ = self.notify("notifications/initialized", Some(json!({}))).await;
        Ok(result)
    }

    /// Every page of `tools/list`.
    pub async fn list_tools(&self, timeout: Duration) -> Result<ListedTools> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOL_PAGES {
            let params = cursor.as_ref().map(|c| json!({"cursor": c}));
            let result = self.request("tools/list", params, timeout).await?;
            let page: ToolList = serde_json::from_value(result).unwrap_or_default();
            all.extend(page.tools);
            match page.next_cursor {
                Some(next) if Some(&next) != cursor.as_ref() && !next.is_empty() => cursor = Some(next),
                _ => break,
            }
        }
        Ok(ListedTools::from_tools(all))
    }

    pub async fn call_tool(&self, name: &str, arguments: Value, timeout: Duration) -> Result<Value> {
        self.request(
            "tools/call",
            Some(json!({"name": name, "arguments": arguments})),
            timeout,
        )
        .await
    }

    pub async fn shutdown(&self) {
        if let Some(mut child) = self.inner.child.lock().await.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

fn id_key(id: &Value) -> String {
    match id {
        Value::String(s) => format!("s:{s}"),
        other => format!("n:{other}"),
    }
}

async fn dial_stdio(
    cfg: &ServerConfig,
    changed: mpsc::Sender<SchemaEvent>,
    generation: u64,
) -> Result<Connection> {
    let program = cfg.command.clone().context("stdio server has no command")?;
    let mut cmd = Command::new(&program);
    cmd.args(&cfg.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in &cfg.env {
        cmd.env(k, v);
    }
    if let Some(cwd) = &cfg.cwd {
        cmd.current_dir(cwd);
    }
    let mut child = cmd.spawn().with_context(|| format!("starting {program}"))?;
    let stdin = child.stdin.take().context("stdin")?;
    let stdout = child.stdout.take().context("stdout")?;
    let stderr = child.stderr.take();

    let (tx, rx) = mpsc::channel::<Vec<u8>>(64);
    let inner = Arc::new(ConnInner {
        send: tx,
        pending: Mutex::new(HashMap::new()),
        child: Mutex::new(Some(child)),
        closed: AtomicBool::new(false),
    });
    let conn = Connection {
        server: cfg.name.clone(),
        inner: inner.clone(),
        generation,
    };

    spawn_writer(cfg.name.clone(), stdin, rx);
    spawn_stdio_reader(cfg.name.clone(), stdout, inner.clone(), changed, generation);
    if let Some(stderr) = stderr {
        let name = cfg.name.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::debug!(server = %name, "{line}");
            }
        });
    }
    Ok(conn)
}

fn spawn_writer(name: String, mut stdin: tokio::process::ChildStdin, mut rx: mpsc::Receiver<Vec<u8>>) {
    tokio::spawn(async move {
        while let Some(mut bytes) = rx.recv().await {
            if !bytes.ends_with(b"\n") {
                bytes.push(b'\n');
            }
            if stdin.write_all(&bytes).await.is_err() {
                tracing::debug!(server = %name, "stdin closed");
                break;
            }
        }
    });
}

fn spawn_stdio_reader(
    name: String,
    stdout: tokio::process::ChildStdout,
    inner: Arc<ConnInner>,
    changed: mpsc::Sender<SchemaEvent>,
    generation: u64,
) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    if line.trim().is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<Message>(&line) {
                        Ok(msg) => handle_incoming(&name, msg, &inner, &changed, generation).await,
                        Err(_) => {
                            // A server logging on stdout. Agents skip that line too.
                            tracing::debug!(server = %name, "non-json stdout: {line}");
                        }
                    }
                }
                Ok(None) | Err(_) => {
                    inner.closed.store(true, Ordering::SeqCst);
                    fail_pending(&inner, anyhow!("{name}: process exited")).await;
                    let _ = changed.send(SchemaEvent::Closed { server: name.clone(), generation }).await;
                    break;
                }
            }
        }
    });
}

async fn handle_incoming(
    name: &str,
    msg: Message,
    inner: &ConnInner,
    changed: &mpsc::Sender<SchemaEvent>,
    generation: u64,
) {
    if msg.is_response() {
        if let Some(id) = &msg.id {
            let pending = inner.pending.lock().await.remove(&id_key(id));
            if let Some(Pending::Wait(tx)) = pending {
                let _ = tx.send(Ok(msg));
            }
        }
        return;
    }
    let method = msg.method.as_deref().unwrap_or("");
    if method == "notifications/tools/list_changed" {
        let _ = changed
            .send(SchemaEvent::Changed { server: name.to_string(), generation })
            .await;
        return;
    }
    // A request from the server. Answer ping; refuse the rest, as magpie's hub does.
    if let Some(id) = msg.id.clone() {
        let reply = if method == "ping" {
            crate::protocol::ok(id, json!({}))
        } else {
            crate::protocol::err(
                id,
                crate::protocol::RpcError::method_not_found(method),
            )
        };
        if let Ok(bytes) = serde_json::to_vec(&reply) {
            let _ = inner.send.send(bytes).await;
        }
    }
}

async fn fail_pending(inner: &ConnInner, err: anyhow::Error) {
    let pending = std::mem::take(&mut *inner.pending.lock().await);
    for (_, Pending::Wait(tx)) in pending {
        let _ = tx.send(Err(anyhow!(err.to_string())));
    }
}

async fn dial_http(
    cfg: &ServerConfig,
    changed: mpsc::Sender<SchemaEvent>,
    generation: u64,
) -> Result<Connection> {
    let url = cfg.url.clone().context("http server has no url")?;
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(64);
    let inner = Arc::new(ConnInner {
        send: tx,
        pending: Mutex::new(HashMap::new()),
        child: Mutex::new(None),
        closed: AtomicBool::new(false),
    });
    let session = Arc::new(Mutex::new(None::<String>));
    let endpoint = url.clone();
    let headers = cfg.headers.clone();
    let name = cfg.name.clone();
    let reader_inner = inner.clone();
    let reader_changed = changed.clone();

    tokio::spawn(async move {
        while let Some(bytes) = rx.recv().await {
            match http_post(&endpoint, &headers, &session, &bytes).await {
                Ok(HttpReply::Json(text)) => {
                    if let Ok(msg) = serde_json::from_str::<Message>(&text) {
                        handle_incoming(&name, msg, &reader_inner, &reader_changed, generation).await;
                    }
                }
                Ok(HttpReply::Sse(events)) => {
                    for text in events {
                        if let Ok(msg) = serde_json::from_str::<Message>(&text) {
                            handle_incoming(&name, msg, &reader_inner, &reader_changed, generation).await;
                        }
                    }
                }
                // Fail the request this POST carried and keep the loop: each
                // POST is its own exchange, so one refused or dropped POST
                // says nothing about the next. A notification has no one
                // waiting on it.
                Err(e) => {
                    tracing::warn!(server = %name, "http post: {e}");
                    let id = serde_json::from_slice::<Message>(&bytes).ok().and_then(|m| m.id);
                    if let Some(id) = id {
                        let waiting = reader_inner.pending.lock().await.remove(&id_key(&id));
                        if let Some(Pending::Wait(tx)) = waiting {
                            let _ = tx.send(Err(e));
                        }
                    }
                }
            }
        }
    });

    Ok(Connection {
        server: cfg.name.clone(),
        inner,
        generation,
    })
}

enum HttpReply {
    Json(String),
    Sse(Vec<String>),
}

async fn http_post(
    url: &str,
    headers: &std::collections::BTreeMap<String, String>,
    session: &Mutex<Option<String>>,
    body: &[u8],
) -> Result<HttpReply> {
    // Plain HTTP is a short-lived TCP connection. HTTPS needs TLS, so that
    // scheme goes through reqwest; the request is the same either way.
    if url.starts_with("https://") {
        return https_post(url, headers, session, body).await;
    }
    let parsed = parse_http_url(url)?;
    let mut stream = tokio::net::TcpStream::connect((parsed.host.as_str(), parsed.port)).await?;
    let mut req = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n",
        parsed.path, parsed.host_header, body.len()
    );
    if let Some(sid) = session.lock().await.clone() {
        req.push_str(&format!("Mcp-Session-Id: {sid}\r\n"));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await?;
    stream.write_all(body).await?;
    let (status, resp_headers, resp_body) = read_http(&mut stream).await?;
    finish_http(status, resp_headers, &resp_body, session).await
}

/// The same POST over TLS. The session id and the configured headers go on
/// every request: a bearer token has to be on each call, not just the first.
async fn https_post(
    url: &str,
    headers: &std::collections::BTreeMap<String, String>,
    session: &Mutex<Option<String>>,
    body: &[u8],
) -> Result<HttpReply> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("https client")?;
    let mut req = client
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(body.to_vec());
    if let Some(sid) = session.lock().await.clone() {
        req = req.header("mcp-session-id", sid);
    }
    for (k, v) in headers {
        req = req.header(k, v);
    }
    let resp = req.send().await.with_context(|| format!("POST {url}"))?;
    let status = resp.status().as_u16();
    let mut resp_headers = HashMap::new();
    for (k, v) in resp.headers() {
        if let Ok(value) = v.to_str() {
            resp_headers.insert(k.as_str().to_ascii_lowercase(), value.to_string());
        }
    }
    let resp_body = resp.bytes().await.context("reading https body")?;
    finish_http(status, resp_headers, &resp_body, session).await
}

/// A non-2xx is the server refusing the request, and a 401 names the header
/// it wanted. A 2xx is one JSON body or an SSE stream of `data:` events.
async fn finish_http(
    status: u16,
    resp_headers: HashMap<String, String>,
    resp_body: &[u8],
    session: &Mutex<Option<String>>,
) -> Result<HttpReply> {
    if !(200..300).contains(&status) {
        let text = String::from_utf8_lossy(resp_body);
        let challenge = resp_headers.get("www-authenticate").map(String::as_str).unwrap_or("");
        if challenge.is_empty() {
            return Err(anyhow!("HTTP {status}: {text}"));
        }
        return Err(anyhow!("HTTP {status}: {text} ({challenge})"));
    }
    if let Some(sid) = resp_headers.get("mcp-session-id") {
        *session.lock().await = Some(sid.clone());
    }
    let ctype = resp_headers.get("content-type").map(String::as_str).unwrap_or("");
    if ctype.contains("text/event-stream") {
        Ok(HttpReply::Sse(parse_sse(&String::from_utf8_lossy(resp_body))))
    } else {
        Ok(HttpReply::Json(String::from_utf8_lossy(resp_body).into_owned()))
    }
}

struct ParsedUrl {
    host: String,
    port: u16,
    host_header: String,
    path: String,
}

fn parse_http_url(url: &str) -> Result<ParsedUrl> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| anyhow!("not an http url: {url}"))?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let path = format!("/{path}");
    let (host, port) = if let Some((h, p)) = authority.split_once(':') {
        (h.to_string(), p.parse().unwrap_or(80))
    } else {
        (authority.to_string(), 80)
    };
    Ok(ParsedUrl {
        host_header: authority.to_string(),
        host,
        port,
        path,
    })
}

async fn read_http(stream: &mut tokio::net::TcpStream) -> Result<(u16, HashMap<String, String>, Vec<u8>)> {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") && body_complete(&buf) {
            break;
        }
        if buf.len() > 8 * 1024 * 1024 {
            break;
        }
    }
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("truncated http response"))?;
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let body = buf[header_end + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line.split_whitespace().nth(1).unwrap_or("0").parse().unwrap_or(0);
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok((status, headers, body))
}

fn body_complete(buf: &[u8]) -> bool {
    let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let head = String::from_utf8_lossy(&buf[..header_end]);
    let len = head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        if k.eq_ignore_ascii_case("content-length") {
            v.trim().parse::<usize>().ok()
        } else {
            None
        }
    });
    match len {
        // A length says when to stop. No length means the body runs until
        // the server closes, which is what a chunked response does; treating
        // that as already finished returns the headers and then waits on a
        // connection the server is still writing to.
        Some(n) => buf.len() >= header_end + 4 + n,
        None => false,
    }
}

fn parse_sse(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut data = String::new();
    for line in body.split('\n') {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.trim_start());
        } else if line.is_empty() && !data.is_empty() {
            out.push(std::mem::take(&mut data));
        }
    }
    if !data.is_empty() {
        out.push(data);
    }
    out
}

async fn dial_sse(
    cfg: &ServerConfig,
    changed: mpsc::Sender<SchemaEvent>,
    generation: u64,
) -> Result<Connection> {
    // SSE: open the event stream, read the `endpoint` event, then POST
    // there. Implemented as HTTP with the endpoint captured on first event.
    let url = cfg.url.clone().context("sse server has no url")?;
    let parsed = parse_http_url(&url)?;
    let mut stream = tokio::net::TcpStream::connect((parsed.host.as_str(), parsed.port)).await?;
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nAccept: text/event-stream\r\nConnection: keep-alive\r\n\r\n",
        parsed.path, parsed.host_header
    );
    stream.write_all(req.as_bytes()).await?;
    // Read until the endpoint event arrives (bounded).
    let endpoint = read_sse_endpoint(&mut stream, &parsed).await?;
    // Hand the rest of the stream to a reader task after swapping in a
    // connection that posts to `endpoint`. Reuse the HTTP dial with the
    // discovered endpoint as the URL.
    let mut posted = cfg.clone();
    posted.url = Some(endpoint);
    posted.transport = Transport::Http;
    // The GET stream stays open so the server can push list_changed. Read
    // it in the background and forward notifications into `changed`.
    let name = cfg.name.clone();
    let changed_bg = changed.clone();
    tokio::spawn(async move {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        use tokio::io::AsyncReadExt;
        loop {
            match stream.read(&mut tmp).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    let text = String::from_utf8_lossy(&buf);
                    if text.contains("notifications/tools/list_changed") {
                        let _ = changed_bg
                            .send(SchemaEvent::Changed { server: name.clone(), generation })
                            .await;
                        buf.clear();
                    }
                    if buf.len() > 1024 * 1024 {
                        buf.clear();
                    }
                }
            }
        }
    });
    dial_http(&posted, changed, generation).await
}

async fn read_sse_endpoint(stream: &mut tokio::net::TcpStream, base: &ParsedUrl) -> Result<String> {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut tmp))
            .await
            .map_err(|_| anyhow!("sse: no endpoint event"))??;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        let text = String::from_utf8_lossy(&buf);
        for event in parse_sse(&text) {
            if event.starts_with("http://") || event.starts_with("/") {
                if event.starts_with('/') {
                    return Ok(format!("http://{}{}", base.host_header, event));
                }
                return Ok(event);
            }
        }
        // Some servers send `event: endpoint\ndata: /mcp`.
        if let Some(idx) = text.find("data:") {
            let rest = text[idx + 5..].lines().next().unwrap_or("").trim();
            if rest.starts_with('/') {
                return Ok(format!("http://{}{}", base.host_header, rest));
            }
            if rest.starts_with("http://") {
                return Ok(rest.to_string());
            }
        }
    }
    Err(anyhow!("sse: server did not send an endpoint"))
}

/// Generation counter so a replaced backend doesn't apply a late event.
pub fn next_generation() -> u64 {
    static G: AtomicU64 = AtomicU64::new(1);
    G.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_events_split_on_blank_lines() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\ndata: {\"method\":\"notifications/tools/list_changed\"}\n\n";
        let events = parse_sse(body);
        assert_eq!(events.len(), 2);
        assert!(events[1].contains("list_changed"));
    }

    #[test]
    fn list_order_does_not_move_the_fingerprint() {
        let tool = |name: &str| Tool {
            name: name.into(),
            title: None,
            description: None,
            input_schema: Some(json!({"type": "object"})),
            output_schema: None,
            annotations: None,
            meta: None,
        };
        let a = ListedTools::from_tools(vec![tool("a"), tool("b")]);
        let b = ListedTools::from_tools(vec![tool("b"), tool("a")]);
        assert_eq!(a.fingerprint, b.fingerprint);
    }

    #[test]
    fn fingerprint_moves_when_a_property_is_added() {
        let a = ListedTools::from_tools(vec![Tool {
            name: "echo".into(),
            title: None,
            description: None,
            input_schema: Some(json!({"type": "object"})),
            output_schema: None,
            annotations: None,
            meta: None,
        }]);
        let b = ListedTools::from_tools(vec![Tool {
            name: "echo".into(),
            title: None,
            description: None,
            input_schema: Some(json!({"type": "object", "properties": {"text": {"type": "string"}}})),
            output_schema: None,
            annotations: None,
            meta: None,
        }]);
        assert_ne!(a.fingerprint, b.fingerprint);
    }
}
