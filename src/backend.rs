//! One connection to one MCP server.
//!
//! Stdio is a child process speaking newline-delimited JSON-RPC, the same
//! shape magpie's hub uses (`dialStdio` in `internal/library/mcp_hub.go`).
//! HTTP is Streamable HTTP: POST a JSON-RPC message, read either a single
//! JSON body or an SSE stream of `data:` events. After `initialize`, a GET
//! on the same URL holds the server's own event stream open, so a
//! `notifications/tools/list_changed` sent outside any request arrives.
//! SSE is the older transport: GET the event stream, POST each request to
//! the endpoint the server names, and read the answers from the stream.
//! Both go through reqwest on rustls, so `http://` and `https://` are the
//! same code.
//!
//! A `notifications/tools/list_changed` from the server, or a `tools/list`
//! whose fingerprint differs from the one we cached, is reported upward so
//! every connected client can be told.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use anyhow::Context;
use anyhow::Result;
use serde_json::json;
use serde_json::Value;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::process::Child;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::sync::Mutex;
use tokio::sync::Notify;
use tokio::task::JoinSet;

use crate::cli_provider::ProviderManifest;
use crate::cli_provider::{self};
use crate::config::ServerConfig;
use crate::config::Transport;
use crate::enhance::CancelledError;
use crate::protocol::Message;
use crate::protocol::RpcError;
use crate::protocol::Tool;
use crate::protocol::ToolList;
use crate::protocol::{self};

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
    /// Optional upstream `icons` metadata keyed by backend tool name.
    pub icons: HashMap<String, Value>,
}

impl ListedTools {
    pub fn from_tools(tools: Vec<Tool>) -> Self {
        Self::from_tools_with_icons(tools, HashMap::new())
    }

    pub fn from_tools_with_icons(tools: Vec<Tool>, icons: HashMap<String, Value>) -> Self {
        let fingerprint = fingerprint_of(&tools);
        Self {
            tools,
            fingerprint,
            icons,
        }
    }
}

pub fn fingerprint_of(tools: &[Tool]) -> String {
    use sha2::Digest;
    use sha2::Sha256;
    let mut keys: Vec<String> = tools.iter().map(Tool::key).collect();
    keys.sort();
    protocol::hex(&Sha256::digest(keys.join("\n").as_bytes()))
}

enum Pending {
    Wait(oneshot::Sender<Result<Message>>),
}

struct ConnInner {
    send: mpsc::Sender<Vec<u8>>,
    /// HTTP only: the queue `send` writes, so a timed-out request can be
    /// taken out before its POST starts. `None` for stdio and SSE, whose
    /// bytes are written as they arrive and cannot be unsent. Also how a
    /// 404 forgets the session id the standing GET would otherwise resend.
    http: Option<HttpQueue>,
    pending: Mutex<HashMap<String, Pending>>,
    child: Mutex<Option<Child>>,
    /// Set once `initialize` has been answered. The standing GET waits for
    /// it, so it carries the session id the server handed out.
    ready: Notify,
    /// True once the connection is shut down or dropped. Stream readers
    /// hold `ConnInner` too, so this, not the last `Arc`, is what stops them.
    stop: watch::Sender<bool>,
    /// Set when the stdio process exits or the SSE stream ends, before the
    /// pending requests are failed, so a request sent after that fails at
    /// once instead of waiting out its timeout.
    closed: AtomicBool,
}

impl ConnInner {
    fn new(send: mpsc::Sender<Vec<u8>>, child: Option<Child>) -> Arc<Self> {
        Arc::new(Self {
            send,
            http: None,
            pending: Mutex::new(HashMap::new()),
            child: Mutex::new(child),
            ready: Notify::new(),
            stop: watch::channel(false).0,
            closed: AtomicBool::new(false),
        })
    }
}

struct CliState {
    cfg: ServerConfig,
    manifest: Mutex<Option<ProviderManifest>>,
    closed: AtomicBool,
}

enum ConnTransport {
    Rpc(Arc<ConnInner>),
    Cli(Arc<CliState>),
}

/// A live session with one backend. `generation` tells a connection apart
/// from the one that replaced it: the reader tasks tag their events with
/// it, and the pool ignores an event from a connection it no longer holds.
pub struct Connection {
    server: String,
    transport: ConnTransport,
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
            Transport::Cli => dial_cli(cfg, generation),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The process behind this connection has exited.
    pub fn is_closed(&self) -> bool {
        match &self.transport {
            ConnTransport::Rpc(inner) => inner.closed.load(Ordering::SeqCst),
            ConnTransport::Cli(cli) => cli.closed.load(Ordering::SeqCst),
        }
    }

    pub async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value> {
        self.request_cancellable(method, params, timeout, None)
            .await
    }

