//! The backend pool.
//!
//! One connection per enabled server, shared by every client. It starts on
//! the first list or call and stops after `idleSecs` with nothing in
//! flight. A schema change — the backend's own
//! `notifications/tools/list_changed`, or a fresh `tools/list` whose
//! fingerprint moved — drops the cache and is broadcast, so each connected
//! client is told.
//!
//! This is the part of magpie's hub worth keeping: `backend.tools` caches
//! until the server says otherwise, and `streamConn.read` treats
//! `notifications/tools/list_changed` as "list again"
//! (`internal/library/mcp_hub.go`).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, Mutex, RwLock};

use crate::backend::{next_generation, Connection, ListedTools, SchemaEvent};
use crate::config::{self, Config, ServerConfig};
use crate::names::{self, SEP};
use crate::protocol::Tool;
use crate::store::Store;

/// Notices a slow client can miss before it has to list again. Missing one
/// is safe: the next `tools/list` is current, and `tools/call` does not
/// trust the client's cached schema.
const SCHEMA_BUS: usize = 64;

#[derive(Debug, Clone)]
pub struct SchemaNotice {
    pub server: String,
    pub fingerprint: u64,
    /// Router-facing tools after the change. Empty means "list again"; the
    /// client still gets `notifications/tools/list_changed`.
    pub tools: Vec<ExposedTool>,
}

#[derive(Debug, Clone)]
pub struct ExposedTool {
    pub router_name: String,
    pub server: String,
    pub tool: String,
    pub spec: Tool,
}

struct Slot {
    cfg: ServerConfig,
    conn: Option<Arc<Connection>>,
    listed: Option<ListedTools>,
    busy: u32,
    /// When the slot last went idle. `None` while a call is in flight or
    /// the connection is already down.
    idle_since: Option<Instant>,
}

pub struct Pool {
    slots: RwLock<HashMap<String, Slot>>,
    idle: RwLock<Duration>,
    call_timeout: RwLock<Duration>,
    schema_tx: broadcast::Sender<SchemaNotice>,
    events: mpsc::Sender<SchemaEvent>,
    /// One refresh at a time per server. Linear rotates the refresh token,
    /// so two callers posting the same one leaves the slower holding a
    /// token the server already replaced.
    refresh_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Where the login database is. The daemon and a test both set it;
    /// reading the environment at refresh time would race a test that
    /// points its own login at a temporary directory.
    store_path: std::path::PathBuf,
}

impl Pool {
    pub async fn start(cfg: &Config) -> Arc<Self> {
        Self::start_at(cfg, &crate::store::db_path()).await
    }

