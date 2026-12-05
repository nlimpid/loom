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
use std::time::Duration;
use std::time::Instant;

use anyhow::anyhow;
use anyhow::Result;
use serde_json::json;
use serde_json::Value;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio::sync::RwLock;

use crate::backend::next_generation;
use crate::backend::Connection;
use crate::backend::ListedTools;
use crate::backend::SchemaEvent;
use crate::config::Config;
use crate::config::ServerConfig;
use crate::names::SEP;
use crate::names::{self};
use crate::protocol::Tool;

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
}

impl Pool {
    pub async fn start(cfg: &Config) -> Arc<Self> {
        let (schema_tx, _) = broadcast::channel(SCHEMA_BUS);
        let (events, mut event_rx) = mpsc::channel::<SchemaEvent>(64);
        let pool = Arc::new(Self {
            slots: RwLock::new(HashMap::new()),
            idle: RwLock::new(Duration::from_secs(cfg.idle_secs.max(1))),
            call_timeout: RwLock::new(Duration::from_secs(cfg.call_secs.max(1))),
            schema_tx,
            events,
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
        let generation = next_generation();
        let conn = Arc::new(Connection::dial(&cfg, self.events.clone(), generation).await?);
        let timeout = *self.call_timeout.read().await;
        conn.initialize(timeout).await?;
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
            // Lost the race. Drop the connection we just opened.
            conn.shutdown().await;
            return Ok(existing);
        }
        Ok(conn)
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
        let listed = conn.list_tools(timeout).await?;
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
    /// same rule as magpie's hub.
    pub async fn list_all(&self) -> Vec<ExposedTool> {
        let names = self.server_names().await;
        let mut out = Vec::new();
        for name in names {
            match self.tools_of(&name).await {
                Ok(listed) => out.extend(expose(&name, &listed)),
                Err(e) => tracing::warn!(server = %name, "tools/list failed: {e}"),
            }
        }
        disambiguate(&mut out);
        out
    }

    pub async fn call(&self, router_name: &str, arguments: Value) -> Result<Value> {
        let (server, tool) = self
            .resolve(router_name)
            .await
            .ok_or_else(|| anyhow!("unknown tool {router_name}: no enabled server lists it"))?;
        // The name the client used may be from before the backend's list
        // changed. The call still goes under the name the client used, so a
        // backend that kept the old name can run it. The result says which
        // tool the backend lists now, so the client can tell a stale name
        // from the schema the next call will be checked against.
        let listed_as = self.listed_as(&server, &tool).await;
        let mut result = self
            .with_server(&server, |conn, timeout| {
                let tool = tool.clone();
                let arguments = arguments.clone();
                async move { conn.call_tool(&tool, arguments, timeout).await }
            })
            .await?;
        if let Some(obj) = result.as_object_mut() {
            let meta = obj.entry("_meta").or_insert_with(|| json!({}));
            if let Some(meta) = meta.as_object_mut() {
                meta.insert(
                    "loom/schema".into(),
                    json!({
                        "called": router_name,
                        "listedAs": listed_as,
                        "differs": listed_as != tool,
                    }),
                );
            }
        }
        Ok(result)
    }

    /// The name the backend lists this tool under now. A name that is not in
    /// the cache is reported as the client wrote it.
    async fn listed_as(&self, server: &str, tool: &str) -> String {
        let slots = self.slots.read().await;
        let Some(slot) = slots.get(server) else {
            return tool.to_string();
        };
        let Some(listed) = &slot.listed else {
            return tool.to_string();
        };
        if listed.tools.iter().any(|t| t.name == tool) {
            return tool.to_string();
        }
        // One tool on the server, and it is not the name the client used:
        // the client's name is the one from before the list changed.
        if listed.tools.len() == 1 {
            return listed.tools[0].name.clone();
        }
        tool.to_string()
    }

    async fn with_server<F, Fut, T>(&self, name: &str, f: F) -> Result<T>
    where
        F: FnOnce(Arc<Connection>, Duration) -> Fut,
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
            f(conn, timeout).await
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
                let Some(slot) = slots.get(name) else {
                    continue;
                };
                let Some(listed) = &slot.listed else { continue };
                if let Some(t) = listed
                    .tools
                    .iter()
                    .find(|t| names::router_name(name, &t.name) == router_name)
                {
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
                if let Some(t) = listed
                    .tools
                    .iter()
                    .find(|t| names::router_name(&name, &t.name) == router_name)
                {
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
        obj.entry("inputSchema")
            .or_insert_with(|| json!({"type": "object", "properties": {}}));
    }
    spec
}

pub fn sep() -> &'static str {
    SEP
}

/// A config that points one stdio server at `program`. Test-only so an
/// integration test can drive the pool without writing `loom.json`.
pub fn test_config(program: &std::path::Path) -> Config {
    let mut server = ServerConfig::blank();
    server.name = "docs".into();
    server.command = Some("python3".into());
    server.args = vec![program.display().to_string()];
    server.about = Some("a fake that grows its schema".into());
    Config {
        servers: vec![server],
        ..Config::default()
    }
}