    pub async fn request_cancellable(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
        cancel_rx: Option<oneshot::Receiver<()>>,
    ) -> Result<Value> {
        let ConnTransport::Rpc(inner) = &self.transport else {
            anyhow::bail!(
                "{}: cli provider does not accept JSON-RPC {method}",
                self.server
            );
        };
        let id = next_id();
        let msg = Message::request(id.clone(), method, params);
        let raw = serde_json::to_vec(&msg)?;
        let (tx, rx) = oneshot::channel();
        let key = id_key(&id);
        {
            let mut pending = inner.pending.lock().await;
            pending.insert(key.clone(), Pending::Wait(tx));
            if self.is_closed() {
                pending.remove(&key);
                return Err(anyhow!("{}: process exited", self.server));
            }
        }
        inner
            .send
            .send(raw)
            .await
            .map_err(|_| anyhow!("{}: connection closed", self.server))?;

        let waited = if let Some(cancel) = cancel_rx {
            tokio::select! {
                res = tokio::time::timeout(timeout, rx) => Some(res),
                _ = cancel => None,
            }
        } else {
            Some(tokio::time::timeout(timeout, rx).await)
        };

        let reply = match waited {
            None => {
                inner.pending.lock().await.remove(&key);
                if let Some(http) = &inner.http {
                    http.cancel(&key).await;
                }
                let _ = self
                    .notify(
                        "notifications/cancelled",
                        Some(json!({"requestId": id, "reason": "cancelled by client"})),
                    )
                    .await;
                return Err(CancelledError {
                    server: self.server.clone(),
                    operation: method.to_string(),
                }
                .into());
            }
            Some(Ok(reply)) => reply.map_err(|_| {
                anyhow!(
                    "{}: connection closed while waiting for {method}",
                    self.server
                )
            })?,
            // The deadline passed and nobody answered. Drop the pending
            // entry so the worker that still holds the POST does not
            // deliver the reply to a caller that already gave up.
            Some(Err(_)) => {
                inner.pending.lock().await.remove(&key);
                // Still queued: take it out, so the POST never starts. Already
                // on the wire: nothing can unsend it, and the reply finds no
                // one waiting.
                if let Some(http) = &inner.http {
                    http.cancel(&key).await;
                }
                return Err(anyhow!(
                    "{}: {method} did not answer in {}s",
                    self.server,
                    timeout.as_secs()
                ));
            }
        };
        // The worker reports its own failure, a 401 included, through the
        // same channel. Kept as it arrived: the pool reads the status off
        // the `HttpRefusal`, and rebuilding it from the text would drop that.
        if reply.as_ref().is_err_and(|e| {
            e.downcast_ref::<HttpRefusal>()
                .is_some_and(|r| r.status == 404)
        }) {
            // The server forgot the session. Close the connection so the
            // pool dials again, and forget the id so a standing GET that is
            // still winding down cannot hand it to the next one.
            self.shutdown().await;
            self.forget_session().await;
        }
        let reply = reply?;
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
        let ConnTransport::Rpc(inner) = &self.transport else {
            return Ok(());
        };
        let msg = Message::notification(method, params);
        let raw = serde_json::to_vec(&msg)?;
        inner
            .send
            .send(raw)
            .await
            .map_err(|_| anyhow!("{}: connection closed", self.server))
    }

    pub async fn initialize(&self, timeout: Duration) -> Result<Value> {
        let ConnTransport::Rpc(inner) = &self.transport else {
            return Ok(json!({
                "protocolVersion": cli_provider::PROTOCOL_V1,
                "serverInfo": {"name": self.server, "version": "1"}
            }));
        };
        let result = self
            .request(
                "initialize",
                Some(json!({
                    "protocolVersion": protocol::PROTOCOL_VERSION,
                    "capabilities": {"tools": {"listChanged": true}},
                    "clientInfo": {"name": "loom", "version": env!("CARGO_PKG_VERSION")}
                })),
                timeout,
            )
            .await?;
        // Best-effort. A server that doesn't want the notification still works.
        let _ = self
            .notify("notifications/initialized", Some(json!({})))
            .await;
        inner.ready.notify_one();
        Ok(result)
    }