    pub async fn start_at(cfg: &Config, store_path: &std::path::Path) -> Arc<Self> {
        let (schema_tx, _) = broadcast::channel(SCHEMA_BUS);
        let (events, mut event_rx) = mpsc::channel::<SchemaEvent>(64);
        let pool = Arc::new(Self {
            slots: RwLock::new(HashMap::new()),
            idle: RwLock::new(Duration::from_secs(cfg.idle_secs.max(1))),
            call_timeout: RwLock::new(Duration::from_secs(cfg.call_secs.max(1))),
            schema_tx,
            events,
            refresh_locks: Mutex::new(HashMap::new()),
            store_path: store_path.to_path_buf(),
        });
        pool.apply_config(cfg).await;
        let worker = pool.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(5));
            loop {
                tokio::select! {
                    _ = tick.tick() => worker.sweep_idle().await,
                    Some(ev) = event_rx.recv() => worker.on_backend_event(ev).await,
                }
            }
        });
        pool
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SchemaNotice> {
        self.schema_tx.subscribe()
    }

    /// Replace the set of servers. A server whose command, args, env, cwd,
    /// url or headers changed is a new server: its connection is dropped
    /// and the next call starts it again. Disabled or removed servers stop.
    pub async fn apply_config(&self, cfg: &Config) {
        *self.idle.write().await = Duration::from_secs(cfg.idle_secs.max(1));
        *self.call_timeout.write().await = Duration::from_secs(cfg.call_secs.max(1));

        let mut old = self.slots.write().await;
        let mut next = HashMap::new();
        let mut stopped: Vec<Arc<Connection>> = Vec::new();
        for server in cfg.enabled() {
            if let Some(mut slot) = old.remove(&server.name) {
                if same_backend(&slot.cfg, server) {
                    slot.cfg = server.clone();
                    next.insert(server.name.clone(), slot);
                    continue;
                }
                if let Some(conn) = slot.conn.take() {
                    stopped.push(conn);
                }
            }
            next.insert(server.name.clone(), fresh_slot(server.clone()));
        }
        for (_, slot) in old.drain() {
            if let Some(conn) = slot.conn {
                stopped.push(conn);
            }
        }
        *old = next;
        drop(old);
        for conn in stopped {
            conn.shutdown().await;
        }
    }

    async fn on_backend_event(&self, ev: SchemaEvent) {
        let SchemaEvent::Changed { server, .. } = ev;
        tracing::info!(%server, "backend reported tools/list_changed");
        {
            let mut slots = self.slots.write().await;
            if let Some(slot) = slots.get_mut(&server) {
                slot.listed = None;
            } else {
                return;
            }
        }
        // Re-list so the notice carries the new schemas. A failure still
        // notifies: clients list again, and a server that can't be reached
        // is simply absent from that list.
        match self.tools_of(&server).await {
            Ok(listed) => self.broadcast_server(&server, &listed),
            Err(e) => {
                tracing::warn!(%server, "re-list after list_changed failed: {e}");
                let _ = self.schema_tx.send(SchemaNotice {
                    server,
                    fingerprint: 0,
                    tools: Vec::new(),
                });
            }
        }
    }

    fn broadcast_server(&self, server: &str, listed: &ListedTools) {
        let _ = self.schema_tx.send(SchemaNotice {
            server: server.to_string(),
            fingerprint: listed.fingerprint,
            tools: expose(server, listed),
        });
    }

    async fn sweep_idle(&self) {
        let idle = *self.idle.read().await;
        let mut stopped = Vec::new();
        {
            let mut slots = self.slots.write().await;
            let now = Instant::now();
            for slot in slots.values_mut() {
                if slot.busy > 0 || slot.conn.is_none() {
                    continue;
                }
                let since = slot.idle_since.get_or_insert(now);
                if now.duration_since(*since) >= idle {
                    if let Some(conn) = slot.conn.take() {
                        stopped.push(conn);
                    }
                    slot.idle_since = None;
                    // Keep `listed`. A list must not start a server that
                    // has already answered; the next call starts it.
                }
            }
        }
        for conn in stopped {
            tracing::debug!("stopping idle backend");
            conn.shutdown().await;
        }
    }

    async fn connect(&self, name: &str) -> Result<Arc<Connection>> {
        {
            let slots = self.slots.read().await;
            let slot = slots.get(name).ok_or_else(|| anyhow!("no server {name}"))?;
            if let Some(conn) = &slot.conn {
                return Ok(conn.clone());
            }
        }
        let cfg = {
            let slots = self.slots.read().await;
            slots
                .get(name)
                .ok_or_else(|| anyhow!("no server {name}"))?
                .cfg
                .clone()
        };
        let mut cfg = cfg;
        // A token inside its last minute is refreshed before the dial, so
        // the connection is opened with a bearer the server will accept.
        // A server with no refresh token dials as it is.
        if let Some(bearer) = self.fresh_bearer(&cfg.name).await? {
            cfg.headers.insert("Authorization".into(), format!("Bearer {bearer}"));
        }
        let generation = next_generation();
        let conn = Arc::new(Connection::dial(&cfg, self.events.clone(), generation).await?);
        let timeout = *self.call_timeout.read().await;
        // Initialize is the first request, so an expired token fails here,
        // before tools/list is ever sent. Refresh once and dial again; a
        // second rejection is the server's answer.
        if let Err(e) = conn.initialize(timeout).await {
            conn.shutdown().await;
            if !stale_token(&e) {
                return Err(e);
            }
            let bearer = match self.refresh_after_rejection(name).await {
                Ok(bearer) => bearer,
                // No refresh token means the 401 is the answer. Replacing
                // it would hide the server's own reason, which is what a
                // pasted bearer that the server rejected has to show.
                Err(_) => return Err(e),
            };
            cfg.headers.insert("Authorization".into(), format!("Bearer {bearer}"));
            let conn = Arc::new(Connection::dial(&cfg, self.events.clone(), next_generation()).await?);
            conn.initialize(timeout).await?;
            return self.store_conn(name, conn).await;
        }
        // Stored only after initialize. A connection whose first request
        // failed has a worker that already exited, and storing it would
        // make the next call reuse that instead of dialing again.
        self.store_conn(name, conn).await
    }

    async fn store_conn(&self, name: &str, conn: Arc<Connection>) -> Result<Arc<Connection>> {
        let existing = {
            let mut slots = self.slots.write().await;
            let Some(slot) = slots.get_mut(name) else {
                drop(slots);
                conn.shutdown().await;
                return Err(anyhow!("server {name} was removed"));
            };
            if let Some(existing) = &slot.conn {
                Some(existing.clone())
            } else {
                slot.conn = Some(conn.clone());
                slot.listed = None;
                slot.idle_since = None;
                None
            }
        };
        if let Some(existing) = existing {
            conn.shutdown().await;
            return Ok(existing);
        }
        Ok(conn)
    }

    /// The bearer to dial with, when the stored one is inside its last
    /// minute. `None` means dial with the header the config already has:
    /// the token is not due, or this server has nothing to refresh with.
    async fn fresh_bearer(&self, name: &str) -> Result<Option<String>> {
        let grant = match Store::open(&self.store_path).and_then(|s| s.refresh_grant(name)) {
            Ok(Some(grant)) if crate::auth::due(grant.expires_at, crate::store::unix_now()) => grant,
            _ => return Ok(None),
        };
        self.refresh_grant(name, &grant).await.map(Some)
    }

    /// A 401 whose challenge says the token is no longer good. Anything
    /// else, including a 401 that names a missing header, is not a reason
    /// to spend the refresh token.
    async fn refresh_after_rejection(&self, name: &str) -> Result<String> {
        let grant = Store::open(&self.store_path)
            .and_then(|s| s.refresh_grant(name))?
            .ok_or_else(|| anyhow!("{name}: the token was rejected and there is no refresh token"))?;
        let bearer = self.refresh_grant(name, &grant).await?;
        self.drop_conn(name).await;
        Ok(bearer)
    }

    async fn refresh_grant(&self, name: &str, grant: &crate::store::RefreshGrant) -> Result<String> {
        let lock = {
            let mut locks = self.refresh_locks.lock().await;
            locks.entry(name.to_string()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
        };
        let _held = lock.lock().await;
        // The wait may have been for a refresh that already finished.
        // Posting the token we arrived with would spend one the other
        // caller already rotated.
        let current = Store::open(&self.store_path).and_then(|s| s.refresh_grant(name))?;
        let Some(current) = current else {
            return Err(anyhow!("{name}: the login was removed while refreshing"));
        };
        if current.refresh_token != grant.refresh_token {
            let cfg = config::load(&config::config_path())?;
            return Store::configured_bearer(&cfg, name)
                .ok_or_else(|| anyhow!("{name}: refreshed, but no bearer was saved"));
        }
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
            .context("refresh client")?;
        match crate::auth::refresh(&http, &current).await {
            Ok(fresh) => {
                let store = Store::open(&self.store_path)?;
                let tools = store.status(name)?.and_then(|s| s.tools).unwrap_or(0);
                store.signed_in(
                    &config::config_path(),
                    name,
                    &fresh.access_token,
                    Some(&fresh.refresh_token),
                    fresh.scope.as_deref().or(store.status(name)?.and_then(|s| s.scope).as_deref()),
                    tools,
                    fresh.expires_at,
                    &current.token_endpoint,
                    None,
                )?;
                Ok(fresh.access_token)
            }
            Err(e) => {
                if let Ok(store) = Store::open(&self.store_path) {
                    let _ = store.failed(name, &e.to_string());
                }
                Err(e)
            }
        }
    }

    /// Drop the connection a rejected token was sent on, so the retry dials
    /// again instead of reusing a worker that already exited.
    async fn drop_conn(&self, name: &str) {
        let conn = {
            let mut slots = self.slots.write().await;
            slots.get_mut(name).and_then(|slot| {
                slot.listed = None;
                slot.conn.take()
            })
        };
        if let Some(conn) = conn {
            conn.shutdown().await;
        }
    }

    async fn tools_of(&self, name: &str) -> Result<ListedTools> {
        {
            let slots = self.slots.read().await;
            if let Some(slot) = slots.get(name) {
                if let Some(listed) = &slot.listed {
                    return Ok(listed.clone());
                }
            } else {
                return Err(anyhow!("no server {name}"));
            }
        }
        let conn = self.connect(name).await?;
        let timeout = *self.call_timeout.read().await;
        let listed = match conn.list_tools(timeout).await {
            Err(e) if stale_token(&e) => {
                if self.refresh_after_rejection(name).await.is_err() {
                    return Err(e);
                }
                let conn = self.connect(name).await?;
                conn.list_tools(timeout).await?
            }
            other => other?,
        };
        let mut slots = self.slots.write().await;
        if let Some(slot) = slots.get_mut(name) {
            slot.listed = Some(listed.clone());
            if slot.busy == 0 {
                slot.idle_since = Some(Instant::now());
            }
        }
        Ok(listed)
    }

    /// Every enabled server's tools, as the client should see them.
    /// A server that cannot be reached is left out, not an error — the
    /// same rule as magpie's hub. [`Self::list_failures`] keeps the reason,
    /// because a 401 and a dead process look the same in this list.
    pub async fn list_all(&self) -> Vec<ExposedTool> {
        self.list_report().await.0
    }

    /// Tools, and the servers that could not be listed, named with the
    /// error the backend returned. A token-requiring server that got no
    /// header, or the wrong one, is here rather than silently absent.
    pub async fn list_report(&self) -> (Vec<ExposedTool>, Vec<(String, String)>) {
        let names = self.server_names().await;
        let mut out = Vec::new();
        let mut failed = Vec::new();
        for name in names {
            match self.tools_of(&name).await {
                Ok(listed) => out.extend(expose(&name, &listed)),
                Err(e) => {
                    tracing::warn!(server = %name, "tools/list failed: {e}");
                    failed.push((name, e.to_string()));
                }
            }
        }
        disambiguate(&mut out);
        (out, failed)
    }

    /// Servers whose list failed, as `(name, reason)`.
    pub async fn list_failures(&self) -> Vec<(String, String)> {
        self.list_report().await.1
    }

    pub async fn call(&self, router_name: &str, arguments: Value) -> Result<Value> {
        let (server, tool) = self.resolve(router_name).await.ok_or_else(|| {
            anyhow!("unknown tool {router_name}: no enabled server lists it")
        })?;
        self.with_server(&server, |conn, timeout| {
            let tool = tool.clone();
            let arguments = arguments.clone();
            async move { conn.call_tool(&tool, arguments, timeout).await }
        })
        .await
    }

    async fn with_server<F, Fut, T>(&self, name: &str, mut f: F) -> Result<T>
    where
        F: FnMut(Arc<Connection>, Duration) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        {
            let mut slots = self.slots.write().await;
            if let Some(slot) = slots.get_mut(name) {
                slot.busy += 1;
                slot.idle_since = None;
            }
        }
        let timeout = *self.call_timeout.read().await;
        let result = async {
            let conn = self.connect(name).await?;
            match f(conn, timeout).await {
                Err(e) if stale_token(&e) => {
                    if self.refresh_after_rejection(name).await.is_err() {
                        return Err(e);
                    }
                    let conn = self.connect(name).await?;
                    f(conn, timeout).await
                }
                other => other,
            }
        }
        .await;
        {
            let mut slots = self.slots.write().await;
            if let Some(slot) = slots.get_mut(name) {
                slot.busy = slot.busy.saturating_sub(1);
                if slot.busy == 0 {
                    slot.idle_since = Some(Instant::now());
                }
            }
        }
        result
    }

    async fn resolve(&self, router_name: &str) -> Option<(String, String)> {
        let names = self.server_names().await;
        {
            let slots = self.slots.read().await;
            for name in &names {
                let Some(slot) = slots.get(name) else { continue };
                let Some(listed) = &slot.listed else { continue };
                if let Some(t) = listed.tools.iter().find(|t| names::router_name(name, &t.name) == router_name) {
                    return Some((name.clone(), t.name.clone()));
                }
            }
        }
        // Not cached. Accept `<server>__<tool>` for a known server even
        // when the tool appeared after the client's last list: the schema
        // may have changed and the client is calling the new name.
        let refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
        if let Some((server, tool)) = names::split(router_name, &refs) {
            return Some((server.to_string(), tool));
        }
        for name in names {
            if let Ok(listed) = self.tools_of(&name).await {
                if let Some(t) = listed.tools.iter().find(|t| names::router_name(&name, &t.name) == router_name) {
                    return Some((name, t.name.clone()));
                }
            }
        }
        None
    }

    async fn server_names(&self) -> Vec<String> {
        let slots = self.slots.read().await;
        let mut names: Vec<_> = slots.keys().cloned().collect();
        names.sort();
        names
    }

    pub async fn server_abouts(&self) -> Vec<(String, Option<String>)> {
        let slots = self.slots.read().await;
        let mut out: Vec<_> = slots
            .values()
            .map(|s| (s.cfg.name.clone(), s.cfg.about.clone()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    pub async fn shutdown(&self) {
        let mut slots = self.slots.write().await;
        for (_, slot) in slots.drain() {
            if let Some(conn) = slot.conn {
                conn.shutdown().await;
            }
        }
    }
}

fn fresh_slot(cfg: ServerConfig) -> Slot {
    Slot {
        cfg,
        conn: None,
        listed: None,
        busy: 0,
        idle_since: None,
    }
}

fn same_backend(a: &ServerConfig, b: &ServerConfig) -> bool {
    a.command == b.command
        && a.args == b.args
        && a.env == b.env
        && a.cwd == b.cwd
        && a.url == b.url
        && a.headers == b.headers
        && a.resolved_transport() == b.resolved_transport()
}

/// A 401 that is about the token, not about a missing header. The
/// challenge Linear sends for an expired bearer carries `invalid_token`;
/// a server that only says 401 is treated the same, because that is all
/// some of them say.
fn stale_token(err: &anyhow::Error) -> bool {
    let text = err.to_string();
    if !text.contains("HTTP 401") {
        return false;
    }
    text.contains("invalid_token") || !text.contains('(')
}

fn expose(server: &str, listed: &ListedTools) -> Vec<ExposedTool> {
    listed
        .tools
        .iter()
        .map(|t| ExposedTool {
            router_name: names::router_name(server, &t.name),
            server: server.to_string(),
            tool: t.name.clone(),
            spec: t.clone(),
        })
        .collect()
}

fn disambiguate(tools: &mut [ExposedTool]) {
    let mut router_names: Vec<String> = tools.iter().map(|t| t.router_name.clone()).collect();
    names::uniquify(&mut router_names);
    for (tool, name) in tools.iter_mut().zip(router_names) {
        tool.router_name = name;
    }
}

/// What `initialize` tells the client: which servers are behind the proxy,
/// and that a tool's schema can change after the list.
pub fn instructions(servers: &[(String, Option<String>)]) -> String {
    if servers.is_empty() {
        return "Loom has no MCP servers enabled. Add one with `loom server add`.".into();
    }
    let mut lines = vec![
        "Tools of the MCP servers behind loom, each named <server>__<tool>. \
         A server may change a tool's input schema after you listed it; \
         loom sends notifications/tools/list_changed when that happens, and \
         the next tools/list is the schema a call will be checked against."
            .into(),
    ];
    for (name, about) in servers {
        match about {
            Some(about) if !about.is_empty() => lines.push(format!("- {name}: {about}")),
            _ => lines.push(format!("- {name}")),
        }
    }
    lines.join("\n")
}

pub fn tool_to_json(tool: &ExposedTool) -> Value {
    let mut spec = serde_json::to_value(&tool.spec).unwrap_or_else(|_| json!({}));
    if let Some(obj) = spec.as_object_mut() {
        obj.insert("name".into(), Value::String(tool.router_name.clone()));
        obj.entry("inputSchema").or_insert_with(|| json!({"type": "object", "properties": {}}));
    }
    spec
}

pub fn sep() -> &'static str {
    SEP
}

/// A config that points one stdio server at `program`. Test-only so an
/// integration test can drive the pool without writing `loom.json`.
pub fn test_config(program: &std::path::Path) -> crate::config::Config {
    use crate::config::{Config, ServerConfig};
    let mut server = ServerConfig::blank();
    server.name = "docs".into();
    server.command = Some("python3".into());
    server.args = vec![program.display().to_string()];
    server.about = Some("a fake that grows its schema".into());
    Config { servers: vec![server], ..Config::default() }
}