    /// Every page of `tools/list`.
    pub async fn list_tools(&self, timeout: Duration) -> Result<ListedTools> {
        if let ConnTransport::Cli(cli) = &self.transport {
            let manifest = cli_provider::discover(&cli.cfg, timeout).await?;
            let listed = manifest.tools.clone();
            *cli.manifest.lock().await = Some(manifest);
            return Ok(listed);
        }
        let mut all = Vec::new();
        let mut icons = HashMap::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOL_PAGES {
            let params = cursor.as_ref().map(|c| json!({"cursor": c}));
            let result = self.request("tools/list", params, timeout).await?;
            let (page, page_icons) = parse_tool_page(&self.server, &result)?;
            all.extend(page.tools);
            icons.extend(page_icons);
            match page.next_cursor {
                Some(next) if Some(&next) != cursor.as_ref() && !next.is_empty() => {
                    cursor = Some(next)
                }
                _ => break,
            }
        }
        Ok(ListedTools::from_tools_with_icons(all, icons))
    }

    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        timeout: Duration,
    ) -> Result<Value> {
        self.call_tool_cancellable(name, arguments, timeout, None)
            .await
    }

    pub async fn call_tool_cancellable(
        &self,
        name: &str,
        arguments: Value,
        timeout: Duration,
        cancel_rx: Option<oneshot::Receiver<()>>,
    ) -> Result<Value> {
        self.call_tool_with_context(&self.server, name, arguments, timeout, cancel_rx)
            .await
    }

    /// Invoke one tool while passing the exposed logical server name as
    /// context (used by `loom-provider/v1` CLI providers, especially when
    /// merged into a target logical server via `mergeInto`).
    pub async fn call_tool_with_context(
        &self,
        exposed_server: &str,
        name: &str,
        arguments: Value,
        timeout: Duration,
        cancel_rx: Option<oneshot::Receiver<()>>,
    ) -> Result<Value> {
        if let ConnTransport::Cli(cli) = &self.transport {
            return cli_provider::call_tool(
                &cli.cfg,
                exposed_server,
                name,
                arguments,
                timeout,
                cancel_rx,
            )
            .await;
        }
        self.request_cancellable(
            "tools/call",
            Some(json!({"name": name, "arguments": arguments})),
            timeout,
            cancel_rx,
        )
        .await
    }

    async fn cli_manifest(&self, cli: &CliState, timeout: Duration) -> Result<ProviderManifest> {
        if let Some(existing) = cli.manifest.lock().await.clone() {
            return Ok(existing);
        }
        let manifest = cli_provider::discover(&cli.cfg, timeout).await?;
        *cli.manifest.lock().await = Some(manifest.clone());
        Ok(manifest)
    }

    /// Every page of `resources/list`. A server that does not implement
    /// resources (`-32601`) yields an empty list instead of failing the hub.
    pub async fn list_resources(&self, timeout: Duration) -> Result<Vec<Value>> {
        if let ConnTransport::Cli(cli) = &self.transport {
            return Ok(self.cli_manifest(cli, timeout).await?.resources);
        }
        self.list_paginated("resources/list", "resources", timeout)
            .await
    }

    /// Every page of `resources/templates/list`.
    pub async fn list_resource_templates(&self, timeout: Duration) -> Result<Vec<Value>> {
        if let ConnTransport::Cli(cli) = &self.transport {
            return Ok(self.cli_manifest(cli, timeout).await?.resource_templates);
        }
        self.list_paginated("resources/templates/list", "resourceTemplates", timeout)
            .await
    }

    pub async fn read_resource(&self, uri: &str, timeout: Duration) -> Result<Value> {
        if matches!(&self.transport, ConnTransport::Cli(_)) {
            anyhow::bail!(
                "{}: cli provider does not support resources/read",
                self.server
            );
        }
        self.request("resources/read", Some(json!({"uri": uri})), timeout)
            .await
    }

    /// Every page of `prompts/list`.
    pub async fn list_prompts(&self, timeout: Duration) -> Result<Vec<Value>> {
        if let ConnTransport::Cli(cli) = &self.transport {
            return Ok(self.cli_manifest(cli, timeout).await?.prompts);
        }
        self.list_paginated("prompts/list", "prompts", timeout)
            .await
    }

    pub async fn get_prompt(
        &self,
        name: &str,
        arguments: Option<Value>,
        timeout: Duration,
    ) -> Result<Value> {
        if matches!(&self.transport, ConnTransport::Cli(_)) {
            anyhow::bail!("{}: cli provider does not support prompts/get", self.server);
        }
        let mut params = json!({"name": name});
        if let Some(args) = arguments {
            params["arguments"] = args;
        }
        self.request("prompts/get", Some(params), timeout).await
    }

    pub async fn complete(&self, params: Value, timeout: Duration) -> Result<Value> {
        if matches!(&self.transport, ConnTransport::Cli(_)) {
            anyhow::bail!(
                "{}: cli provider does not support completion/complete",
                self.server
            );
        }
        self.request("completion/complete", Some(params), timeout)
            .await
    }

    async fn list_paginated(
        &self,
        method: &str,
        field: &str,
        timeout: Duration,
    ) -> Result<Vec<Value>> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOL_PAGES {
            let params = cursor.as_ref().map(|c| json!({"cursor": c}));
            let result = match self.request(method, params, timeout).await {
                Ok(r) => r,
                Err(e) if is_method_not_found(&e) => return Ok(Vec::new()),
                Err(e) => return Err(e),
            };
            if let Some(items) = result.get(field).and_then(Value::as_array) {
                all.extend(items.iter().cloned());
            }
            match result.get("nextCursor").and_then(Value::as_str) {
                Some(next) if Some(next) != cursor.as_deref() && !next.is_empty() => {
                    cursor = Some(next.to_string());
                }
                _ => break,
            }
        }
        Ok(all)
    }

    /// Forget the session id the server handed out. The next request on
    /// this connection starts a new one. Used when the server answered 404.
    pub async fn forget_session(&self) {
        if let ConnTransport::Rpc(inner) = &self.transport {
            if let Some(http) = &inner.http {
                http.forget_session().await;
            }
        }
    }

    pub async fn shutdown(&self) {
        match &self.transport {
            ConnTransport::Rpc(inner) => {
                inner.closed.store(true, Ordering::SeqCst);
                inner.stop.send_replace(true);
                if let Some(mut child) = inner.child.lock().await.take() {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                }
            }
            ConnTransport::Cli(cli) => {
                cli.closed.store(true, Ordering::SeqCst);
            }
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let ConnTransport::Rpc(inner) = &self.transport {
            inner.stop.send_replace(true);
        }
    }
}

fn dial_cli(cfg: &ServerConfig, generation: u64) -> Result<Connection> {
    if cfg.command.as_deref().unwrap_or("").is_empty() {
        anyhow::bail!("cli provider {} has no command", cfg.name);
    }
    Ok(Connection {
        server: cfg.name.clone(),
        transport: ConnTransport::Cli(Arc::new(CliState {
            cfg: cfg.clone(),
            manifest: Mutex::new(None),
            closed: AtomicBool::new(false),
        })),
        generation,
    })
}

fn is_method_not_found(err: &anyhow::Error) -> bool {
    err.downcast_ref::<RpcError>()
        .is_some_and(|rpc| rpc.code == -32601)
}

/// One page of `tools/list`. A tool with no name is skipped and reported;
/// a page that is not a list at all is a failure, so the caller keeps the
/// list it already had instead of storing an empty one.
fn parse_tool_page(server: &str, result: &Value) -> Result<(ToolList, HashMap<String, Value>)> {
    let tools = result
        .get("tools")
        .context(format!("{server}: tools/list returned no tools array"))?;
    let entries = tools
        .as_array()
        .with_context(|| format!("{server}: tools/list returned no tools array"))?;
    let mut page = ToolList {
        tools: Vec::new(),
        next_cursor: None,
    };
    let mut icons = HashMap::new();
    let mut skipped = 0usize;
    for entry in entries {
        match serde_json::from_value::<Tool>(entry.clone()) {
            Ok(tool) if !tool.name.is_empty() => {
                if let Some(ic) = entry.get("icons").filter(|v| v.is_array()) {
                    icons.insert(tool.name.clone(), ic.clone());
                }
                page.tools.push(tool);
            }
            _ => {
                skipped += 1;
                tracing::warn!(server = %server, "skipping a tool with no name: {entry}");
            }
        }
    }
    // Every tool was unreadable. Storing nothing would wipe the list the
    // server had, so this is a failure and the previous list stays.
    if page.tools.is_empty() && skipped > 0 {
        anyhow::bail!("{server}: tools/list had {skipped} tool(s) and none had a name");
    }
    page.next_cursor = result
        .get("nextCursor")
        .and_then(|c| c.as_str())
        .map(str::to_string);
    Ok((page, icons))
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
    let inner = ConnInner::new(tx, Some(child));
    let conn = Connection {
        server: cfg.name.clone(),
        transport: ConnTransport::Rpc(inner.clone()),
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

fn spawn_writer(
    name: String,
    mut stdin: tokio::process::ChildStdin,
    mut rx: mpsc::Receiver<Vec<u8>>,
) {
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
                    let _ = changed
                        .send(SchemaEvent::Closed {
                            server: name.clone(),
                            generation,
                        })
                        .await;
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
            .send(SchemaEvent::Changed {
                server: name.to_string(),
                generation,
            })
            .await;
        return;
    }
    // A request from the server. Answer ping; refuse the rest, as magpie's hub does.
    if let Some(id) = msg.id.clone() {
        let reply = if method == "ping" {
            protocol::ok(id, json!({}))
        } else {
            protocol::err(id, RpcError::method_not_found(method))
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

/// The session id the server handed out, with a generation. A response
/// that arrived before `clear` cannot write its id back: its generation
/// no longer matches. That is what stops the standing GET, which reopens
/// on its own, from restoring an id a 404 just forgot.
struct SessionId {
    inner: Mutex<(u64, Option<String>)>,
    ready: Notify,
}

impl SessionId {
    fn new() -> Self {
        Self {
            inner: Mutex::new((0, None)),
            ready: Notify::new(),
        }
    }

    async fn get(&self) -> Option<String> {
        self.inner.lock().await.1.clone()
    }

    async fn set(&self, generation: u64, id: String) {
        let mut guard = self.inner.lock().await;
        if guard.0 == generation {
            guard.1 = Some(id);
            drop(guard);
            self.ready.notify_waiters();
        }
    }

    async fn generation(&self) -> u64 {
        self.inner.lock().await.0
    }

    async fn clear(&self) {
        let mut guard = self.inner.lock().await;
        guard.0 += 1;
        guard.1 = None;
    }

    /// Resolves once a session id has been stored. The standing GET waits
    /// for this, so it does not open before `initialize` and learn an id
    /// from a server that answers the GET with the previous session.
    async fn established(&self) {
        loop {
            if self.inner.lock().await.1.is_some() {
                return;
            }
            self.ready.notified().await;
        }
    }
}

/// One client per connection, so its POSTs reuse a kept-alive connection
/// and, for `https://`, a TLS session already negotiated. No overall
/// timeout: the standing GET is meant to stay open. A single POST is
/// bounded in `http_post`, so one that never answers cannot hold a
/// connection the next call needs.
fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .pool_max_idle_per_host(8)
        .build()
        .context("http client")
}

/// Longer than any `callSecs` a config accepts, and shorter than forever.
/// A POST that outlives the caller is dropped with the task that sent it;
/// this only bounds one whose caller is still waiting. It is not on the
/// client: the standing GET has to stay open.
const POST_DEADLINE: Duration = Duration::from_secs(120);

async fn dial_http(
    cfg: &ServerConfig,
    changed: mpsc::Sender<SchemaEvent>,
    generation: u64,
) -> Result<Connection> {
    let url = cfg.url.clone().context("http server has no url")?;
    // A client per connection. The shared pool would hand the next dial
    // the TCP connection the previous one was still using, and the server
    // would keep the session it had already expired.
    let client = http_client()?;
    // The POST worker and the standing GET of this connection share one
    // session id. A later connection gets its own, so a GET that is still
    // winding down on the old one cannot hand its id to the new one.
    let session = Arc::new(SessionId::new());
    let conn = post_worker(
        cfg,
        &url,
        client.clone(),
        session.clone(),
        changed.clone(),
        generation,
    );
    let ConnTransport::Rpc(inner) = &conn.transport else {
        unreachable!("post_worker always constructs Rpc transport");
    };
    tokio::spawn(standing_get(
        cfg.name.clone(),
        client,
        url,
        cfg.headers.clone(),
        session,
        inner.clone(),
        changed,
        generation,
    ));
    Ok(conn)
}

/// Every message the connection sends is one POST to `endpoint`. What the
/// reply carries, an answer or a notification, is handled as it arrives.
fn post_worker(
    cfg: &ServerConfig,
    endpoint: &str,
    client: reqwest::Client,
    session: Arc<SessionId>,
    changed: mpsc::Sender<SchemaEvent>,
    generation: u64,
) -> Connection {
    let (tx, rx) = mpsc::channel::<Vec<u8>>(64);
    let queued = HttpQueue::new(rx, session.clone());
    let mut inner = ConnInner::new(tx, None);
    // The same queue the worker reads, so a timeout can pull its message
    // out before the POST starts.
    {
        let inner = Arc::get_mut(&mut inner).expect("just created");
        inner.http = Some(queued.clone());
    }
    let endpoint = endpoint.to_string();
    let headers = cfg.headers.clone();
    let name = cfg.name.clone();
    let reader_inner = inner.clone();
    let reader_changed = changed.clone();
    let queued = queued.clone();

    // One task per POST. The next message is sent while the previous POST
    // is still unanswered, so a slow tool does not hold the one after it.
    // A caller that gave up pulls its message out of `queued` before this
    // reads it, so the POST never starts.
    tokio::spawn(async move {
        let mut posts = JoinSet::new();
        loop {
            tokio::select! {
                bytes = queued.recv() => {
                    let Some(bytes) = bytes else { break };
                    let client = client.clone();
                    let endpoint = endpoint.clone();
                    let headers = headers.clone();
                    let session = session.clone();
                    let inner = reader_inner.clone();
                    let changed = reader_changed.clone();
                    let name = name.clone();
                    posts.spawn(async move {
                        post_one(&client, &endpoint, &headers, &session, &bytes, &name, &inner, &changed, generation).await;
                    });
                }
                Some(joined) = posts.join_next(), if !posts.is_empty() => {
                    if let Err(e) = joined {
                        tracing::warn!(server = %name, "http post task: {e}");
                    }
                }
            }
        }
    });

    Connection {
        server: cfg.name.clone(),
        transport: ConnTransport::Rpc(inner),
        generation,
    }
}

enum HttpReply {
    Json(String),
    Sse(Vec<String>),
}

/// The messages waiting for a POST, shared by the worker and by a caller
/// that timed out. `cancel` pulls one out so its POST never starts.
#[derive(Clone)]
struct HttpQueue {
    inner: Arc<Mutex<HttpQueueInner>>,
    session: Arc<SessionId>,
}

struct HttpQueueInner {
    rx: mpsc::Receiver<Vec<u8>>,
    held: VecDeque<Vec<u8>>,
    closed: bool,
}

impl HttpQueue {
    fn new(rx: mpsc::Receiver<Vec<u8>>, session: Arc<SessionId>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HttpQueueInner {
                rx,
                held: VecDeque::new(),
                closed: false,
            })),
            session,
        }
    }

    async fn forget_session(&self) {
        self.session.clear().await;
    }

    /// The next message whose caller is still waiting. `None` once the
    /// connection has stopped sending and the queue is empty.
    async fn recv(&self) -> Option<Vec<u8>> {
        let mut inner = self.inner.lock().await;
        loop {
            if let Some(bytes) = inner.held.pop_front() {
                return Some(bytes);
            }
            if inner.closed {
                return None;
            }
            match inner.rx.recv().await {
                Some(bytes) => return Some(bytes),
                None => inner.closed = true,
            }
        }
    }

    /// Drop the queued request `key` names. A request the worker already
    /// took is on the wire, and this does not touch it. Runs on the
    /// caller's task: a spawned task would race the worker for the lock
    /// and could lose, which is the late delivery this exists to stop.
    async fn cancel(&self, key: &str) {
        let mut inner = self.inner.lock().await;
        while let Ok(bytes) = inner.rx.try_recv() {
            inner.held.push_back(bytes);
        }
        let mut kept = VecDeque::new();
        while let Some(bytes) = inner.held.pop_front() {
            let id = serde_json::from_slice::<Message>(&bytes)
                .ok()
                .and_then(|m| m.id);
            if id.as_ref().map(id_key).as_deref() == Some(key) {
                continue;
            }
            kept.push_back(bytes);
        }
        inner.held = kept;
    }
}

/// Send one POST and hand back whatever it carried. A reply whose caller
/// already gave up finds no one in `pending`, and is ignored.
#[allow(clippy::too_many_arguments)]
async fn post_one(
    client: &reqwest::Client,
    endpoint: &str,
    headers: &std::collections::BTreeMap<String, String>,
    session: &SessionId,
    bytes: &[u8],
    name: &str,
    inner: &ConnInner,
    changed: &mpsc::Sender<SchemaEvent>,
    generation: u64,
) {
    match http_post(client, endpoint, headers, session, bytes).await {
        Ok(HttpReply::Json(text)) => {
            if let Ok(msg) = serde_json::from_str::<Message>(&text) {
                handle_incoming(name, msg, inner, changed, generation).await;
            }
        }
        Ok(HttpReply::Sse(events)) => {
            for text in events {
                if let Ok(msg) = serde_json::from_str::<Message>(&text) {
                    handle_incoming(name, msg, inner, changed, generation).await;
                }
            }
        }
        // Fail the request this POST carried. Each POST is its own
        // exchange, so one refused or dropped POST says nothing about the
        // next. A notification has no one waiting on it.
        Err(e) => {
            tracing::warn!(server = %name, "http post: {e}");
            let id = serde_json::from_slice::<Message>(bytes)
                .ok()
                .and_then(|m| m.id);
            if let Some(id) = id {
                let waiting = inner.pending.lock().await.remove(&id_key(&id));
                if let Some(Pending::Wait(tx)) = waiting {
                    let _ = tx.send(Err(e));
                }
            }
        }
    }
}

/// One POST. The session id and the configured headers go on every
/// request: a bearer token has to be on each call, not just the first.
async fn http_post(
    client: &reqwest::Client,
    url: &str,
    headers: &std::collections::BTreeMap<String, String>,
    session: &SessionId,
    body: &[u8],
) -> Result<HttpReply> {
    let mut req = client
        .post(url)
        .timeout(POST_DEADLINE)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", protocol::PROTOCOL_VERSION)
        .body(body.to_vec());
    // Read before the request leaves. A 404 that clears the session while
    // this POST is in flight must not have its id written back by the
    // response, so the generation is the one from before the send.
    let generation = session.generation().await;
    // `initialize` starts a session, so it never carries the previous one.
    // A standing GET that learned the old id would otherwise put it on the
    // first request of a connection that dialed to replace it.
    let initializing = serde_json::from_slice::<Message>(body)
        .ok()
        .and_then(|m| m.method)
        .as_deref()
        == Some("initialize");
    let sid_now = session.get().await;
    if !initializing {
        if let Some(sid) = sid_now {
            req = req.header("mcp-session-id", sid);
        }
    }
    for (k, v) in headers {
        req = req.header(k, v);
    }
    let resp = req.send().await.with_context(|| format!("POST {url}"))?;
    let status = resp.status().as_u16();
    let resp_headers = header_map(&resp);
    let resp_body = resp.bytes().await.context("reading http body")?;
    finish_http(status, resp_headers, &resp_body, session, generation).await
}

fn header_map(resp: &reqwest::Response) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (k, v) in resp.headers() {
        if let Ok(value) = v.to_str() {
            out.insert(k.as_str().to_ascii_lowercase(), value.to_string());
        }
    }
    out
}

/// A non-2xx is the server refusing the request, and a 401 names the header
/// it wanted. A 2xx is one JSON body or an SSE stream of `data:` events.
async fn finish_http(
    status: u16,
    resp_headers: HashMap<String, String>,
    resp_body: &[u8],
    session: &SessionId,
    generation: u64,
) -> Result<HttpReply> {
    if !(200..300).contains(&status) {
        return Err(refused(status, &resp_headers, resp_body));
    }
    if let Some(sid) = resp_headers.get("mcp-session-id") {
        session.set(generation, sid.clone()).await;
    }
    let ctype = resp_headers
        .get("content-type")
        .map(String::as_str)
        .unwrap_or("");
    if ctype.contains("text/event-stream") {
        Ok(HttpReply::Sse(parse_sse(&String::from_utf8_lossy(
            resp_body,
        ))))
    } else {
        Ok(HttpReply::Json(
            String::from_utf8_lossy(resp_body).into_owned(),
        ))
    }
}

/// A backend refused the HTTP request. `status` is what the pool matches
/// on: a 401 refreshes, a 404 drops the connection. The text stays what
/// callers already see.
#[derive(Debug)]
pub struct HttpRefusal {
    pub status: u16,
    pub message: String,
    /// The `www-authenticate` challenge, when the server sent one. The
    /// refresh decision reads this rather than the message: the message
    /// wraps the challenge in parentheses, and a body that happens to
    /// contain one would read as a challenge.
    pub challenge: Option<String>,
}

impl std::fmt::Display for HttpRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HttpRefusal {}

/// The error for a non-2xx. The refresh decision reads the status, and the
/// text keeps the challenge in parentheses so a log says which header the
/// server wanted.
fn refused(status: u16, resp_headers: &HashMap<String, String>, resp_body: &[u8]) -> anyhow::Error {
    let text = String::from_utf8_lossy(resp_body);
    let challenge = resp_headers
        .get("www-authenticate")
        .map(String::as_str)
        .unwrap_or("");
    let message = if challenge.is_empty() {
        format!("HTTP {status}: {text}")
    } else {
        format!("HTTP {status}: {text} ({challenge})")
    };
    let challenge = (!challenge.is_empty()).then(|| challenge.to_string());
    anyhow!(HttpRefusal {
        status,
        message,
        challenge
    })
}

/// One server-sent event. `event` is empty when the server named none,
/// which the SSE spec reads as `message`.
#[derive(Debug, PartialEq)]
struct SseEvent {
    event: String,
    data: String,
}

/// Server-sent events, fed bytes as they arrive. A read can end anywhere,
/// inside a line or between its `\r` and `\n`, so the partial line is
/// kept until the rest comes. An event is its fields up to a blank line.
#[derive(Default)]
struct SseParser {
    line: Vec<u8>,
    event: String,
    data: String,
}

impl SseParser {
    fn push(&mut self, bytes: &[u8], out: &mut VecDeque<SseEvent>) {
        for &b in bytes {
            if b == b'\n' {
                let mut line = std::mem::take(&mut self.line);
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                self.field(&String::from_utf8_lossy(&line), out);
            } else {
                self.line.push(b);
            }
        }
    }

    /// A body that has ended. Its last event counts without the blank line.
    fn finish(&mut self, out: &mut VecDeque<SseEvent>) {
        if !self.line.is_empty() {
            self.push(b"\n", out);
        }
        self.field("", out);
    }

    fn field(&mut self, line: &str, out: &mut VecDeque<SseEvent>) {
        if line.is_empty() {
            let event = std::mem::take(&mut self.event);
            let data = std::mem::take(&mut self.data);
            // An event with no `data:` line is not dispatched.
            if let Some(data) = data.strip_suffix('\n') {
                out.push_back(SseEvent {
                    event,
                    data: data.to_string(),
                });
            }
            return;
        }
        // A line starting with `:` is a comment: its field name is empty.
        let (name, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match name {
            "event" => self.event = value.to_string(),
            "data" => {
                self.data.push_str(value);
                self.data.push('\n');
            }
            _ => {}
        }
    }
}

/// The `data` of every event in a whole body, such as a POST answered
/// as `text/event-stream`.
fn parse_sse(body: &str) -> Vec<String> {
    let mut parser = SseParser::default();
    let mut out = VecDeque::new();
    parser.push(body.as_bytes(), &mut out);
    parser.finish(&mut out);
    out.into_iter().map(|e| e.data).collect()
}

/// An open `text/event-stream` response, read one event at a time.
struct EventStream {
    resp: reqwest::Response,
    parser: SseParser,
    queued: VecDeque<SseEvent>,
}

impl EventStream {
    /// `None` once the server closes the stream.
    async fn next(&mut self) -> Result<Option<SseEvent>> {
        loop {
            if let Some(event) = self.queued.pop_front() {
                return Ok(Some(event));
            }
            let Some(chunk) = self.resp.chunk().await.context("reading event stream")? else {
                return Ok(None);
            };
            self.parser.push(&chunk, &mut self.queued);
        }
    }
}

/// GET an event stream. `None` is a server with no stream to offer: a
/// 405, which is how Streamable HTTP says so, or a 2xx that is not
/// `text/event-stream`.
async fn open_events(req: reqwest::RequestBuilder, url: &str) -> Result<Option<EventStream>> {
    let resp = req
        .header("accept", "text/event-stream")
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    let status = resp.status().as_u16();
    if status == 405 {
        return Ok(None);
    }
    let headers = header_map(&resp);
    if !(200..300).contains(&status) {
        let body = resp.bytes().await.unwrap_or_default();
        return Err(refused(status, &headers, &body));
    }
    if !headers
        .get("content-type")
        .is_some_and(|c| c.contains("text/event-stream"))
    {
        return Ok(None);
    }
    Ok(Some(EventStream {
        resp,
        parser: SseParser::default(),
        queued: VecDeque::new(),
    }))
}

/// Hand each `message` event to `handle_incoming` until the stream ends.
/// `false` means the connection was stopped first.
async fn pump(
    name: &str,
    events: &mut EventStream,
    inner: &ConnInner,
    changed: &mpsc::Sender<SchemaEvent>,
    generation: u64,
    stop: &mut watch::Receiver<bool>,
) -> bool {
    loop {
        let next = tokio::select! {
            next = events.next() => next,
            _ = stopped(stop) => return false,
        };
        match next {
            Ok(Some(event)) => {
                if !(event.event.is_empty() || event.event == "message") {
                    continue;
                }
                match serde_json::from_str::<Message>(&event.data) {
                    Ok(msg) => handle_incoming(name, msg, inner, changed, generation).await,
                    Err(_) => tracing::debug!(server = %name, "non-json event: {}", event.data),
                }
            }
            Ok(None) => return true,
            Err(e) => {
                tracing::debug!(server = %name, "{e}");
                return true;
            }
        }
    }
}

async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|s| *s).await;
}

/// The server's own stream on a Streamable HTTP connection. A
/// `notifications/tools/list_changed` the server sends outside any request
/// arrives here; without it, loom only learns at the next `tools/list`.
/// Opened once `initialize` is answered, so it carries the session id.
/// Reopened when the server closes it, and given up on a 405: that server
/// has no stream to hold.
#[allow(clippy::too_many_arguments)]
async fn standing_get(
    name: String,
    client: reqwest::Client,
    url: String,
    headers: std::collections::BTreeMap<String, String>,
    session: Arc<SessionId>,
    inner: Arc<ConnInner>,
    changed: mpsc::Sender<SchemaEvent>,
    generation: u64,
) {
    let mut stop = inner.stop.subscribe();
    tokio::select! {
        _ = inner.ready.notified() => {}
        _ = stopped(&mut stop) => return,
    }
    tokio::select! {
        _ = session.established() => {}
        _ = stopped(&mut stop) => return,
    }
    let mut wait = Duration::from_secs(1);
    loop {
        let mut req = client
            .get(&url)
            .header("mcp-protocol-version", protocol::PROTOCOL_VERSION);
        if let Some(sid) = session.get().await {
            req = req.header("mcp-session-id", sid);
        }
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        let opened = tokio::select! {
            opened = open_events(req, &url) => opened,
            _ = stopped(&mut stop) => return,
        };
        match opened {
            Ok(Some(mut events)) => {
                let since = tokio::time::Instant::now();
                if !pump(&name, &mut events, &inner, &changed, generation, &mut stop).await {
                    return;
                }
                // A stream that stayed up a while closed normally; one the
                // server drops at once is retried more and more slowly.
                if since.elapsed() > Duration::from_secs(30) {
                    wait = Duration::from_secs(1);
                }
            }
            Ok(None) => {
                tracing::debug!(server = %name, "server offers no standing GET stream");
                return;
            }
            Err(e) => tracing::debug!(server = %name, "standing GET: {e}"),
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = stopped(&mut stop) => return,
        }
        wait = (wait * 2).min(Duration::from_secs(60));
    }
}

async fn dial_sse(
    cfg: &ServerConfig,
    changed: mpsc::Sender<SchemaEvent>,
    generation: u64,
) -> Result<Connection> {
    // SSE: open the event stream, read the `endpoint` event, then POST
    // there. The answers to those POSTs come back on this stream, so it is
    // read for as long as the connection lives.
    let url = cfg.url.clone().context("sse server has no url")?;
    let client = http_client()?;
    let mut req = client.get(&url);
    for (k, v) in &cfg.headers {
        req = req.header(k, v);
    }
    let mut events = open_events(req, &url)
        .await?
        .ok_or_else(|| anyhow!("{url} did not answer with an event stream"))?;
    let endpoint = tokio::time::timeout(Duration::from_secs(10), sse_endpoint(&mut events, &url))
        .await
        .map_err(|_| anyhow!("sse: no endpoint event"))??;
    let conn = post_worker(
        cfg,
        &endpoint,
        client,
        Arc::new(SessionId::new()),
        changed.clone(),
        generation,
    );
    let name = cfg.name.clone();
    let ConnTransport::Rpc(inner) = &conn.transport else {
        unreachable!("post_worker always constructs Rpc transport");
    };
    let inner = inner.clone();
    tokio::spawn(async move {
        let mut stop = inner.stop.subscribe();
        let server_ended = pump(&name, &mut events, &inner, &changed, generation, &mut stop).await;
        // Nothing still waiting can be answered once the stream is gone,
        // and nothing sent after this can be either.
        inner.closed.store(true, Ordering::SeqCst);
        fail_pending(&inner, anyhow!("{name}: event stream closed")).await;
        // This stream is the only way answers come back, so once the server
        // ends it the connection is dead and the pool should drop it.
        // Unlike the Streamable HTTP standing GET, it is not reopened.
        // A shutdown loom asked for (`server_ended == false`) reports nothing.
        if server_ended {
            let _ = changed
                .send(SchemaEvent::Closed {
                    server: name.clone(),
                    generation,
                })
                .await;
        }
    });
    Ok(conn)
}

/// The event that says where to POST. The SSE transport names it
/// `endpoint`; some servers send the bare path with no event name. It is
/// resolved against the stream's own URL, so a path keeps its scheme and
/// host, `https` included.
async fn sse_endpoint(events: &mut EventStream, base: &str) -> Result<String> {
    while let Some(event) = events.next().await? {
        let data = event.data.trim();
        if event.event == "endpoint" || (event.event.is_empty() && !data.starts_with('{')) {
            let url = reqwest::Url::parse(base)
                .and_then(|b| b.join(data))
                .with_context(|| format!("sse endpoint {data}"))?;
            return Ok(url.to_string());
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

    /// A stream read arrives in pieces that split lines, and the CRLF
    /// between them, anywhere. Matching on text would also fire on a tool
    /// whose description merely mentions the notification.
    #[test]
    fn sse_events_survive_split_reads() {
        let stream = ": keepalive\r\n\r\nevent: message\r\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"tools\":[{\"name\":\"x\",\"description\":\"notifications/tools/list_changed\"}]}}\r\n\r\nid: 3\r\ndata: {\"jsonrpc\":\"2.0\",\r\ndata: \"method\":\"notifications/tools/list_changed\"}\r\n\r\nevent: endpoint\ndata: /messages?s=1\n\n";
        let bytes = stream.as_bytes();
        for cut in [1, 2, 3, 7, 64] {
            let mut parser = SseParser::default();
            let mut out = VecDeque::new();
            for piece in bytes.chunks(cut) {
                parser.push(piece, &mut out);
            }
            let events: Vec<SseEvent> = out.into_iter().collect();
            assert_eq!(events.len(), 3, "cut {cut}: {events:?}");
            let first: Message = serde_json::from_str(&events[0].data).unwrap();
            assert!(first.is_response() && first.method.is_none());
            assert_eq!(events[1].event, "");
            let second: Message = serde_json::from_str(&events[1].data).unwrap();
            assert_eq!(
                second.method.as_deref(),
                Some("notifications/tools/list_changed")
            );
            assert_eq!(
                events[2],
                SseEvent {
                    event: "endpoint".into(),
                    data: "/messages?s=1".into()
                }
            );
        }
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
            input_schema: Some(
                json!({"type": "object", "properties": {"text": {"type": "string"}}}),
            ),
            output_schema: None,
            annotations: None,
            meta: None,
        }]);
        assert_ne!(a.fingerprint, b.fingerprint);
    }
}
